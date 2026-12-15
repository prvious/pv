use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use camino::Utf8Path;
use insta::{Settings, assert_debug_snapshot};
use pv_fake::Persona;
use serde_json::{Value, json};
use state::testing::{project_input, test_home};
use state::{Database, ProjectRecord, PvPaths, ResourceAllocationInput, ResourceTrack};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use super::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST, RuntimeCatalog,
    mysql::{MysqlAdmin, MysqlRuntimeAdapter, TIME_ZONE_QUERY, TimeZoneTables, ZONEINFO},
    sql::{SqlEngine, create_database_statement, drop_database_statement, sql_env},
};
use crate::{DaemonError, test_host::RuntimeGuard};

const MYSQL_TRACK: &str = "8.0";
const MYSQL_ARTIFACT_VERSION: &str = "8.0.35-pv1";

fn mysql_context(paths: &PvPaths, root: &Utf8Path, port: u16) -> ManagedResourceRuntimeContext {
    ManagedResourceRuntimeContext {
        resource_name: "mysql".to_string(),
        track: MYSQL_TRACK.to_string(),
        artifact_path: root.join("mysql-artifact"),
        data_dir: paths.resource_data_dir("mysql", MYSQL_TRACK),
        ports: BTreeMap::from([("mysql".to_string(), port)]),
        env: BTreeMap::new(),
    }
}

#[test]
fn mysql_runtime_arguments_disable_x_protocol() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let adapter = MysqlRuntimeAdapter::new();
    let context = mysql_context(&paths, tempdir.path(), 3307);

    let spec = adapter.build_process_spec(&paths, &context)?;

    assert_eq!(
        spec.arguments.first().map(String::as_str),
        Some("--no-defaults")
    );
    assert!(
        spec.arguments
            .iter()
            .any(|argument| argument == "--mysqlx=0"),
        "MySQL runtime args must disable X Protocol: {:#?}",
        spec.arguments
    );
    assert_mysql_snapshot(
        tempdir.path(),
        "mysql_runtime_arguments_disable_x_protocol",
        spec.arguments,
    )?;

    Ok(())
}

#[tokio::test]
async fn mysql_allocation_cleanup_drops_only_the_named_database() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    let adapter = admin.adapter()?;
    let context = mysql_context(&paths, tempdir.path(), 3307);

    adapter.delete_allocation(&context, "acme_app_db").await?;

    assert_debug_snapshot!(admin.take_operations().await);

    Ok(())
}

#[tokio::test]
async fn mysql_refreshes_ready_allocation_env_when_the_port_changes() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = link_project_with_mysql_database_env(&paths, &tempdir.path().join("project"))?;
    let mut database = Database::open(&paths)?;
    let name = "acme_test_app_db";
    database.replace_project_managed_resources(
        &project.id,
        &[ResourceTrack::new("mysql", MYSQL_TRACK)],
    )?;
    database.replace_project_resource_allocations(
        &project.id,
        "mysql",
        MYSQL_TRACK,
        &[ResourceAllocationInput::new("app-db", name)],
    )?;
    let ready = database.mark_resource_allocation_ready(
        &project.id,
        "mysql",
        MYSQL_TRACK,
        "app-db",
        &sql_env(SqlEngine::Mysql, 19_001, Some(name)),
    )?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    let adapter = admin.adapter()?;
    let context = mysql_context(&paths, tempdir.path(), 19_002);
    adapter
        .reconcile_allocations(
            &paths,
            &mut database,
            &context,
            std::slice::from_ref(&ready),
        )
        .await?;
    let allocations = database.resource_allocations(&project.id, "mysql")?;
    assert_eq!(allocations[0].id, ready.id);
    assert_eq!(
        allocations[0].env,
        sql_env(SqlEngine::Mysql, 19_002, Some(name))
    );
    assert_mysql_snapshot(
        tempdir.path(),
        "mysql_refreshes_ready_allocation_env_when_the_port_changes",
        (admin.take_operations().await, allocations),
    )
}

#[tokio::test]
async fn mysql_reconciliation_creates_database_allocation_and_renders_env() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = link_project_with_mysql_database_env(&paths, &tempdir.path().join("project"))?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    let catalog = RuntimeCatalog::for_manifest(resources::default_artifact_manifest_url())?
        .with_adapter(admin.adapter()?);
    let mut runtimes = RuntimeGuard::new(&paths)?;
    seed_mysql_fixture_artifact(&paths, MYSQL_TRACK)?;

    let mut operations = Vec::new();
    // A failed import must not stop the allocation that follows it.
    for zones in ["unavailable", "empty", "populated"] {
        admin.0.lock().await.import_fails = zones == "unavailable";
        crate::jobs::reconcile_project_env(&paths, &project.id, &catalog).await?;
        operations.push((zones, admin.take_operations().await));
    }
    let snapshot = {
        let database = Database::open(&paths)?;

        (
            operations,
            read_dotenv(&project)?,
            database.managed_resource_track("mysql", MYSQL_TRACK)?,
            database.assigned_ports()?,
            database.resource_allocations(&project.id, "mysql")?,
            database.runtime_observed_states()?,
            read_runtime_metadata(&paths, MYSQL_TRACK)?,
        )
    };

    assert_mysql_snapshot(
        tempdir.path(),
        "mysql_reconciliation_creates_database_allocation_and_renders_env",
        snapshot,
    )?;
    runtimes.cleanup().await?;

    Ok(())
}

fn link_project_with_mysql_database_env(
    paths: &PvPaths,
    project_path: &Utf8Path,
) -> Result<ProjectRecord> {
    link_project(
        paths,
        project_path,
        "acme.test",
        r#"env:
  APP_URL: "${url}"
mysql:
  version: "8.0"
  env:
    DB_HOST: "${host}"
    DB_PORT: "${port}"
    DB_USERNAME: "${username}"
    DB_PASSWORD: "${password}"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
        DATABASE_URL: "${url}"
"#,
    )
}

fn link_project(
    paths: &PvPaths,
    project_path: &Utf8Path,
    primary_hostname: &str,
    config_source: &str,
) -> Result<ProjectRecord> {
    let config_path = project_path.join("pv.yml");

    state::fs::write_sensitive_file(&config_path, config_source)?;

    let mut database = Database::open(paths)?;
    let result = database.link_project(project_input(project_path, primary_hostname, None))?;

    Ok(result.project)
}

fn read_dotenv(project: &ProjectRecord) -> Result<String> {
    state::fs::read_to_string(&project.path.join(".env")).map_err(Into::into)
}

fn read_runtime_metadata(paths: &PvPaths, track: &str) -> Result<Value> {
    let content = state::fs::read_to_string(&paths.resource_runtime_metadata("mysql", track))?;
    let mut metadata: Value = serde_json::from_str(&content)?;
    if let Some(monitor_instance) = metadata.get_mut("monitor_instance") {
        *monitor_instance = json!("<monitor-instance>");
    }

    Ok(metadata)
}

fn seed_mysql_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    let release_path = paths
        .resources()
        .join("mysql")
        .join(track)
        .join(format!("releases/{MYSQL_ARTIFACT_VERSION}"));
    pv_fake::install(&release_path.join("bin/mysqld"), Persona::Mysqld)?;
    let mut database = Database::open(paths)?;
    database.record_managed_resource_track_installed(
        "mysql",
        track,
        MYSQL_ARTIFACT_VERSION,
        &release_path,
    )?;

    Ok(())
}

fn assert_mysql_snapshot(
    tempdir: &Utf8Path,
    name: &'static str,
    snapshot: impl std::fmt::Debug,
) -> Result<()> {
    let mut settings = Settings::clone_current();

    settings.add_filter(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<timestamp>");
    settings.add_filter(&regex_literal(tempdir.as_str()), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(
        r#"project_id: "[a-z0-9]{10}""#,
        r#"project_id: "<project_id>""#,
    );
    settings.add_filter(r#"id: "allocation_[0-9]{6}""#, r#"id: "<allocation_id>""#);
    settings.add_filter(r"Number\(\d+\)", "Number(<pid>)");
    settings.add_filter(r"127\.0\.0\.1:\d+", "127.0.0.1:<mysql_port>");
    settings.add_filter(r"DB_PORT=\d+", "DB_PORT=<mysql_port>");
    settings.add_filter(r#""port": "\d+""#, r#""port": "<mysql_port>""#);
    settings.add_filter(r#"String\("\d+"\)"#, r#"String("<mysql_port>")"#);
    settings.add_filter(r#""--port","\d+""#, r#""--port","<mysql_port>""#);
    settings.add_filter(r"port: \d+", "port: <mysql_port>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
        Ok::<(), anyhow::Error>(())
    })?;

    Ok(())
}

fn regex_literal(value: &str) -> String {
    let mut literal = String::new();

    for character in value.chars() {
        if matches!(
            character,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            literal.push('\\');
        }
        literal.push(character);
    }

    literal
}

#[derive(Default)]
pub(super) struct RecordingMysqlAdmin(Mutex<RecordedSession>);

#[derive(Default)]
struct RecordedSession {
    operations: Vec<(String, String)>,
    zones_loaded: bool,
    import_fails: bool,
}

impl RecordedSession {
    fn record(&mut self, database: &str, statement: String) {
        self.operations.push((database.to_owned(), statement));
    }
}

impl RecordingMysqlAdmin {
    pub(super) fn adapter(self: &Arc<Self>) -> Result<MysqlRuntimeAdapter> {
        Ok(MysqlRuntimeAdapter::with_admin(
            self.clone(),
            pv_fake::port()?,
        ))
    }

    async fn take_operations(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.0.lock().await.operations)
    }
}

#[async_trait]
impl MysqlAdmin for RecordingMysqlAdmin {
    async fn ping_admin(&self, port: u16) -> Result<(), DaemonError> {
        TcpStream::connect((RESOURCE_HOST, port)).await?;
        Ok(())
    }

    async fn ensure_time_zones(
        &self,
        _port: u16,
        artifact_path: &Utf8Path,
    ) -> Result<(), DaemonError> {
        self.0.lock().await.ensure_time_zones(artifact_path).await
    }

    async fn create_database_if_missing(
        &self,
        _port: u16,
        database: &str,
    ) -> Result<(), DaemonError> {
        self.0.lock().await.record(
            database,
            create_database_statement(SqlEngine::Mysql, database)?,
        );
        Ok(())
    }

    async fn drop_database_if_exists(&self, _port: u16, database: &str) -> Result<(), DaemonError> {
        self.0.lock().await.record(
            database,
            drop_database_statement(SqlEngine::Mysql, database)?,
        );
        Ok(())
    }
}

impl TimeZoneTables for RecordedSession {
    async fn has_time_zones(&mut self) -> Result<bool, DaemonError> {
        self.record("mysql", TIME_ZONE_QUERY.to_owned());
        Ok(self.zones_loaded)
    }

    async fn import_time_zones(&mut self, converter: &Utf8Path) -> Result<(), DaemonError> {
        self.record("mysql", format!("{converter} {ZONEINFO}"));
        if self.import_fails {
            return Err(io::Error::other("no zone data").into());
        }
        self.zones_loaded = true;
        Ok(())
    }
}
