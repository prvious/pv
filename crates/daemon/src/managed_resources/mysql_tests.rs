use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use anyhow::Result;
use camino::Utf8Path;
use insta::{Settings, assert_debug_snapshot};
use pv_fake::Persona;
use state::testing::test_home;
use state::{Database, ProjectRecord, PvPaths, ResourceTrack};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use super::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST, RuntimeCatalog,
    mysql::{TIME_ZONE_QUERY, TimeZoneTables, ZONEINFO},
    sql::{DatabaseAction, SqlAdmin, SqlEndpoint, SqlEngine, sql_env},
    tests::runtime_settings,
};
use crate::{
    DaemonError,
    artifact_fixture::seed_release,
    test_host::{RuntimeGuard, link_project, read_dotenv, runtime_metadata},
};

const MYSQL_TRACK: &str = "8.0";
const MYSQL_ARTIFACT_VERSION: &str = "8.0.35-pv1";

#[tokio::test]
async fn mysql_refreshes_allocation_port_and_drops_only_the_named_database() -> Result<()> {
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
        &[("app-db", name)],
    )?;
    let ready = database.mark_resource_allocation_ready(
        &database.resource_allocation(&project.id, "mysql", "app-db", None)?,
        &sql_env(SqlEngine::Mysql, 19_001, Some(name)),
    )?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    let port = 19_002;
    let context = mysql_context(&paths, tempdir.path(), port);
    admin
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
        sql_env(SqlEngine::Mysql, port, Some(name))
    );
    admin
        .delete_allocation(&context, &ready.generated_name, &[])
        .await?;
    let observed = (admin.take_operations().await, allocations);
    mysql_settings(tempdir.path(), port).bind(|| assert_debug_snapshot!(observed));
    Ok(())
}

#[tokio::test]
async fn database_cleanup_drops_only_copies_that_belong_to_no_other_recorded_name() -> Result<()> {
    let (tempdir, paths) = test_home()?;
    let context = mysql_context(&paths, tempdir.path(), 19_002);
    let databases = [
        "ACME_APP_1",
        "acme_app",
        "acme_app1",
        "acme_app_",
        "acme_app_1",
        "acme_app_100",
        "acme_app_1_1",
        "acme_app_2025",
        "acme_app_42",
        "acme_app_backup",
        "acme_app_test",
        "acme_app_test_",
        "acme_app_test_1",
        "acme_app_test_100",
        "acme_app_test_16",
        "acme_app_v2",
        "acme_app_v2_1",
        "acmexapp_1",
        "mysql",
        "other_acme_app_1",
    ];
    let mut observed = Vec::new();
    for (name, other_names) in [
        ("acme_app", &[][..]),
        ("acme_app", &["acme_app_42", "acme_app_v2"]),
        // Either name could have the `acme_app_test_<N>` copies, so the last one cleaned up
        // takes them.
        ("acme_app", &["acme_app_test"]),
        ("acme_app_test", &["acme_app"]),
        ("acme_app_test", &[]),
    ] {
        let admin = RecordingMysqlAdmin::with_databases(&databases).await;
        let recorded = other_names
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        admin.delete_allocation(&context, name, &recorded).await?;
        observed.push((name, other_names, admin.take_dropped().await));
    }
    assert_debug_snapshot!(observed);

    // A copy that can't be dropped stops the cleanup before the database itself. The next one
    // drops what is left, so together they drop the same databases in the same order.
    let admin = RecordingMysqlAdmin::with_databases(&databases).await;
    admin.reject_allocation("test_1").await;
    let failed = admin.delete_allocation(&context, "acme_app", &[]).await;
    assert!(failed.is_err());
    admin.0.lock().await.rejected_allocation = None;
    admin.delete_allocation(&context, "acme_app", &[]).await?;
    assert_eq!(admin.take_dropped().await, observed[0].2);
    Ok(())
}

#[tokio::test]
async fn mysql_reconciliation_creates_database_allocation_and_renders_env() -> Result<()> {
    let (tempdir, paths, mut runtimes) = RuntimeGuard::home()?;
    let project = link_project_with_mysql_database_env(&paths, &tempdir.path().join("project"))?;
    let admin = Arc::new(RecordingMysqlAdmin::default());
    let catalog = RuntimeCatalog::without_adapters()?.with_adapter(admin.clone());
    pv_fake::seed_resource_port(&mut Database::open(&paths)?, "mysql", MYSQL_TRACK, "mysql")?;
    seed_mysql_fixture_artifact(&paths, MYSQL_TRACK)?;

    let mut operations = Vec::new();
    // A failed import must not stop the allocation that follows it.
    for zones in ["unavailable", "empty", "populated"] {
        admin.0.lock().await.import_fails = zones == "unavailable";
        crate::jobs::tests::reconcile_project_env(&paths, &project.id, &catalog).await?;
        operations.push((zones, admin.take_operations().await));
    }
    let metadata = paths.resource_runtime_metadata("mysql", MYSQL_TRACK);
    let database = Database::open(&paths)?;
    let ports = database.assigned_ports()?;
    let port = ports[0].port;
    let observed = (
        operations,
        read_dotenv(&project)?,
        database.managed_resource_track("mysql", MYSQL_TRACK)?,
        ports,
        database.resource_allocations(&project.id, "mysql")?,
        database.runtime_observed_states()?,
        runtime_metadata(&metadata)?,
    );
    mysql_settings(tempdir.path(), port).bind(|| assert_debug_snapshot!(observed));
    runtimes.cleanup().await?;
    assert!(!state::fs::path_entry_exists(&metadata)?);
    Ok(())
}

fn mysql_context(paths: &PvPaths, root: &Utf8Path, port: u16) -> ManagedResourceRuntimeContext {
    ManagedResourceRuntimeContext {
        resource_name: "mysql".to_string(),
        track: MYSQL_TRACK.to_string(),
        artifact_path: root.join("mysql-artifact"),
        data_dir: paths.resource_data_dir("mysql", MYSQL_TRACK),
        ports: BTreeMap::from([("mysql".to_string(), port)]),
        env: BTreeMap::new(),
        postgres_admin: None,
    }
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

fn mysql_settings(tempdir: &Utf8Path, port: u16) -> Settings {
    let mut settings = runtime_settings(tempdir, &[(port, "<mysql_port>")]);
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r#"id: "allocation_[0-9]{6}""#, r#"id: "<allocation_id>""#);
    settings
}

#[derive(Default)]
pub(super) struct RecordingMysqlAdmin(Mutex<RecordedSession>);

#[derive(Default)]
struct RecordedSession {
    operations: Vec<(String, String)>,
    databases: BTreeSet<String>,
    dropped: Vec<String>,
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
    async fn with_databases(databases: &[&str]) -> Arc<Self> {
        let admin = Self::default();
        admin.0.lock().await.databases = databases.iter().map(ToString::to_string).collect();
        Arc::new(admin)
    }

    async fn take_dropped(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().await.dropped)
    }

    pub(super) async fn reject_allocation(&self, name: &'static str) {
        self.0.lock().await.rejected_allocation = Some(name);
    }

    async fn take_operations(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.0.lock().await.operations)
    }
}

impl SqlAdmin for Arc<RecordingMysqlAdmin> {
    fn engine(&self) -> SqlEngine {
        SqlEngine::Mysql
    }

    async fn ping_admin(self, server: SqlEndpoint) -> crate::Result<()> {
        TcpStream::connect((RESOURCE_HOST, server.port)).await?;
        Ok(())
    }

    async fn ensure_time_zones(&self, _port: u16, artifact_path: &Utf8Path) -> crate::Result<()> {
        self.0.lock().await.ensure_time_zones(artifact_path).await
    }

    async fn execute(
        &self,
        _server: &SqlEndpoint,
        action: DatabaseAction,
        database: &str,
    ) -> crate::Result<()> {
        let mut session = self.0.lock().await;
        session.record(database, action.statement(SqlEngine::Mysql, database)?);
        if let Some(name) = session.rejected_allocation
            && database.ends_with(&format!("_{name}"))
        {
            return Err(DaemonError::unexpected(format!(
                "fixture rejected allocation `{name}`"
            )));
        }
        if matches!(action, DatabaseAction::Drop) && session.databases.remove(database) {
            session.dropped.push(database.to_owned());
        }
        Ok(())
    }

    async fn databases(&self, _server: &SqlEndpoint) -> crate::Result<Vec<String>> {
        Ok(self.0.lock().await.databases.iter().cloned().collect())
    }
}

impl TimeZoneTables for RecordedSession {
    async fn has_time_zones(&mut self) -> crate::Result<bool> {
        self.record("mysql", TIME_ZONE_QUERY.to_owned());
        Ok(self.zones_loaded)
    }

    async fn import_time_zones(&mut self, converter: &Utf8Path) -> crate::Result<()> {
        self.record("mysql", format!("{converter} {ZONEINFO}"));
        if self.import_fails {
            return Err(io::Error::other("no zone data").into());
        }
        self.zones_loaded = true;
        Ok(())
    }
}
