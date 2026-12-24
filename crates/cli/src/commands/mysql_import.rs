use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use config::ProjectConfigFile;
use daemon::MysqlImportAccount;
use mysql_dump::{
    Edit, ImportPlan, PreflightError, RewriteError, RoutineKind, StoredObjectDrop,
    compatible_sql_mode, preflight_dump_with_insert_patches, source_database_header,
    write_transformed_with_insert_patches,
};
use platform::clock::{self, Limit};
use resources::TrackSelector;
use sqlx::Connection;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection};
use state::{Database, JobsLock, PortOwner, StateError};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::args::MysqlImportArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError, ExecuteResult};
use crate::output::CommandContext;
use crate::prompt;

use super::{current_dir, project, pv_paths};

const MYSQL_CONNECT_LIMIT: Limit = Limit::new("MySQL import connection", Duration::from_secs(30));
const MYSQL_QUERY_LIMIT: Limit = Limit::new("MySQL import admin step", Duration::from_secs(60));
const INSERT_PATCHES_FILE: &str = "insert-patches.jsonl";

pub(crate) fn run(args: MysqlImportArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let _jobs_lock = JobsLock::acquire(&paths).map_err(|error| match error {
        StateError::CoordinationLockHeld { .. } => {
            fail("another PV job is active. Wait for it to finish, then retry the import")
        }
        error => error.into(),
    })?;
    let database = Database::open(&paths)?;
    let project = project::resolve_project(&database, args.project.as_deref(), context, false)?;
    let config_file = ProjectConfigFile::read_from_root(&project.path)?;
    let mysql_config = config_file
        .config
        .resources
        .get("mysql")
        .ok_or_else(|| fail("Project config does not declare a MySQL track"))?;
    let requirement = database
        .project_managed_resources(&project.id)?
        .into_iter()
        .find(|resource| resource.resource_name == "mysql")
        .ok_or_else(|| fail("Project MySQL track has not reconciled yet"))?;
    if let Some(selector) = &mysql_config.track
        && let TrackSelector::Track(configured_track) = TrackSelector::parse(selector)?
        && configured_track.as_str() != requirement.track
    {
        return Err(fail(
            "Project MySQL track has changed; reconcile the Project before importing",
        ));
    }
    let track = database.managed_resource_track("mysql", &requirement.track)?;
    let artifact = track
        .current_artifact_path
        .as_ref()
        .ok_or_else(|| fail("Project MySQL track is not installed"))?;
    let client = artifact.join("bin/mysql");
    if !state::fs::path_is_file(&client)? {
        return Err(fail("managed MySQL artifact has no mysql client"));
    }
    let username = track
        .env
        .get("username")
        .ok_or_else(|| fail("MySQL track has no username"))?;
    let password = track
        .env
        .get("password")
        .ok_or_else(|| fail("MySQL track has no password"))?;
    let port = database
        .assigned_ports()?
        .into_iter()
        .find_map(|assignment| match assignment.owner {
            PortOwner::Resource { name, track, port }
                if name == "mysql" && track == requirement.track && port == "mysql" =>
            {
                Some(assignment.port)
            }
            _ => None,
        })
        .ok_or_else(|| fail("MySQL track has no assigned port"))?;
    if !context.interactive && !args.yes {
        return Err(fail(
            "confirmation requires a terminal; pass --yes to accept the plan",
        ));
    }
    let mappings = parse_mappings(&args.mappings)?;
    let input = absolute_input_path(&args.path, context.environment)?;
    if !state::fs::path_is_file(&input)? {
        return Err(fail(format!("expected a regular SQL dump file at {input}")));
    }
    if let Some(format) = compressed_format(&input)? {
        return Err(fail(format!(
            "dump is a {format} file; decompress it and import the .sql file"
        )));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let (cancel_sender, cancel) = watch::channel(false);
    {
        let _entered = runtime.enter();
        for kind in [
            SignalKind::interrupt(),
            SignalKind::quit(),
            SignalKind::terminate(),
            SignalKind::hangup(),
        ] {
            if kind == SignalKind::hangup() && platform::ignores_hangup()? {
                continue;
            }
            let mut handler = signal(kind)?;
            let sender = cancel_sender.clone();
            runtime.spawn(async move {
                handler.recv().await;
                sender.send_replace(true);
            });
        }
    }
    state::fs::remove_interrupted_mysql_import(&paths)?;
    let temporary = camino_tempfile::Builder::new()
        .prefix(state::fs::MYSQL_IMPORT_DIR)
        .rand_bytes(0)
        .tempdir_in(paths.run())?;
    let snapshot = temporary.path().join("source.sql");
    let mut source = BufReader::new(open_required(&input)?);
    let has_bom = source.fill_buf()?.starts_with(b"\xef\xbb\xbf");
    if has_bom {
        source.consume(3);
    }
    if has_bom || !state::fs::try_clone_sensitive_file(source.get_ref(), &snapshot)? {
        let mut snapshot_file = state::fs::create_new_file(&snapshot)?;
        state::fs::secure_sensitive_file(&snapshot)?;
        io::copy(
            &mut CancellableReader {
                reader: &mut source,
                cancel: cancel.clone(),
            },
            &mut snapshot_file,
        )
        .map_err(|error| fail(format!("copying the dump to {snapshot}: {error}")))?;
    }
    drop(source);
    check_cancelled(&cancel)?;

    let header = source_database_header(open_cancellable(&snapshot, &cancel)?).map_err(fail)?;
    check_cancelled(&cancel)?;
    // A single mapping can supply the initial database before the first USE.
    let initial = header.or_else(|| {
        (mappings.len() == 1)
            .then(|| mappings.keys().next().cloned())
            .flatten()
    });
    // Only recorded allocations still declared on this track belong to
    // this plan. Preparation can recreate missing physical databases.
    let recorded = database
        .resource_allocations(&project.id, "mysql")?
        .into_iter()
        .filter(|record| {
            record.track == requirement.track
                && mysql_config
                    .allocations
                    .contains_key(&record.allocation_name)
        })
        .map(|record| (record.allocation_name, record.generated_name))
        .collect::<BTreeMap<_, _>>();
    // Resolve every override against the original allocations. Even a missing
    // destination must shadow the source's same-name default.
    let mut targets = recorded.clone();
    for (source, allocation) in &mappings {
        if let Some(target) = recorded.get(allocation) {
            targets.insert(source.clone(), target.clone());
        } else {
            targets.remove(source);
        }
    }
    let insert_patches_path = temporary.path().join(INSERT_PATCHES_FILE);
    let insert_patches = state::fs::create_new_file(&insert_patches_path)?;
    state::fs::secure_sensitive_file(&insert_patches_path)?;
    let mut insert_patches = BufWriter::new(insert_patches);
    let plan = preflight_dump_with_insert_patches(
        open_cancellable(&snapshot, &cancel)?,
        &mut open_cancellable(&snapshot, &cancel)?,
        &targets,
        initial.as_deref(),
        &mut insert_patches,
    )
    .map_err(|error| match error {
        PreflightError::UnmappedDatabases { databases } => {
            missing_allocations(&databases, &mappings, &mysql_config.allocations)
        }
        error => preflight_failure(error, &snapshot, &cancel),
    })?;
    insert_patches
        .flush()
        .map_err(|error| fail(format!("saving import insert patches: {error}")))?;
    drop(insert_patches);
    check_cancelled(&cancel)?;
    if plan.used_source_databases.is_empty() {
        return Err(fail("dump has no user database statements to import"));
    }
    if let Some((source, allocation)) = mappings
        .iter()
        .find(|(source, _)| !plan.used_source_databases.contains(*source))
    {
        return Err(fail(format!(
            "--map {source}={allocation} names a database the dump does not use"
        )));
    }
    let used_targets = targets
        .iter()
        .filter(|(source, _)| plan.used_source_databases.contains(*source))
        .map(|(source, target)| (source, mappings.get(source).unwrap_or(source), target))
        .collect::<Vec<_>>();
    let server = ImportServer {
        options: MySqlConnectOptions::new()
            .host("127.0.0.1")
            .port(port)
            .username(username)
            .password(password),
        data_dir: state::fs::canonicalize(&paths.resource_data_dir("mysql", &requirement.track))
            .map_err(|_| fail("cannot verify this MySQL track's data directory. Check `pv status` before retrying"))?,
    };
    let target_names = used_targets
        .iter()
        .map(|(_, _, target)| (*target).clone())
        .collect::<Vec<_>>();
    let TargetInfo {
        nonempty,
        packet_limit,
        sql_mode,
        collations,
        protected_drops,
    } = runtime.block_on(bounded(
        &cancel,
        inspect_targets(&server, &target_names, &plan, &requirement.track),
    ))?;
    check_cancelled(&cancel)?;
    if let Some(first) = protected_drops.first() {
        let names = protected_drops
            .iter()
            .map(|object| format!("{} {}.{}", object.kind, object.target, object.name))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(fail_at(
            &snapshot,
            &cancel,
            Some(first.offset),
            format!(
                "cannot drop or replace objects owned by MySQL system accounts: {names}. Map to empty allocations or review these objects before retrying"
            ),
        ));
    }
    for (name, offset) in &plan.required_collations {
        // MySQL accepts the old utf8 spelling but lists utf8mb3 in its catalog.
        if collations.contains(name)
            || name
                .strip_prefix("utf8_")
                .is_some_and(|suffix| collations.contains(&format!("utf8mb3_{suffix}")))
        {
            continue;
        }
        return Err(preflight_failure(
            PreflightError::Unsupported {
                offset: *offset,
                message: format!(
                    "MySQL {} does not provide collation {name}. Export with a compatible collation before importing",
                    requirement.track
                ),
            },
            &snapshot,
            &cancel,
        ));
    }
    if plan.largest_statement >= packet_limit {
        return Err(fail(format!(
            "the dump's largest statement is {} bytes, over the MySQL track's max_allowed_packet of {packet_limit} bytes",
            plan.largest_statement
        )));
    }
    context.out.line(&format!(
        "MySQL import plan for {} (MySQL {})",
        project.slug, requirement.track
    ))?;
    context
        .out
        .line("Source database  Allocation  Target database")?;
    for (source, allocation, target) in &used_targets {
        context
            .out
            .line(&format!("{source}  {allocation}  {target}"))?;
    }
    if !plan.skipped_system_databases.is_empty() {
        context.out.line(&format!(
            "System databases skipped: {}",
            plan.skipped_system_databases
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
    }
    if plan.skipped_replication {
        context
            .out
            .line("Source server replication settings skipped (GTID state, binary log position)")?;
    }
    for skipped in &plan.skipped_routines {
        context.err.warning(&format!(
            "Routine skipped: {}.{} ({}). An existing definition may remain. Reason: {}",
            skipped.routine.database,
            skipped.routine.name,
            routine_kind(skipped.kind),
            skipped.reason
        ))?;
    }
    for caller in &plan.broken_callers {
        context.err.warning(&format!(
            "{} {}.{} calls skipped routine {}.{} and may fail or use an existing definition",
            capitalized(caller.kind),
            caller.object.database,
            caller.object.name,
            caller.calls.database,
            caller.calls.name
        ))?;
    }
    for routine in &plan.truncating_routines {
        context.out.line(&format!(
            "Routine contains TRUNCATE of mapped tables: {}.{}",
            routine.database, routine.name
        ))?;
    }
    if !nonempty.is_empty() {
        context.out.line(&format!(
            "Existing targets contain objects: {}. The dump can drop tables or replace rows.",
            nonempty.join(", ")
        ))?;
        context.out.line("Existing triggers run with their definers' privileges and can write outside the plan. Use empty targets to avoid firing them.")?;
    }
    context.out.line("Pause application writes and migrations until the import finishes. PV cannot block other MySQL connections.")?;
    let prompt_interrupt = runtime.spawn(platform::interrupt_prompt_on_cancel(cancel.clone()));
    check_cancelled(&cancel)?;
    if !args.yes && !prompt::confirm(context, "Import the planned databases?", false)? {
        context.out.line("Import cancelled. No dump SQL was run.")?;
        return Ok(());
    }
    check_cancelled(&cancel)?;
    if !nonempty.is_empty()
        && !args.force
        && !prompt::confirm_or(
            context,
            CliError::MysqlImport {
                message: "existing targets contain objects; pass --force to continue".to_owned(),
            },
            "Import into targets that already contain objects?",
            false,
        )?
    {
        context.out.line("Import cancelled. No dump SQL was run.")?;
        return Ok(());
    }
    prompt_interrupt.abort();
    check_cancelled(&cancel)?;
    let accepted_nonempty = (!args.force).then_some(nonempty.as_slice());
    let (account, mut admin) = runtime.block_on(bounded(
        &cancel,
        prepare_import(&server, &project.id, &target_names, accepted_nonempty),
    ))?;
    let option_file = temporary.path().join("client.cnf");
    let default_database = initial
        .as_ref()
        .filter(|name| plan.used_source_databases.contains(*name))
        .and_then(|name| targets.get(name));
    let mut option_contents = account.client_options();
    // Pin the checked mode across the confirmation prompt. MySQL returns
    // a comma-separated list of mode names, all checked by preflight.
    option_contents.push_str(&format!(
        "host=127.0.0.1\nport={port}\nprotocol=tcp\n\
         init-command=\"SET SESSION sql_mode='{sql_mode}', SESSION autocommit=1, SESSION completion_type=0\"\n"
    ));
    if let Some(default_database) = default_database {
        option_contents.push_str(&format!("database={default_database}\n"));
    }
    state::fs::write_sensitive_file(&option_file, &option_contents)?;
    check_cancelled(&cancel)?;
    let mut replay_started = false;
    let result = runtime.block_on(async {
        bounded(&cancel, async {
            account
                .unlock(&mut admin)
                .await
                .map_err(|error| fail(format!("cannot unlock MySQL import account: {error}")))
        })
        .await?;
        drop(admin);
        check_cancelled(&cancel)?;
        execute_import(
            &client,
            &option_file,
            &snapshot,
            plan.edits,
            temporary.path(),
            cancel,
            &mut replay_started,
        )
        .await
    });
    // An interrupted UNLOCK may already have reached MySQL. Always lock on a
    // fresh connection, even on cancellation or a client startup failure.
    let cleanup = runtime.block_on(clock::timeout(&MYSQL_QUERY_LIMIT, async {
        let mut connection = server.connect().await?;
        account.lock(&mut connection).await?;
        Ok::<_, ExecuteError>(())
    })).map_err(fail).and_then(|result| result).map_err(|error| fail(format!(
        "could not lock the MySQL import account: {error}. Run `pv daemon:restart` to retry locking the account"
    )));
    if let Err(error) = result {
        if let Err(cleanup) = cleanup {
            context.err.warning(&cleanup.to_string())?;
        }
        if replay_started {
            context.err.warning(&format!(
                "Import may be partial in: {}. Check these targets before retrying.",
                target_names.join(", ")
            ))?;
        }
        return Err(error);
    }
    context.out.line("MySQL import completed.")?;
    cleanup
}

/// The compression format a file starts with, if any. A compressed dump would
/// otherwise fail preflight with a confusing syntax error.
fn compressed_format(path: &Utf8Path) -> ExecuteResult<Option<&'static str>> {
    let mut magic = Vec::with_capacity(6);
    open_required(path)?.take(6).read_to_end(&mut magic)?;
    Ok([
        (&b"\x1f\x8b"[..], "gzip"),
        (b"PK\x03\x04", "zip"),
        (b"BZh", "bzip2"),
        (b"\xfd7zXZ\x00", "xz"),
        (b"\x28\xb5\x2f\xfd", "zstd"),
    ]
    .into_iter()
    .find(|(prefix, _)| magic.starts_with(prefix))
    .map(|(_, format)| format))
}

/// Name the failing statement by line, with a hint where a flag fixes it.
fn preflight_failure(
    error: PreflightError,
    snapshot: &Utf8Path,
    cancel: &watch::Receiver<bool>,
) -> ExecuteError {
    let hint = match &error {
        PreflightError::MissingDatabase { .. } => {
            "; for a dump of one database, pass --map <database>=<allocation>"
        }
        _ => "",
    };
    fail_at(snapshot, cancel, error.offset(), format!("{error}{hint}"))
}

fn fail_at(
    snapshot: &Utf8Path,
    cancel: &watch::Receiver<bool>,
    offset: Option<u64>,
    message: String,
) -> ExecuteError {
    match offset.and_then(|offset| statement_line(snapshot, offset, cancel)) {
        Some(line) => fail(format!("line {line}: {message}")),
        None => fail(message),
    }
}

/// The 1-based line where the statement at `offset` starts, past the blank
/// lines and line comments a statement's frame begins with.
fn statement_line(snapshot: &Utf8Path, offset: u64, cancel: &watch::Receiver<bool>) -> Option<u64> {
    let mut reader = BufReader::new(open_cancellable(snapshot, cancel).ok()?);
    let mut line = 1;
    let mut prefix = Read::by_ref(&mut reader).take(offset);
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = prefix.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        line += buffer[..read].iter().filter(|byte| **byte == b'\n').count() as u64;
    }
    // The first SQL token can begin a multi-gigabyte line.
    loop {
        let bytes = reader.fill_buf().ok()?;
        if bytes.is_empty() {
            return Some(line);
        }
        let leading = bytes.len() - bytes.trim_ascii_start().len();
        if leading != 0 {
            line += bytes[..leading]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count() as u64;
            reader.consume(leading);
            continue;
        }
        let first = bytes[0];
        reader.consume(1);
        if first != b'#' && !(first == b'-' && reader.fill_buf().ok()?.starts_with(b"-")) {
            return Some(line);
        }
        reader.skip_until(b'\n').ok()?;
        line += 1;
    }
}

fn check_cancelled(cancel: &watch::Receiver<bool>) -> Result<(), ExecuteError> {
    if *cancel.borrow() {
        Err(fail("import cancelled. No dump SQL was run"))
    } else {
        Ok(())
    }
}

fn absolute_input_path(path: &Path, environment: &dyn Environment) -> ExecuteResult<Utf8PathBuf> {
    let path = Utf8PathBuf::from_path_buf(path.to_path_buf())
        .map_err(|path| CliError::NonUtf8Path { path })?;
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(current_dir(environment)?.join(path))
    }
}

fn parse_mappings(values: &[String]) -> Result<BTreeMap<String, String>, ExecuteError> {
    let mut mappings = BTreeMap::new();
    for value in values {
        let (source, allocation) = value
            .rsplit_once('=')
            .ok_or_else(|| fail(format!("invalid --map {value}; expected source=allocation")))?;
        if source.is_empty()
            || allocation.is_empty()
            || mappings
                .insert(source.to_owned(), allocation.to_owned())
                .is_some()
        {
            return Err(fail(format!("duplicate or invalid --map {value}")));
        }
        config::validate_allocation_name(allocation)?;
    }
    Ok(mappings)
}

/// One report of every database the dump uses without a recorded allocation,
/// with the pv.yml lines to add, before anything is imported.
fn missing_allocations(
    databases: &[String],
    mappings: &BTreeMap<String, String>,
    declared: &BTreeMap<String, config::AllocationConfig>,
) -> ExecuteError {
    let mut snippet = Vec::new();
    let mut notes = Vec::new();
    for source in databases {
        let allocation = mappings.get(source).unwrap_or(source);
        if config::validate_allocation_name(allocation).is_err() {
            notes.push(format!(
                "`{source}` cannot be an allocation name; pass --map '{source}=<allocation>' and declare that allocation."
            ));
        } else if declared.contains_key(allocation) {
            notes.push(format!(
                "`{allocation}` is declared, but PV has not recorded it on this track yet. Check `pv status` and run the import again once it is ready."
            ));
        } else if allocation == source {
            snippet.push(format!("    {allocation}: {{}}"));
        } else {
            snippet.push(format!("    {allocation}: {{}}  # for `{source}`"));
        }
    }
    let mut message =
        String::from("the dump uses databases that have no allocation, so nothing was imported.");
    if !snippet.is_empty() {
        message.push_str(&format!(
            "\nUse --map <source>=<allocation> to select an existing allocation, or add these to pv.yml and retry once PV has recorded them:\n\nmysql:\n  allocations:\n{}\n",
            snippet.join("\n")
        ));
    }
    for note in notes {
        message.push('\n');
        message.push_str(&note);
    }
    fail(message)
}

fn routine_kind(kind: RoutineKind) -> &'static str {
    match kind {
        RoutineKind::Function => "function",
        RoutineKind::Procedure => "procedure",
    }
}

fn capitalized(word: &str) -> String {
    let mut characters = word.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

// The private snapshot makes each pass stable. Check cancellation as it streams,
// including inside a statement too large for the in-memory parser.
fn open_cancellable(
    path: &Utf8Path,
    cancel: &watch::Receiver<bool>,
) -> Result<impl Read + Seek + use<>, ExecuteError> {
    Ok(CancellableReader {
        reader: open_required(path)?,
        cancel: cancel.clone(),
    })
}

struct CancellableReader<R> {
    reader: R,
    cancel: watch::Receiver<bool>,
}

impl<R: Read> Read for CancellableReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if *self.cancel.borrow() {
            return Err(io::Error::other("import cancelled"));
        }
        self.reader.read(buffer)
    }
}

impl<R: Seek> Seek for CancellableReader<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "MySQL client stdin needs a file handle"
)]
fn open_required(path: &Utf8Path) -> Result<std::fs::File, ExecuteError> {
    state::fs::open_read_file(path)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("file missing: {path}")).into()
    })
}

struct ImportServer {
    options: MySqlConnectOptions,
    data_dir: Utf8PathBuf,
}

impl ImportServer {
    /// The saved port can belong to another MySQL installation, including
    /// after confirmation. Verify every admin connection before using it.
    async fn connect(&self) -> ExecuteResult<MySqlConnection> {
        fn failure(error: impl std::fmt::Display) -> ExecuteError {
            fail(format!(
                "connecting to the MySQL track: {error}. Check `pv status`"
            ))
        }
        let mut connection = clock::timeout(
            &MYSQL_CONNECT_LIMIT,
            MySqlConnection::connect_with(&self.options),
        )
        .await
        .map_err(failure)?
        .map_err(failure)?;
        let reported: String = sqlx::query_scalar("SELECT @@GLOBAL.datadir")
            .fetch_one(&mut connection)
            .await
            .map_err(failure)?;
        let path = Utf8Path::new(&reported);
        if !path.is_absolute()
            || !state::fs::canonicalize(path).is_ok_and(|actual| actual == self.data_dir)
        {
            return Err(fail(
                "the server on the assigned port does not match this MySQL track. Check `pv status` before retrying",
            ));
        }
        Ok(connection)
    }
}

/// Run an admin step until it finishes, the user cancels or the limit passes.
/// The limit includes time spent waiting for database locks.
async fn bounded<T>(
    cancel: &watch::Receiver<bool>,
    step: impl Future<Output = ExecuteResult<T>>,
) -> ExecuteResult<T> {
    let mut cancel = cancel.clone();
    tokio::select! {
        biased;
        Ok(_) = cancel.wait_for(|cancelled| *cancelled) => Err(fail("import cancelled")),
        result = clock::timeout(&MYSQL_QUERY_LIMIT, step) => {
            result.map_err(|_| fail(format!(
                "MySQL did not finish this step within {} seconds. Another connection may hold a lock. Finish open transactions or migrations and retry",
                MYSQL_QUERY_LIMIT.duration().as_secs()
            )))?
        }
    }
}

struct TargetInfo<'a> {
    nonempty: Vec<String>,
    packet_limit: u64,
    sql_mode: String,
    collations: BTreeSet<String>,
    protected_drops: Vec<&'a StoredObjectDrop>,
}

async fn inspect_targets<'a>(
    server: &ImportServer,
    targets: &[String],
    plan: &'a ImportPlan,
    track: &str,
) -> ExecuteResult<TargetInfo<'a>> {
    let mut connection = server.connect().await?;
    MysqlImportAccount::check_targets(&mut connection, targets)
        .await
        .map_err(fail)?;
    let nonempty = nonempty_targets(&mut connection, targets).await?;
    if plan.needs_stored_body_check() {
        // A write can fire a trigger or read a view. Their definers can
        // call other routines, even outside the import account's grants.
        for target in &nonempty {
            let bodies: Vec<(String, String)> = sqlx::query_as(
                "SELECT object_name, body FROM ( \
                    SELECT CONCAT('TRIGGER ', TRIGGER_NAME) object_name, ACTION_STATEMENT body \
                    FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA=? \
                    UNION ALL SELECT CONCAT(ROUTINE_TYPE, ' ', ROUTINE_NAME), ROUTINE_DEFINITION \
                    FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=? \
                    UNION ALL SELECT CONCAT('VIEW ', TABLE_NAME), VIEW_DEFINITION \
                    FROM information_schema.VIEWS WHERE TABLE_SCHEMA=? \
                 ) definitions WHERE LOCATE('@', body) OR LOCATE('.', body) OR LOCATE('completion_type', LOWER(body))",
            )
            .bind(target)
            .bind(target)
            .bind(target)
            .fetch_all(&mut connection)
            .await
            .map_err(|error| fail(format!("reading triggers, routines and views in {target}: {error}")))?;
            for (object, body) in bodies {
                plan.check_stored_body(&body, targets)
                    .map_err(|error| fail(format!("{target} ({object}): {error}")))?;
            }
        }
    }
    let (packet_limit, requires_admin, fold_views, sql_mode): (u64, bool, bool, String) =
        sqlx::query_as(
            "SELECT @@max_allowed_packet, @@GLOBAL.log_bin AND NOT @@GLOBAL.log_bin_trust_function_creators, \
             @@lower_case_table_names <> 0, @@GLOBAL.sql_mode",
        )
        .fetch_one(&mut connection)
        .await
        .map_err(|error| fail(format!("reading MySQL import limits: {error}")))?;
    if !compatible_sql_mode(&sql_mode) {
        return Err(fail(
            "the MySQL track's sql_mode is incompatible with import. Check for ANSI_QUOTES or NO_BACKSLASH_ESCAPES before retrying",
        ));
    }
    if plan.creates_function_or_trigger && requires_admin {
        return Err(fail(format!(
            "this MySQL track's binary logging settings require administrator privileges to create functions or triggers. Run `pv mysql:restart {track}` to apply PV's managed settings before importing"
        )));
    }
    let collations = if !plan.required_collations.is_empty() {
        sqlx::query_scalar::<_, String>("SELECT COLLATION_NAME FROM information_schema.COLLATIONS")
            .fetch_all(&mut connection)
            .await
            .map_err(|error| fail(format!("reading MySQL collations: {error}")))?
            .into_iter()
            .map(|name| name.to_ascii_lowercase())
            .collect()
    } else {
        BTreeSet::new()
    };
    let protected_drops = protected_drops(
        &mut connection,
        &nonempty,
        &plan.dropped_objects,
        fold_views,
    )
    .await?;
    Ok(TargetInfo {
        nonempty,
        packet_limit,
        sql_mode,
        collations,
        protected_drops,
    })
}

/// MySQL refuses to drop a system user's view, routine or event even when
/// the importer has DROP on its database. Check retained drops and view
/// replacements. An unrelated view must not block a data-only import.
async fn protected_drops<'a>(
    connection: &mut MySqlConnection,
    nonempty: &[String],
    drops: &'a [StoredObjectDrop],
    fold_views: bool,
) -> ExecuteResult<Vec<&'a StoredObjectDrop>> {
    let key = |kind: &str, name: &str| {
        if kind == "VIEW" && !fold_views {
            name.to_owned()
        } else {
            name.to_lowercase()
        }
    };
    let mut protected = BTreeSet::new();
    for target in nonempty {
        if !drops.iter().any(|object| &object.target == target) {
            continue;
        }
        let objects: Vec<(String, String)> = sqlx::query_as(
            "SELECT obj.kind, obj.name FROM ( \
                SELECT 'VIEW' kind, TABLE_NAME name, DEFINER FROM information_schema.VIEWS WHERE TABLE_SCHEMA=? \
                UNION ALL SELECT ROUTINE_TYPE, ROUTINE_NAME, DEFINER FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=? \
                UNION ALL SELECT 'EVENT', EVENT_NAME, DEFINER FROM information_schema.EVENTS WHERE EVENT_SCHEMA=? \
             ) obj JOIN mysql.global_grants g \
               ON CAST(obj.DEFINER AS BINARY) = CAST(CONCAT(g.USER, '@', g.HOST) AS BINARY) \
              AND g.PRIV='SYSTEM_USER'",
        )
        .bind(target)
        .bind(target)
        .bind(target)
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| fail(format!("checking stored object owners in {target}: {error}")))?;
        for (kind, name) in objects {
            protected.insert((target.as_str(), key(&kind, &name), kind));
        }
    }
    if protected.is_empty() {
        return Ok(Vec::new());
    }
    // Paired routine drops enter the plan in reverse order. Report each
    // conflict once, in dump order, with the line of the first one.
    let mut conflicts = drops.iter().collect::<Vec<_>>();
    conflicts.sort_by_key(|object| object.offset);
    conflicts.retain(|object| {
        protected.remove(&(
            object.target.as_str(),
            key(object.kind, &object.name),
            object.kind.to_owned(),
        ))
    });
    Ok(conflicts)
}

async fn nonempty_targets(
    connection: &mut MySqlConnection,
    targets: &[String],
) -> ExecuteResult<Vec<String>> {
    let mut nonempty = Vec::new();
    for target in targets {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST((SELECT COUNT(*) FROM information_schema.tables WHERE table_schema=?) + (SELECT COUNT(*) FROM information_schema.routines WHERE routine_schema=?) + (SELECT COUNT(*) FROM information_schema.events WHERE event_schema=?) AS SIGNED)",
        )
        .bind(target)
        .bind(target)
        .bind(target)
        .fetch_one(&mut *connection)
        .await
        .map_err(|error| fail(format!("checking whether target {target} contains objects: {error}")))?;
        if count > 0 {
            nonempty.push(target.clone());
        }
    }
    Ok(nonempty)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the import owns the mysql client child and reaps it on exit or cancellation"
)]
async fn execute_import(
    client: &Utf8Path,
    option_file: &Utf8Path,
    snapshot: &Utf8Path,
    edits: Vec<Edit>,
    temporary: &Utf8Path,
    mut cancel: watch::Receiver<bool>,
    replay_started: &mut bool,
) -> Result<(), ExecuteError> {
    let stderr_path = temporary.join("client.stderr");
    let stderr = state::fs::create_new_file(&stderr_path)?;
    state::fs::secure_sensitive_file(&stderr_path)?;
    // The rewritten dump streams to the client instead of into a second copy.
    let source = open_cancellable(snapshot, &cancel)?;
    let insert_patches = open_cancellable(&temporary.join(INSERT_PATCHES_FILE), &cancel)?;
    let (input, mut output) = io::pipe()?;
    let mut child = tokio::process::Command::new(client.as_std_path())
        .arg(format!("--defaults-file={option_file}"))
        // Even with --defaults-file, mysql reads the user's login file. The
        // 8.0 client supports this override but has no --no-login-paths flag.
        .env("MYSQL_TEST_LOGIN_FILE", temporary.join("no-login-file"))
        // A client running in the C locale can default to latin1. Start with
        // the encoding preflight reads, then honor SET NAMES in the dump.
        .arg("--default-character-set=utf8mb4")
        .arg("--binary-mode")
        .arg("--skip-reconnect")
        .arg("--local-infile=0")
        // The client's own limit is 16 MiB; the server's limit was checked above.
        .arg("--max-allowed-packet=1073741824")
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true)
        // mysql installs its own hangup handler, even under nohup. Let PV
        // handle job signals and stop the client on cancellation.
        .process_group(0)
        .spawn()
        .map_err(|error| fail(format!("starting the MySQL client at {client}: {error}")))?;
    *replay_started = true;
    let mut writing = tokio::task::spawn_blocking(move || {
        let written =
            write_transformed_with_insert_patches(source, &mut output, insert_patches, edits);
        // Hand the pipe back open: closing it would let the client run the
        // cut-off statement at the end of its input.
        (written, output)
    });
    // Whether the client was sent the whole dump, once writing ends.
    let mut complete = None;
    let status = loop {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                changed.map_err(|error| fail(format!("cancellation handler failed: {error}")))?;
                child.kill().await?;
                return Err(fail("stopped sending SQL. MySQL may still finish the current statement"));
            }
            result = &mut writing, if complete.is_none() => {
                let (result, output) = result
                    .map_err(|error| fail(format!("writing the dump to the mysql client: {error}")))?;
                match result {
                    Ok(()) => complete = Some(true),
                    // The client stopped reading; its exit status says why.
                    Err(RewriteError::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
                        complete = Some(false);
                    }
                    Err(error) => {
                        child.kill().await?;
                        return Err(fail(format!("writing the dump to the mysql client: {error}")));
                    }
                }
                drop(output);
            }
            status = child.wait() => break status?,
        }
    };
    if status.success() && complete != Some(true) {
        return Err(fail("mysql client exited before reading the whole dump"));
    }
    if !status.success() {
        let mut stderr = open_required(&stderr_path)?;
        let mut prefix = Vec::new();
        Read::by_ref(&mut stderr)
            .take(512)
            .read_to_end(&mut prefix)?;
        let detail = mysql_error_summary(&prefix);
        if detail.is_empty() {
            return Err(fail(format!(
                "mysql client exited with {status} without a MySQL error code. Check the client at {client}. Raw output is hidden because it can contain row data"
            )));
        }
        return Err(fail(format!("mysql client exited with {status}{detail}")));
    }
    Ok(())
}

/// Recheck the targets as late as possible before replay. JobsLock excludes PV
/// jobs, but cannot keep the user's application from writing to MySQL.
async fn prepare_import(
    server: &ImportServer,
    project: &str,
    targets: &[String],
    accepted_nonempty: Option<&[String]>,
) -> ExecuteResult<(MysqlImportAccount, MySqlConnection)> {
    let mut connection = server.connect().await?;
    let account = MysqlImportAccount::prepare(&mut connection, project, targets)
        .await
        .map_err(fail)?;
    if let Some(accepted) = accepted_nonempty
        && let Some(target) = nonempty_targets(&mut connection, targets)
            .await?
            .into_iter()
            .find(|target| !accepted.contains(target))
    {
        return Err(fail(format!(
            "target {target} gained objects after the plan. No dump SQL was run. Run the import again"
        )));
    }
    Ok((account, connection))
}

fn mysql_error_summary(stderr: &[u8]) -> String {
    let message = String::from_utf8_lossy(stderr);
    let Some(first_line) = message.lines().find(|line| line.starts_with("ERROR ")) else {
        return String::new();
    };
    let Some((prefix, _)) = first_line.split_once(':') else {
        return String::new();
    };
    let words = prefix.split_whitespace().collect::<Vec<_>>();
    let (code, state) = match words.as_slice() {
        ["ERROR", code, state] => (*code, *state),
        ["ERROR", code, state, "at", "line", line] if ascii_number(line) => (*code, *state),
        _ => return String::new(),
    };
    if ascii_number(code)
        && state
            .strip_prefix('(')
            .and_then(|value| value.strip_suffix(')'))
            .is_some_and(|value| {
                value.len() == 5 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
    {
        // The server message can include private row contents. Offer guidance
        // based on the code alone.
        let hint = match code {
            "1050" => " (table already exists; check for a previous partial import)",
            "1062" => " (duplicate key; check for existing rows or conflicting values)",
            "1114" => " (table full, check available disk space and table limits)",
            "1146" => " (missing table; check that the dump includes the schema)",
            "1227" => " (operation requires privileges the import account does not have)",
            "1273" => " (unknown collation; check the source and target MySQL versions)",
            "1305" => " (missing routine; check the routines listed in the plan)",
            "1366" => " (check the column type and the dump's character set for this value)",
            "1406" => " (value too long for its column)",
            "2006" | "2013" => " (lost connection to MySQL, check `pv status` and the server log)",
            "6125" => " (foreign key requires a unique parent key on this MySQL track)",
            _ => "",
        };
        return format!(": {prefix}{hint}");
    }
    String::new()
}

fn ascii_number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn fail(error: impl std::fmt::Display) -> ExecuteError {
    CliError::MysqlImport {
        message: error.to_string(),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::mysql_error_summary;

    #[test]
    fn mysql_client_error_reports_code_without_dump_values() {
        let stderr = b"mysql: [Warning] option file warning\nERROR 1062 (23000) at line 42: Duplicate entry 'private row value' for key 'users.PRIMARY'\n";
        assert_eq!(
            mysql_error_summary(stderr),
            ": ERROR 1062 (23000) at line 42 (duplicate key; check for existing rows or conflicting values)"
        );
        assert_eq!(
            mysql_error_summary(b"ERROR 2003 (HY000): Connection refused"),
            ": ERROR 2003 (HY000)"
        );
        assert_eq!(
            mysql_error_summary(b"ERROR 1366 (HY000) at line 59: Incorrect string value: 'private row value' for column 'label'"),
            ": ERROR 1366 (HY000) at line 59 (check the column type and the dump's character set for this value)"
        );
    }
}
