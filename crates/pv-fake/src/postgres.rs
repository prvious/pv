//! The `initdb` and `postgres` personas: the parts of PostgreSQL that PV's adapter and SQL client
//! use, following recordings of PostgreSQL 18.4 started by PV.
//!
//! `initdb` writes the persona's own files to the data directory: `PG_VERSION`, which PV checks,
//! the role in `initdb.username` and `initdb.password`, and one file per database under
//! `databases/`, so databases outlive a restart as real ones do.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use camino::{Utf8Path, Utf8PathBuf};
use futures_util::stream;
use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::sasl::scram::{ScramAuth, gen_salted_password};
use pgwire::api::auth::{
    AuthSource, DefaultServerParameterProvider, LoginInfo, Password, StartupHandler,
};
use pgwire::api::portal::{Format, Portal};
use pgwire::api::query::ExtendedQueryHandler;
use pgwire::api::results::{
    DataRowEncoder, DescribePortalResponse, DescribeStatementResponse, FieldInfo, QueryResponse,
    Response, Tag,
};
use pgwire::api::stmt::{NoopQueryParser, StoredStatement};
use pgwire::api::{ClientInfo, ErrorHandler, PgWireServerHandlers, Type};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::tokio::process_socket;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{FakeSettings, accept};

const PG_VERSION: &str = "18\n";
const SERVER_VERSION: &str = "18.4";
/// PostgreSQL's default `scram_iterations`.
const SCRAM_ITERATIONS: usize = 4096;
const SCRAM_SALT: &[u8] = b"pv-fake-postgres";
/// The databases `initdb` creates.
const INITIAL_DATABASES: [&str; 3] = ["postgres", "template0", "template1"];
const SELECT_ONE: &str = "SELECT 1";
const MAX_LOCKS_PER_TRANSACTION: &str = "max_locks_per_transaction";
const PG_STAT_STATEMENTS_TRACK: &str = "pg_stat_statements.track";
const DATABASE_EXISTS: &str = "SELECT 1 FROM pg_database WHERE datname = $1";
const SHADOWED_SETTINGS: &str = concat!(
    "WITH settings AS (SELECT lower(name COLLATE \"C\") AS name, sourcefile ",
    "FROM pg_catalog.pg_file_settings) ",
    "SELECT name FROM settings WHERE sourcefile = $1 ",
    "INTERSECT SELECT name FROM settings WHERE sourcefile NOT IN ($1, $2) ORDER BY name"
);
const USER_SETTING_ERRORS: &str = concat!(
    "SELECT name, sourcefile, sourceline, error FROM pg_catalog.pg_file_settings ",
    "WHERE sourcefile NOT IN ($1, $2) AND error IS NOT NULL ",
    "ORDER BY seqno"
);

pub(crate) enum Postgres {
    Exited(u8),
    Serving(Clients),
}

/// Handles PV's `initdb` arguments and returns its exit code.
pub(crate) fn initdb(argv: &[String]) -> Result<u8> {
    let (mut data_dir, mut username, mut password_file) = (None, None, None);
    // Without these, initdb on a host with no locale environment creates a SQL_ASCII cluster.
    let (mut utf8, mut locale) = (false, false);
    let mut arguments = argv.iter().skip(1);
    while let Some(flag) = arguments.next() {
        let Some(value) = arguments.next() else {
            bail!("initdb {flag} needs a value");
        };
        match flag.as_str() {
            "-D" => data_dir = Some(Utf8PathBuf::from(value)),
            "--encoding" if value == "UTF8" => utf8 = true,
            "--locale" if matches!(value.as_str(), "en_US.UTF-8" | "C.UTF-8") => locale = true,
            "--username" => username = Some(value),
            "--pwfile" => password_file = Some(Utf8PathBuf::from(value)),
            // The `postgres` persona only signs clients in with SCRAM, and serves no Unix socket.
            "--auth-host" if value == "scram-sha-256" => {}
            "--auth-local" => {}
            _ => bail!("unexpected initdb argument {flag} {value}"),
        }
    }
    let (Some(data_dir), Some(username), Some(password_file), true, true) =
        (data_dir, username, password_file, utf8, locale)
    else {
        bail!(
            "expected `initdb -D <dir> --encoding UTF8 --locale <UTF-8 locale> --username <name> \
             --pwfile <file>`"
        );
    };
    if state::fs::path_is_directory(&data_dir)? && !state::fs::read_dir_paths(&data_dir)?.is_empty()
    {
        // initdb's message for a data directory that isn't empty.
        let _write_result = write!(
            io::stderr(),
            "initdb: error: directory \"{data_dir}\" exists but is not empty\ninitdb: hint: If \
             you want to create a new database system, either remove or empty the directory \
             \"{data_dir}\" or run initdb with an argument other than \"{data_dir}\".\n"
        );
        return Ok(1);
    }
    let password = state::fs::read_to_string(&password_file)?;
    // initdb reads the password from the file's first line.
    let password = password.lines().next().unwrap_or_default();

    state::fs::ensure_user_dir(&data_dir)?;
    state::fs::ensure_user_dir(&data_dir.join("databases"))?;
    for database in INITIAL_DATABASES {
        state::fs::write_sensitive_file(&database_path(&data_dir, database), "")?;
    }
    state::fs::write_sensitive_file(&data_dir.join("initdb.username"), username)?;
    state::fs::write_sensitive_file(&data_dir.join("initdb.password"), password)?;
    // Last: PV takes `PG_VERSION` to mean the data directory is initialized.
    state::fs::write_sensitive_file(&data_dir.join("PG_VERSION"), PG_VERSION)?;

    Ok(0)
}

/// Handles PV's pinned configuration and one-shot `-C` checks.
pub(crate) async fn start(argv: &[String], scenario: &FakeSettings) -> Result<Postgres> {
    let (mut data_dir, mut host, mut port) = (None, None, None);
    let mut check = false;
    let mut arguments = argv.iter().skip(1);
    while let Some(flag) = arguments.next() {
        let Some(value) = arguments.next() else {
            bail!("postgres {flag} needs a value");
        };
        match flag.as_str() {
            "-D" => {}
            "-C" if value == MAX_LOCKS_PER_TRANSACTION => check = true,
            "-c" => match value.split_once('=') {
                Some(("data_directory", path)) => data_dir = Some(Utf8PathBuf::from(path)),
                Some(("listen_addresses", address)) => host = Some(address),
                Some(("port", value)) => port = Some(value.parse::<u16>()?),
                Some(("unix_socket_directories", "")) => {}
                Some(("dynamic_library_path", "$libdir")) => {}
                Some(("logging_collector", "off") | ("log_destination", "stderr")) => {}
                Some(("hba_file" | "ident_file", _)) => {}
                _ => bail!("unexpected postgres setting {value}"),
            },
            _ => bail!("unexpected postgres argument {flag}"),
        }
    }
    let (Some(data_dir), Some(host), Some(port)) = (data_dir, host, port) else {
        bail!("expected postgres data_directory, listen_addresses and port settings");
    };
    if !state::fs::path_is_file(&data_dir.join("PG_VERSION"))? {
        bail!("{data_dir} is not a database cluster; initdb hasn't run");
    }
    let generated = state::fs::read_to_string(&data_dir.join("postgresql.conf"))?;
    let (user_config, settings) = included_settings(&generated)?;
    let auto = optional_auto_settings(&data_dir.join("postgresql.auto.conf"))?;
    // PV emits its defaults before the user include. PostgreSQL reads ALTER SYSTEM entries last.
    let file_setting = |name| {
        [&auto, &settings, &generated]
            .into_iter()
            .find_map(|source| setting(source, name))
            .map(|value| value.trim_matches('\''))
    };
    let locks = file_setting(MAX_LOCKS_PER_TRANSACTION).unwrap_or("64");
    if !locks.parse::<i32>().is_ok_and(|value| value >= 10) {
        let _result = writeln!(
            io::stderr(),
            "LOG:  {locks} is outside the valid range for parameter \"{MAX_LOCKS_PER_TRANSACTION}\" (10 .. 2147483647)\nFATAL:  configuration file \"{user_config}\" contains errors"
        );
        return Ok(Postgres::Exited(1));
    }
    if check {
        writeln!(io::stdout(), "{locks}")?;
        return Ok(Postgres::Exited(0));
    }
    let pg_stat_statements_preloaded =
        file_setting("shared_preload_libraries").is_some_and(|libraries| {
            libraries
                .split(',')
                .any(|name| name.trim() == "pg_stat_statements")
        });
    let password = state::fs::read_to_string(&data_dir.join("initdb.password"))?;
    let cluster = Arc::new(Cluster {
        username: state::fs::read_to_string(&data_dir.join("initdb.username"))?,
        salted_password: gen_salted_password(&password, SCRAM_SALT, SCRAM_ITERATIONS),
        data_dir,
        pg_stat_statements_preloaded,
        reject_file_settings_lookup: scenario.postgres_reject_file_settings_lookup,
        query_parser: Arc::new(NoopQueryParser::new()),
    });
    let listener = TcpListener::bind((host, port))
        .await
        .with_context(|| format!("binding PostgreSQL port {port}"))?;
    let address = listener.local_addr()?;
    let (open, closed) = mpsc::channel(1);
    let accepting = tokio::spawn(async move {
        loop {
            let stream = accept(&listener).await;
            let (cluster, open) = (cluster.clone(), open.clone());
            tokio::spawn(async move {
                // Held until the client disconnects.
                let _open = open;
                let _result = process_socket(stream, None, Handlers { cluster }).await;
            });
        }
    });

    Ok(Postgres::Serving(Clients {
        address,
        accepting,
        closed,
    }))
}

fn included_settings(generated: &str) -> Result<(Utf8PathBuf, String)> {
    let include = setting(generated, "include")
        .and_then(|value| value.strip_prefix('\'')?.strip_suffix('\''))
        .context("expected a PostgreSQL configuration include")?;
    let path = Utf8PathBuf::from(include.replace("''", "'").replace("\\\\", "\\"));
    let settings = state::fs::read_to_string(&path)?;
    Ok((path, settings))
}

fn optional_auto_settings(path: &Utf8Path) -> Result<String> {
    if state::fs::path_entry_exists(path)? {
        Ok(state::fs::read_to_string(path)?)
    } else {
        Ok(String::new())
    }
}

fn setting<'a>(settings: &'a str, name: &str) -> Option<&'a str> {
    settings.lines().rev().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim().eq_ignore_ascii_case(name)).then(|| value.trim())
    })
}

/// The connections a `postgres` persona serves.
pub(crate) struct Clients {
    pub(crate) address: SocketAddr,
    accepting: JoinHandle<()>,
    closed: mpsc::Receiver<()>,
}

impl Clients {
    /// Stops accepting connections and waits until every open one has closed, as PostgreSQL's
    /// smart shutdown does. ponytail: PostgreSQL keeps its port open and refuses new clients
    /// with `57P03`; the persona closes it.
    pub(crate) async fn closed(mut self) {
        self.accepting.abort();
        // The accept loop holds a sender too, dropped with the aborted task.
        let _cancelled = self.accepting.await;
        // `None` once every connection's sender is dropped; nothing is ever sent.
        let _none = self.closed.recv().await;
    }
}

/// A data directory and the role `initdb` created in it.
#[derive(Debug)]
struct Cluster {
    data_dir: Utf8PathBuf,
    username: String,
    salted_password: Vec<u8>,
    pg_stat_statements_preloaded: bool,
    reject_file_settings_lookup: bool,
    query_parser: Arc<NoopQueryParser>,
}

impl Cluster {
    /// The file standing for a database, or `None` for a name PV never creates.
    fn database(&self, name: &str) -> Option<Utf8PathBuf> {
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');

        valid.then(|| database_path(&self.data_dir, name))
    }

    fn database_exists(&self, name: &str) -> bool {
        self.database(name)
            .is_some_and(|path| state::fs::path_exists(&path))
    }

    fn create_database(&self, name: &str) -> PgWireResult<Response> {
        let Some(path) = self.database(name) else {
            return Err(unsupported(&format!("CREATE DATABASE \"{name}\"")));
        };
        if state::fs::path_exists(&path) {
            return Err(error(
                "ERROR",
                "42P04",
                format!("database \"{name}\" already exists"),
            ));
        }
        state::fs::write_sensitive_file(&path, "")
            .map_err(|source| PgWireError::ApiError(Box::new(source)))?;

        Ok(Response::Execution(Tag::new("CREATE DATABASE")))
    }

    /// `DROP DATABASE IF EXISTS`, which succeeds when the database is already gone.
    fn drop_database(&self, name: &str) -> PgWireResult<Response> {
        let Some(path) = self.database(name) else {
            return Err(unsupported(&format!("DROP DATABASE \"{name}\"")));
        };
        state::fs::remove_file_if_exists(&path)
            .map_err(|source| PgWireError::ApiError(Box::new(source)))?;

        Ok(Response::Execution(Tag::new("DROP DATABASE")))
    }
}

fn database_path(data_dir: &Utf8Path, name: &str) -> Utf8PathBuf {
    data_dir.join("databases").join(name)
}

#[async_trait]
impl AuthSource for Cluster {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        let user = login.user().unwrap_or_default();
        if user != self.username {
            // PostgreSQL refuses an unknown role as it does a wrong password.
            return Err(PgWireError::InvalidPassword(user.to_owned()));
        }

        Ok(Password::new(
            Some(SCRAM_SALT.to_vec()),
            self.salted_password.clone(),
        ))
    }
}

/// The statements PV's SQL client sends.
enum Statement {
    SelectOne,
    DatabaseExists,
    ShadowedSettings,
    UnappliedSettings,
    CreateDatabase(String),
    DropDatabase(String),
}

impl Statement {
    fn parse(sql: &str) -> PgWireResult<Self> {
        if sql == SELECT_ONE {
            return Ok(Self::SelectOne);
        }
        if sql == DATABASE_EXISTS {
            return Ok(Self::DatabaseExists);
        }
        if sql == SHADOWED_SETTINGS {
            return Ok(Self::ShadowedSettings);
        }
        if sql == USER_SETTING_ERRORS {
            return Ok(Self::UnappliedSettings);
        }
        if let Some(name) = sql
            .strip_prefix("CREATE DATABASE \"")
            .and_then(|rest| rest.strip_suffix('"'))
        {
            return Ok(Self::CreateDatabase(name.to_owned()));
        }
        match sql
            .strip_prefix("DROP DATABASE IF EXISTS \"")
            .and_then(|rest| rest.strip_suffix("\" WITH (FORCE)"))
        {
            Some(name) => Ok(Self::DropDatabase(name.to_owned())),
            None => Err(unsupported(sql)),
        }
    }

    fn parameter_types(&self) -> Vec<Type> {
        match self {
            Self::DatabaseExists => vec![Type::TEXT],
            Self::ShadowedSettings | Self::UnappliedSettings => vec![Type::TEXT, Type::TEXT],
            Self::SelectOne | Self::CreateDatabase(_) | Self::DropDatabase(_) => Vec::new(),
        }
    }

    /// Both queries return one unnamed `int4` column, as `SELECT 1` does.
    fn columns(&self, format: &Format) -> Vec<FieldInfo> {
        match self {
            Self::SelectOne | Self::DatabaseExists => vec![FieldInfo::new(
                "?column?".to_owned(),
                None,
                None,
                Type::INT4,
                format.format_for(0),
            )],
            Self::ShadowedSettings => vec![FieldInfo::new(
                "name".to_owned(),
                None,
                None,
                Type::TEXT,
                format.format_for(0),
            )],
            Self::UnappliedSettings => [
                ("name", Type::TEXT),
                ("sourcefile", Type::TEXT),
                ("sourceline", Type::INT4),
                ("error", Type::TEXT),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (name, data_type))| {
                FieldInfo::new(
                    name.to_owned(),
                    None,
                    None,
                    data_type,
                    format.format_for(index),
                )
            })
            .collect(),
            Self::CreateDatabase(_) | Self::DropDatabase(_) => Vec::new(),
        }
    }
}

fn ones(columns: Vec<FieldInfo>, count: usize) -> PgWireResult<Response> {
    let columns = Arc::new(columns);
    let rows = (0..count)
        .map(|_index| {
            let mut encoder = DataRowEncoder::new(columns.clone());
            encoder.encode_field(&1_i32)?;
            Ok(encoder.take_row())
        })
        .collect::<Vec<_>>();

    Ok(Response::Query(QueryResponse::new(
        columns,
        stream::iter(rows),
    )))
}

#[async_trait]
impl ExtendedQueryHandler for Cluster {
    type Statement = String;
    type QueryParser = NoopQueryParser;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        self.query_parser.clone()
    }

    async fn do_query<C>(
        &self,
        _client: &mut C,
        portal: &Portal<Self::Statement>,
        _max_rows: usize,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let statement = Statement::parse(&portal.statement.statement)?;
        let columns = statement.columns(&portal.result_column_format);
        let expected_config = self.data_dir.join("postgresql.conf");
        if matches!(
            statement,
            Statement::ShadowedSettings | Statement::UnappliedSettings
        ) {
            if self.reject_file_settings_lookup {
                return Err(error(
                    "ERROR",
                    "42501",
                    "permission denied for view pg_file_settings".to_owned(),
                ));
            }
            let auto_path = portal.parameter::<String>(0, &Type::TEXT)?;
            let config_path = portal.parameter::<String>(1, &Type::TEXT)?;
            let expected_auto = self.data_dir.join("postgresql.auto.conf");
            if auto_path.as_deref() != Some(expected_auto.as_str())
                || config_path.as_deref() != Some(expected_config.as_str())
            {
                return Err(unsupported(&portal.statement.statement));
            }
        }
        match statement {
            Statement::SelectOne => ones(columns, 1),
            Statement::DatabaseExists => {
                let name = portal.parameter::<String>(0, &Type::TEXT)?;
                let exists = name.is_some_and(|name| self.database_exists(&name));
                ones(columns, usize::from(exists))
            }
            Statement::ShadowedSettings => {
                let rows = (|| -> Result<_> {
                    let generated = state::fs::read_to_string(&expected_config)?;
                    let (_, user) = included_settings(&generated)?;
                    let auto = optional_auto_settings(&self.data_dir.join("postgresql.auto.conf"))?;
                    let name = MAX_LOCKS_PER_TRANSACTION;
                    let found = setting(&user, name).is_some() && setting(&auto, name).is_some();
                    let columns = Arc::new(columns);
                    let mut encoder = DataRowEncoder::new(columns.clone());
                    encoder.encode_field(&name)?;
                    let rows = found.then(|| Ok(encoder.take_row()));
                    Ok(Response::Query(QueryResponse::new(
                        columns,
                        stream::iter(rows),
                    )))
                })()
                .map_err(|source| PgWireError::ApiError(source.into()))?;
                Ok(rows)
            }
            Statement::UnappliedSettings => (|| -> Result<_> {
                let generated = state::fs::read_to_string(&expected_config)?;
                let (path, user) = included_settings(&generated)?;
                let auto = optional_auto_settings(&self.data_dir.join("postgresql.auto.conf"))?;
                let columns = Arc::new(columns);
                let mut rows = Vec::new();
                for (index, line) in user.lines().enumerate() {
                    let Some((name, value)) = line.split_once('=') else {
                        continue;
                    };
                    let name = name.trim();
                    let shadowed = setting(&auto, name).is_some()
                        || user
                            .lines()
                            .skip(index + 1)
                            .any(|later| setting(later, name).is_some());
                    // The module registers its setting only at startup, after the -C check.
                    if !shadowed
                        && self.pg_stat_statements_preloaded
                        && name.eq_ignore_ascii_case(PG_STAT_STATEMENTS_TRACK)
                        && value.trim() == "'invalid'"
                    {
                        let mut encoder = DataRowEncoder::new(columns.clone());
                        encoder.encode_field(&name)?;
                        encoder.encode_field(&path.as_str())?;
                        encoder.encode_field(&i32::try_from(index + 1)?)?;
                        encoder.encode_field(&"setting could not be applied")?;
                        rows.push(Ok(encoder.take_row()));
                    }
                }
                Ok(Response::Query(QueryResponse::new(
                    columns,
                    stream::iter(rows),
                )))
            })()
            .map_err(|source| PgWireError::ApiError(source.into())),
            Statement::CreateDatabase(name) => self.create_database(&name),
            Statement::DropDatabase(name) => self.drop_database(&name),
        }
    }

    async fn do_describe_statement<C>(
        &self,
        _client: &mut C,
        stored: &StoredStatement<Self::Statement>,
    ) -> PgWireResult<DescribeStatementResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let statement = Statement::parse(&stored.statement)?;

        Ok(DescribeStatementResponse::new(
            statement.parameter_types(),
            statement.columns(&Format::UnifiedText),
        ))
    }

    async fn do_describe_portal<C>(
        &self,
        _client: &mut C,
        portal: &Portal<Self::Statement>,
    ) -> PgWireResult<DescribePortalResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let statement = Statement::parse(&portal.statement.statement)?;

        Ok(DescribePortalResponse::new(
            statement.columns(&portal.result_column_format),
        ))
    }
}

/// One client connection's handlers.
struct Handlers {
    cluster: Arc<Cluster>,
}

impl PgWireServerHandlers for Handlers {
    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.cluster.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        let mut scram = ScramAuth::new(self.cluster.clone());
        scram.set_iterations(SCRAM_ITERATIONS);
        let mut parameters = DefaultServerParameterProvider::default();
        parameters.server_version = SERVER_VERSION.to_owned();

        Arc::new(SASLAuthStartupHandler::new(Arc::new(parameters)).with_scram(scram))
    }

    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        Arc::new(PostgresWording)
    }
}

/// Rewords pgwire's errors as PostgreSQL words them.
struct PostgresWording;

impl ErrorHandler for PostgresWording {
    fn on_error<C>(&self, _client: &C, error: &mut PgWireError)
    where
        C: ClientInfo,
    {
        if let PgWireError::InvalidPassword(user) = error {
            *error = self::error(
                "FATAL",
                "28P01",
                format!("password authentication failed for user \"{user}\""),
            );
        }
    }
}

fn error(severity: &str, code: &str, message: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        severity.to_owned(),
        code.to_owned(),
        message,
    )))
}

/// PV never sends anything else.
fn unsupported(sql: &str) -> PgWireError {
    error(
        "ERROR",
        "0A000",
        format!("the pv-fake postgres persona doesn't run {sql:?}"),
    )
}
