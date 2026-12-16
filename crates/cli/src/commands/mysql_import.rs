use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use config::ProjectConfigFile;
use mysql_dump::{
    Edit, PreflightError, RewriteError, RoutineKind, preflight_dump, source_database_header,
    write_transformed,
};
use platform::clock::{self, Limit};
use resources::TrackSelector;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection};
use sqlx::{AssertSqlSafe, Connection};
use state::{Database, JobsLock, PortOwner};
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

pub(crate) fn run(args: MysqlImportArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let paths = pv_paths(context.environment)?;
    let _jobs_lock = JobsLock::acquire(&paths)?;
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
    if username != mysql_dump::DEFINER_USER {
        return Err(fail(
            "MySQL track account does not match the import definer policy",
        ));
    }
    let password = track
        .env
        .get("password")
        .ok_or_else(|| fail("MySQL track has no password"))?;
    // The option file is line-based, so keep the value to one plain token.
    if password.is_empty() || !password.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(fail("MySQL track password is not in PV's format"));
    }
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
    let input = absolute_input_path(&args.path, context.environment)?;
    if !state::fs::path_is_file(&input)? {
        return Err(fail("dump must be a regular file"));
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
    let (mut interrupt, mut terminate) = {
        let _entered = runtime.enter();
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    runtime.spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
        cancel_sender.send_replace(true);
    });
    state::fs::ensure_user_dir(paths.run())?;
    let temporary = camino_tempfile::tempdir_in(paths.run())?;
    let snapshot = temporary.path().join("source.sql");
    let mut source = BufReader::new(open_for_preflight(&input, &cancel)?);
    if source.fill_buf()?.starts_with(b"\xef\xbb\xbf") {
        source.consume(3);
        let mut snapshot_file = state::fs::create_new_file(&snapshot)?;
        state::fs::secure_sensitive_file(&snapshot)?;
        io::copy(&mut source, &mut snapshot_file)?;
    } else {
        // A copy-on-write clone on APFS, Btrfs or XFS takes no time or space,
        // and like a copy it cannot change when the dump does.
        pv_fs::copy_file(&input, &snapshot)?;
        state::fs::secure_sensitive_file(&snapshot)?;
    }
    drop(source);
    check_cancelled(&cancel)?;

    let header = source_database_header(open_for_preflight(&snapshot, &cancel)?).map_err(fail)?;
    check_cancelled(&cancel)?;
    let mappings = parse_mappings(&args.mappings)?;
    // A dump of one database without a header takes its database from --map.
    let initial = header.or_else(|| {
        (mappings.len() == 1)
            .then(|| mappings.keys().next().cloned())
            .flatten()
    });
    // Every database the dump uses must be a declared allocation PV has
    // created, so its name is recorded and its data is cleaned up with it.
    let created = database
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
    let mut allocations = created
        .keys()
        .map(|allocation| (allocation.clone(), allocation.clone()))
        .collect::<BTreeMap<_, _>>();
    for (source, allocation) in &mappings {
        if source != allocation {
            allocations.remove(allocation);
        }
        if created.contains_key(allocation) {
            allocations.insert(source.clone(), allocation.clone());
        }
    }
    let targets = allocations
        .iter()
        .filter_map(|(source, allocation)| {
            created
                .get(allocation)
                .map(|target| (source.clone(), target.clone()))
        })
        .collect();
    let plan = preflight_dump(
        open_for_preflight(&snapshot, &cancel)?,
        &mut open_for_preflight(&snapshot, &cancel)?,
        &targets,
        initial.as_deref(),
    )
    .map_err(|error| match error {
        PreflightError::UnmappedDatabases { databases } => {
            missing_allocations(&databases, &mappings, &mysql_config.allocations)
        }
        error => preflight_failure(error, &snapshot),
    })?;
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
    let used_targets = plan
        .used_source_databases
        .iter()
        .filter_map(|source| {
            let allocation = allocations.get(source)?;
            Some((source, allocation, created.get(allocation)?))
        })
        .collect::<Vec<_>>();
    let options = MySqlConnectOptions::new()
        .host("127.0.0.1")
        .port(port)
        .username(username)
        .password(password);
    let target_names = used_targets
        .iter()
        .map(|(_, _, target)| (*target).clone())
        .collect::<Vec<_>>();
    let (nonempty, packet_limit) =
        runtime.block_on(bounded(&cancel, inspect_targets(&options, &target_names)))?;
    check_cancelled(&cancel)?;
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
        context.out.line(&format!(
            "Routine skipped: {}.{} ({}). Calls to it fail after import. Reason: {}",
            skipped.routine.database,
            skipped.routine.name,
            routine_kind(skipped.kind),
            skipped.reason
        ))?;
    }
    for caller in &plan.broken_callers {
        context.out.line(&format!(
            "{} {}.{} calls skipped routine {}.{} and fails when it runs",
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
            "Existing targets contain objects: {}",
            nonempty.join(", ")
        ))?;
    }
    if !args.yes && !prompt::confirm(context, "Import the planned databases?", false)? {
        context.out.line("Import cancelled; no SQL was run.")?;
        return Ok(());
    }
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
        context.out.line("Import cancelled; no SQL was run.")?;
        return Ok(());
    }
    check_cancelled(&cancel)?;
    let option_file = temporary.path().join("client.cnf");
    let default_database = initial
        .as_ref()
        .filter(|name| plan.used_source_databases.contains(*name))
        .and_then(|name| targets.get(name));
    let mut option_contents = format!(
        "[client]\nuser={username}\npassword={password}\nhost=127.0.0.1\nport={port}\nprotocol=tcp\n"
    );
    if let Some(default_database) = default_database {
        option_contents.push_str(&format!("database={default_database}\n"));
    }
    state::fs::write_sensitive_file(&option_file, &option_contents)?;
    let accepted_nonempty = if args.force { None } else { Some(&nonempty) };
    runtime.block_on(bounded(
        &cancel,
        create_targets(&options, &target_names, accepted_nonempty),
    ))?;
    let result = runtime.block_on(execute_import(
        &client,
        &option_file,
        &snapshot,
        plan.edits,
        temporary.path(),
        cancel,
    ));
    match result {
        Ok(()) => {
            context.out.line("MySQL import completed.")?;
            Ok(())
        }
        Err(error) => {
            context.out.line(&format!(
                "Import may be partial in: {}",
                target_names.join(", ")
            ))?;
            Err(error)
        }
    }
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
fn preflight_failure(error: PreflightError, snapshot: &Utf8Path) -> ExecuteError {
    let hint = match &error {
        PreflightError::MissingDatabase { .. } => {
            "; for a dump of one database, pass --map <database>=<allocation>"
        }
        _ => "",
    };
    match error
        .offset()
        .and_then(|offset| statement_line(snapshot, offset))
    {
        Some(line) => fail(format!("line {line}: {error}{hint}")),
        None => fail(format!("{error}{hint}")),
    }
}

/// The 1-based line where the statement at `offset` starts, past the blank
/// lines and line comments a statement's frame begins with.
fn statement_line(snapshot: &Utf8Path, offset: u64) -> Option<u64> {
    let mut reader = BufReader::new(open_required(snapshot).ok()?);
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
    let mut text = Vec::new();
    loop {
        text.clear();
        if reader.read_until(b'\n', &mut text).ok()? == 0 {
            return Some(line);
        }
        let trimmed = text.trim_ascii();
        if !(trimmed.is_empty() || trimmed.starts_with(b"--") || trimmed.starts_with(b"#")) {
            return Some(line);
        }
        line += 1;
    }
}

fn check_cancelled(cancel: &watch::Receiver<bool>) -> Result<(), ExecuteError> {
    if *cancel.borrow() {
        Err(fail("import cancelled; no SQL was run"))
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

/// One report of every database the dump uses without a created allocation,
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
                "`{allocation}` is declared, but PV has not created it yet; check `pv status` and run the import again once it is ready."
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
            "\nAdd them to pv.yml; PV creates them when the file changes. Then run the import again:\n\nmysql:\n  allocations:\n{}\n",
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
fn open_for_preflight<'a>(
    path: &Utf8Path,
    cancel: &'a watch::Receiver<bool>,
) -> Result<impl Read + Seek + use<'a>, ExecuteError> {
    Ok(CancellableReader {
        reader: open_required(path)?,
        cancel,
    })
}

struct CancellableReader<'a, R> {
    reader: R,
    cancel: &'a watch::Receiver<bool>,
}

impl<R: Read> Read for CancellableReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if *self.cancel.borrow() {
            return Err(io::Error::other("import cancelled; no SQL was run"));
        }
        self.reader.read(buffer)
    }
}

impl<R: Seek> Seek for CancellableReader<'_, R> {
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

async fn connect(options: &MySqlConnectOptions) -> Result<MySqlConnection, ExecuteError> {
    clock::timeout(&MYSQL_CONNECT_LIMIT, MySqlConnection::connect_with(options))
        .await
        .map_err(|error| fail(format!("connecting to the MySQL track: {error}")))?
        .map_err(|error| fail(format!("connecting to the MySQL track: {error}")))
}

/// Run one admin step, giving up when MySQL stops answering or the user cancels.
async fn bounded<T>(
    cancel: &watch::Receiver<bool>,
    step: impl Future<Output = ExecuteResult<T>>,
) -> ExecuteResult<T> {
    let mut cancel = cancel.clone();
    tokio::select! {
        biased;
        Ok(_) = cancel.wait_for(|cancelled| *cancelled) => Err(fail("import cancelled")),
        result = clock::timeout(&MYSQL_QUERY_LIMIT, step) => {
            result.map_err(|error| fail(format!("MySQL track stopped answering: {error}")))?
        }
    }
}

/// Targets that already hold objects, and the largest statement the server accepts.
async fn inspect_targets(
    options: &MySqlConnectOptions,
    targets: &[String],
) -> ExecuteResult<(Vec<String>, u64)> {
    let mut connection = connect(options).await?;
    let nonempty = nonempty_targets(&mut connection, targets).await?;
    let packet_limit: u64 = sqlx::query_scalar("SELECT @@max_allowed_packet")
        .fetch_one(&mut connection)
        .await
        .map_err(|error| fail(format!("reading max_allowed_packet: {error}")))?;
    Ok((nonempty, packet_limit))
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
) -> Result<(), ExecuteError> {
    let stderr_path = temporary.join("client.stderr");
    let stderr = state::fs::create_new_file(&stderr_path)?;
    state::fs::secure_sensitive_file(&stderr_path)?;
    // The rewritten dump streams to the client instead of into a second copy.
    let source = open_required(snapshot)?;
    let (input, mut output) = io::pipe()?;
    let mut child = tokio::process::Command::new(client.as_std_path())
        .arg(format!("--defaults-file={option_file}"))
        .arg("--no-login-paths")
        .arg("--binary-mode")
        .arg("--skip-reconnect")
        .arg("--local-infile=0")
        // The client's own limit is 16 MiB; the server's limit was checked above.
        .arg("--max-allowed-packet=1073741824")
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true)
        .spawn()?;
    let mut writing = tokio::task::spawn_blocking(move || {
        let written = write_transformed(source, &mut output, edits);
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
                return Err(fail("import cancelled"));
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
        return Err(fail(format!("mysql client exited with {status}{detail}")));
    }
    Ok(())
}

/// Create every target, first refusing one that gained objects after the user
/// accepted the plan, unless `--force` accepted any existing objects.
async fn create_targets(
    options: &MySqlConnectOptions,
    targets: &[String],
    accepted_nonempty: Option<&Vec<String>>,
) -> ExecuteResult<()> {
    let mut connection = connect(options).await?;
    if let Some(accepted) = accepted_nonempty
        && let Some(target) = nonempty_targets(&mut connection, targets)
            .await?
            .into_iter()
            .find(|target| !accepted.contains(target))
    {
        return Err(fail(format!(
            "target {target} gained objects after the plan; no SQL was run, so run the import again"
        )));
    }
    for target in targets {
        if target.is_empty()
            || target.len() > 63
            || !target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(fail("invalid physical MySQL target database name"));
        }
        // MySQL cannot bind identifiers; preflight and this boundary both
        // constrain target names before constructing SQL.
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE IF NOT EXISTS `{target}`"
        )))
        .execute(&mut connection)
        .await
        .map_err(|error| fail(format!("creating target database {target}: {error}")))?;
    }
    Ok(())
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
        return format!(": {prefix}");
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
            ": ERROR 1062 (23000) at line 42"
        );
        assert_eq!(
            mysql_error_summary(b"ERROR 2003 (HY000): Connection refused"),
            ": ERROR 2003 (HY000)"
        );
    }
}
