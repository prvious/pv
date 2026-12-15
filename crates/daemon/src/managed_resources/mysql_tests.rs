use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use pv_fake::Persona;
use state::testing::test_home;
use state::{Database, ProjectRecord, PvPaths, ResourceAllocationInput, ResourceTrack};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use super::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST, RuntimeCatalog,
    mysql::{MysqlAdmin, MysqlRuntimeAdapter, TIME_ZONE_QUERY, TimeZoneTables, ZONEINFO},
    sql::{DatabaseAction, SqlEngine, sql_env},
    tests::runtime_settings,
};
use crate::{
    DaemonError,
    artifact_fixture::seed_release,
    test_host::{RuntimeGuard, link_project, read_dotenv, runtime_metadata},
};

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
        19_002,
        "mysql_refreshes_ready_allocation_env_when_the_port_changes",
        (admin.take_operations().await, allocations),
    );
    Ok(())
}

#[tokio::test]
async fn mysql_reconciliation_creates_database_allocation_and_renders_env() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let project = link_project_with_mysql_database_env(&paths, &tempdir.path().join("project"))?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(admin.adapter()?);
    seed_mysql_fixture_artifact(&paths, MYSQL_TRACK)?;

    let mut operations = Vec::new();
    // A failed import must not stop the allocation that follows it.
    for zones in ["unavailable", "empty", "populated"] {
        admin.0.lock().await.import_fails = zones == "unavailable";
        crate::jobs::reconcile_project_env(&paths, &project.id, &catalog).await?;
        operations.push((zones, admin.take_operations().await));
    }
    let metadata = paths.resource_runtime_metadata("mysql", MYSQL_TRACK);
    let database = Database::open(&paths)?;
    let ports = database.assigned_ports()?;
    let port = ports[0].port;
    assert_mysql_snapshot(
        tempdir.path(),
        port,
        "mysql_reconciliation_creates_database_allocation_and_renders_env",
        (
            operations,
            read_dotenv(&project)?,
            database.managed_resource_track("mysql", MYSQL_TRACK)?,
            ports,
            database.resource_allocations(&project.id, "mysql")?,
            database.runtime_observed_states()?,
            runtime_metadata(&metadata)?,
        ),
    );
    runtimes.cleanup().await?;
    assert!(!state::fs::path_entry_exists(&metadata)?);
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

pub(super) fn seed_mysql_fixture_artifact(paths: &PvPaths, track: &str) -> Result<()> {
    seed_release(paths, "mysql", track, MYSQL_ARTIFACT_VERSION, |release| {
        pv_fake::install(&release.join("bin/mysqld"), Persona::Mysqld)
    })?;
    Ok(())
}

fn assert_mysql_snapshot(
    tempdir: &Utf8Path,
    port: u16,
    name: &'static str,
    snapshot: impl std::fmt::Debug,
) {
    let mut settings = runtime_settings(tempdir, &[(port, "<mysql_port>")]);
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r#"id: "allocation_[0-9]{6}""#, r#"id: "<allocation_id>""#);
    settings.bind(|| assert_debug_snapshot!(name, snapshot));
}

#[derive(Default)]
pub(super) struct RecordingMysqlAdmin(Mutex<RecordedSession>);

#[derive(Default)]
struct RecordedSession {
    operations: Vec<(String, String)>,
    zones_loaded: bool,
    import_fails: bool,
    rejected_allocation: Option<&'static str>,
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

    pub(super) async fn reject_allocation(&self, name: &'static str) {
        self.0.lock().await.rejected_allocation = Some(name);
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

    async fn execute(
        &self,
        _port: u16,
        action: DatabaseAction,
        database: &str,
    ) -> Result<(), DaemonError> {
        let mut session = self.0.lock().await;
        session.record(database, action.statement(SqlEngine::Mysql, database)?);
        if let Some(name) = session.rejected_allocation
            && database.ends_with(&format!("_{name}"))
        {
            return Err(DaemonError::unexpected(format!(
                "fixture rejected allocation `{name}`"
            )));
        }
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
