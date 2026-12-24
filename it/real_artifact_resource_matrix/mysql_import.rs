//! `pv mysql:import` against real MySQL: the account that replays a dump, its grants, and what
//! still works once PV locks it. Accounts are found through the server's own metadata, so PV
//! stays free to choose their names.
//!
//! Uses the manifest's artifacts like the rest of the matrix. To run without a manifest, set
//! `PV_E2E_MYSQL_ARTIFACTS` to a directory of unpacked MySQL builds, one per track:
//! `<directory>/8.4/bin/mysqld`.

use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use insta::assert_snapshot;
use platform::clock::{self, real};
use pv_fake::{ChildGuard, Signal, write_fixture};
use resources::testing::{local_mysql_home, real_artifact_home};
use resources::{ResourceAdapter, TrackSelector, UreqResourceHttpClient};
use state::testing::resource_only_input;
use state::{Database, PvPaths, RuntimeLifecycleLock};

use super::TEST_TIMEOUT;
use crate::{CommandOutput, command_output, finish_link};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/it/fixtures/mysql-import");

#[tokio::test]
#[ignore = "requires PV_E2E_MYSQL_ARTIFACTS, or PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn mysql_8_0_imports_through_a_restricted_account() -> Result<()> {
    imports_through_a_restricted_account("8.0", "8.0.46").await
}

#[tokio::test]
#[ignore = "requires PV_E2E_MYSQL_ARTIFACTS, or PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn mysql_8_4_imports_through_a_restricted_account() -> Result<()> {
    imports_through_a_restricted_account("8.4", "8.4.9").await
}

#[tokio::test]
#[ignore = "requires PV_E2E_MYSQL_ARTIFACTS, or PV_E2E_REAL_ARTIFACTS=1 and PV_E2E_ARTIFACT_MANIFEST_URL"]
async fn mysql_9_7_imports_through_a_restricted_account() -> Result<()> {
    imports_through_a_restricted_account("9.7", "9.7.0").await
}

async fn imports_through_a_restricted_account(track: &str, dumps: &str) -> Result<()> {
    let Some((tempdir, paths, artifact)) = mysql_home(track)? else {
        return Ok(());
    };
    // `pv` finds the Project by its working directory, which macOS reports without symlinks.
    let project = state::fs::canonicalize(tempdir.path())?.join("acme-app");
    write_fixture(
        &project.join("pv.yml"),
        &format!(
            r#"serve: false
mysql:
  version: "{track}"
  allocations:
    admin: {{}}
    analytics: {{}}
    mixed: {{}}
"#
        ),
    )?;
    let mut database = Database::open(&paths)?;
    let record = database
        .link_project(resource_only_input(&project, None))?
        .project;
    // Keep off 3306, which the machine's own MySQL may use.
    pv_fake::seed_resource_port(&mut database, "mysql", track, "mysql")?;
    pv_fake::seed_dns_port(&paths)?;
    pv_fake::install_monitor(&paths)?;
    pv_fake::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start(
        paths.clone(),
        daemon::HostIntegration::isolated(pv_fake::ports()?),
    )
    .await?;
    let scope = format!("project:{}", record.id);
    let reconciled = real::timeout(
        TEST_TIMEOUT,
        daemon::run_job(&paths, "reconcile", &scope, &mut ()),
    )
    .await;
    // MySQL keeps running without the daemon, whose jobs would compete for the import's lock.
    let shutdown = daemon.shutdown().await;

    let transcript = (|| {
        reconciled.context("creating the allocations timed out")??;
        shutdown?;
        let login = database.managed_resource_track("mysql", track)?.env;
        drop(database);
        // Another PV home recorded this port but owns a different MySQL data directory.
        let other = PvPaths::for_home(tempdir.path().join("other"));
        state::fs::ensure_layout(&other)?;
        state::fs::ensure_user_dir(&other.resource_data_dir("mysql", track))?;
        state::fs::copy_file_atomically(paths.db(), other.db())?;
        let app_options = tempdir.path().join("app.cnf");
        state::fs::write_sensitive_file(
            &app_options,
            &format!(
                "[client]\nprotocol=tcp\nhost={}\nport={}\nuser={}\npassword={}\n",
                login["host"], login["port"], login["username"], login["password"],
            ),
        )?;
        let mut import = Import {
            client: artifact.join("bin/mysql"),
            home: other.home().to_owned(),
            dump: tempdir.path().join("dump.sql"),
            project,
            app_options,
            accounts: Vec::new(),
        };
        let refused = finish_link(
            import.start("USE admin; CREATE TABLE wrong_track(id INT);", &["--force"])?,
        )?;
        let wrong_track = failure(&refused)?;
        ensure!(import.accounts()?.is_empty());
        ensure!(import.query("SHOW TABLES FROM acme_app_admin")?.is_empty());

        import.home = paths.home().to_owned();
        let run_files = sorted_entries(paths.run())?;
        let transcript = import.transcript(&Utf8Path::new(FIXTURES).join(dumps))?;
        let transcript =
            format!("# different server on the recorded port\n{wrong_track}\n{transcript}");
        ensure!(
            Database::open(&paths)?
                .managed_resource_track("mysql", track)?
                .env
                == login
        );
        // Every import kept its account's password in a file here.
        ensure!(sorted_entries(paths.run())? == run_files);
        Ok(transcript.replace(&format!("MySQL {track}"), "MySQL [track]"))
    })();
    let cleanup = async {
        let _lifecycle_lock = RuntimeLifecycleLock::acquire_exclusive(&paths)?;
        Ok(daemon::stop_recorded_runtimes(&paths).await?)
    }
    .await;
    let transcript = pv_fake::propagate_after_cleanup(transcript, cleanup)?;

    assert_snapshot!(transcript, @r"
    # different server on the recorded port
    error: MySQL import: the server on the assigned port does not match this MySQL track. Check `pv status` before retrying
    # named definers
    import-1 locked acme\_app\_admin acme\_app\_analytics acme\_app\_mixed USAGE
    acme_app_admin.user_total import-1
    acme_app_admin.users_after_insert import-1
    acme_app_admin.write_audit import-1
    acme_app_analytics.admin_names import-1
    acme_app_analytics.daily_audit import-1
    app: trigger procedure function 3 view 3 event
    # same databases, omitted definers
    import-1 locked acme\_app\_admin acme\_app\_analytics acme\_app\_mixed USAGE
    acme_app_admin.user_total import-1
    acme_app_admin.users_after_insert import-1
    acme_app_admin.write_audit import-1
    acme_app_analytics.admin_names import-1
    acme_app_analytics.daily_audit import-1
    app: trigger procedure function 3 view 3 event
    # fewer databases
    import-1 locked acme\_app\_admin acme\_app\_analytics acme\_app\_mixed USAGE
    import-2 locked acme\_app\_admin acme\_app\_analytics USAGE
    acme_app_admin.user_total import-2
    acme_app_admin.users_after_insert import-2
    acme_app_admin.write_audit import-2
    acme_app_analytics.admin_names import-1
    acme_app_analytics.daily_audit import-1
    app: trigger procedure function 3 view 3 event
    # system account conflicts
    error: MySQL import: line 3: cannot drop or replace objects owned by MySQL system accounts: VIEW acme_app_admin.summary, PROCEDURE acme_app_admin.Report, FUNCTION acme_app_admin.total, EVENT acme_app_admin.rollup, VIEW acme_app_admin.recent, VIEW acme_app_admin.details. Map to empty allocations or review these objects before retrying
    # populated target without --force
    error: MySQL import: existing targets contain objects; pass --force to continue
    # unsupported collation after an insert
    error: MySQL import: line 3: unsupported SQL: MySQL [track] does not provide collation utf8mb4_uca1400_ai_ci. Export with a compatible collation before importing
    # incompatible server quoting
    error: MySQL import: the MySQL track's sql_mode is incompatible with import. Check for ANSI_QUOTES or NO_BACKSLASH_ESCAPES before retrying
    # existing trigger changes a saved setting
    error: MySQL import: acme_app_admin (TRIGGER change_setting): a trigger or stored routine could change a session value used after a write. Export with explicit settings and transaction boundaries
    # existing trigger calls a procedure outside the import
    error: MySQL import: acme_app_admin (TRIGGER change_setting): cannot check the session effects of a routine outside the planned databases. Use a fresh allocation or export with explicit settings and transaction boundaries
    # existing view calls a function outside the import
    error: MySQL import: acme_app_admin (VIEW next_row): cannot check the session effects of a routine outside the planned databases. Use a fresh allocation or export with explicit settings and transaction boundaries
    # failed
    warning: Import may be partial in: acme_app_admin. Check these targets before retrying.
    error: MySQL import: mysql client exited with exit status: 1: ERROR 1062 (23000) at line 4 (duplicate key; check for existing rows or conflicting values)
    import-1 locked acme\_app\_admin acme\_app\_analytics acme\_app\_mixed USAGE
    import-2 locked acme\_app\_admin acme\_app\_analytics USAGE
    import-3 locked acme\_app\_admin USAGE
    # cancelled while import-3 replayed
    warning: Import may be partial in: acme_app_admin. Check these targets before retrying.
    error: MySQL import: stopped sending SQL. MySQL may still finish the current statement
    import-1 locked acme\_app\_admin acme\_app\_analytics acme\_app\_mixed USAGE
    import-2 locked acme\_app\_admin acme\_app\_analytics USAGE
    import-3 locked acme\_app\_admin USAGE
    app: trigger procedure function 3 view 3 event
    # retry while MySQL is finishing the cancelled import
    error: MySQL import: a previous MySQL import is still connected to a target database. Wait for it to finish and check the data before retrying
    # unexpected grant
    error: MySQL import: cannot prepare the MySQL import account: MySQL grants for import-3 do not match the planned databases
    ");
    Ok(())
}

/// A disposable PV home with the track's MySQL installed.
fn mysql_home(track: &str) -> Result<Option<(Utf8TempDir, PvPaths, Utf8PathBuf)>> {
    if let Some(home) = local_mysql_home(track)? {
        return Ok(Some(home));
    }
    let Some((tempdir, paths, commands)) = real_artifact_home()? else {
        return Ok(None);
    };
    let installed = commands.install(
        &ResourceAdapter::for_target("mysql", commands.target_platform)?,
        TrackSelector::parse(track)?,
        &UreqResourceHttpClient::new(),
    )?;
    let artifact = installed.current_artifact_path().to_owned();
    Ok(Some((tempdir, paths, artifact)))
}

fn sorted_entries(directory: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    let mut entries = state::fs::read_dir_paths(directory)?;
    entries.sort();
    Ok(entries)
}

struct Import {
    client: Utf8PathBuf,
    home: Utf8PathBuf,
    dump: Utf8PathBuf,
    project: Utf8PathBuf,
    /// The login PV gives the Project's app.
    app_options: Utf8PathBuf,
    /// Accounts imports created, as `user@host`, in the order they appeared.
    accounts: Vec<String>,
}

impl Import {
    fn transcript(&mut self, dumps: &Utf8Path) -> Result<String> {
        let named = state::fs::read_to_string(&dumps.join("databases.sql"))?;
        let omitted = named.replace(" DEFINER=`root`@`localhost`", "");
        ensure!(named != omitted && !omitted.contains("DEFINER="));
        let narrower = state::fs::read_to_string(&dumps.join("plain.sql"))?;
        let mixed = "Mixed-Name=mixed";
        let force = &["--force"];

        let mut transcript = Vec::new();
        for (step, dump, options) in [
            ("named definers", &named, &["--map", mixed][..]),
            (
                "same databases, omitted definers",
                &omitted,
                &["--map", mixed, "--force"],
            ),
            ("fewer databases", &narrower, force),
        ] {
            let output = finish_link(self.start(dump, options)?)?;
            ensure!(output.code == Some(0), "{step}: {output:?}");
            transcript.extend([
                format!("# {step}"),
                self.accounts()?,
                self.stored_objects()?,
                self.use_stored_objects()?,
            ]);
        }

        // Re-import over objects the app created using PV's system login.
        // The initial INSERT must not reach MySQL if a later DROP would fail.
        self.query(
            "USE acme_app_admin; CREATE TABLE marker (id INT); \
             CREATE VIEW summary AS SELECT 1 AS n; CREATE PROCEDURE report() SELECT 1; \
             CREATE VIEW recent AS SELECT 1 AS n; CREATE VIEW details AS SELECT 1 AS n; \
             CREATE FUNCTION total() RETURNS INT DETERMINISTIC RETURN 1; \
             CREATE EVENT rollup ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1",
        )?;
        let insert = "USE admin;\nINSERT INTO marker VALUES (1);\n";
        let conflicts = format!(
            "{insert}DROP VIEW IF EXISTS summary;\nDROP PROCEDURE admin.Report;\n\
             DROP FUNCTION total;\nDROP EVENT rollup;\nDROP VIEW IF EXISTS summary;\n\
             CREATE OR REPLACE VIEW recent AS SELECT 2 AS n;\n\
             CREATE OR REPLACE VIEW admin.details AS SELECT DATABASE() AS n;\n"
        );
        let refused = finish_link(self.start(&conflicts, force)?)?;
        transcript.extend(["# system account conflicts".to_owned(), failure(&refused)?]);
        let refused = finish_link(self.start(insert, &[])?)?;
        transcript.extend([
            "# populated target without --force".to_owned(),
            failure(&refused)?,
        ]);
        let alter = format!(
            "{insert}ALTER TABLE marker ADD COLUMN title TEXT COLLATE utf8mb4_uca1400_ai_ci;"
        );
        let refused = finish_link(self.start(&alter, force)?)?;
        transcript.extend([
            "# unsupported collation after an insert".to_owned(),
            failure(&refused)?,
        ]);
        // The same row literal would store a backslash and an n instead of a newline.
        self.query("SET GLOBAL sql_mode='NO_BACKSLASH_ESCAPES'")?;
        let escaped =
            r"USE admin; CREATE TABLE notes (note TEXT); INSERT INTO notes VALUES ('a\nb');";
        let refused = finish_link(self.start(escaped, force)?)?;
        transcript.extend([
            "# incompatible server quoting".to_owned(),
            failure(&refused)?,
        ]);
        ensure!(self.query("SELECT @@GLOBAL.sql_mode")? == "NO_BACKSLASH_ESCAPES");
        self.query("SET GLOBAL sql_mode=DEFAULT")?;
        ensure!(
            self.query("SHOW TABLES FROM acme_app_admin LIKE 'notes'")?
                .is_empty()
        );

        // The catalog lists utf8mb3_unicode_ci under its new name. The
        // insert following COMMIT must persist even with nonstandard defaults.
        self.query("SET GLOBAL autocommit=0, GLOBAL completion_type=1")?;
        let accepted = format!(
            "SET collation_connection=utf8_unicode_ci;\nSTART TRANSACTION; COMMIT;\n{insert}"
        );
        let output = finish_link(self.start(&accepted, force)?)?;
        ensure!(output.code == Some(0), "{output:?}");
        ensure!(self.query("SELECT @@GLOBAL.autocommit, @@GLOBAL.completion_type")? == "0\tCHAIN");
        self.query("SET GLOBAL autocommit=1, GLOBAL completion_type=0")?;
        ensure!(self.query("SELECT COUNT(*) FROM acme_app_admin.marker")? == "1");

        // Even on InnoDB, mysqldump's key change commits the preceding row.
        let keys = "USE admin; START TRANSACTION; INSERT INTO marker VALUES (2);\n\
                    /*!40000 ALTER TABLE `admin`.`marker` ENABLE KEYS */; ROLLBACK;\n";
        let output = finish_link(self.start(keys, force)?)?;
        ensure!(output.code == Some(0), "{output:?}");
        ensure!(self.query("SELECT id FROM acme_app_admin.marker WHERE id=2")? == "2");

        // The trigger changes the replay connection. Without the preflight
        // check the client exits successfully and MySQL rolls back row two.
        self.query(
            "USE acme_app_admin; CREATE TABLE restored (id INT) ENGINE=InnoDB; \
             CREATE TRIGGER change_setting BEFORE INSERT ON restored FOR EACH ROW SET @old_auto=0",
        )?;
        let restore = "USE admin; SET @old_auto=1; INSERT INTO restored VALUES (1); \
                       SET autocommit=@old_auto; INSERT INTO restored VALUES (2);";
        let refused = finish_link(self.start(restore, force)?)?;
        transcript.extend([
            "# existing trigger changes a saved setting".to_owned(),
            failure(&refused)?,
        ]);
        ensure!(self.query("SELECT COUNT(*) FROM acme_app_admin.restored")? == "0");

        // An existing definer can call a routine the import account cannot.
        self.query(
            "USE acme_app_admin; DROP TRIGGER change_setting; \
             CREATE PROCEDURE acme_app_analytics.reset_auto() SET @old_auto=0; \
             CREATE TRIGGER change_setting BEFORE INSERT ON restored FOR EACH ROW \
             CALL `acme_app_analytics`.`reset_auto`",
        )?;
        let refused = finish_link(self.start(restore, force)?)?;
        transcript.extend([
            "# existing trigger calls a procedure outside the import".to_owned(),
            failure(&refused)?,
        ]);
        self.query(
            "USE acme_app_admin; DROP TRIGGER change_setting; \
             CREATE FUNCTION acme_app_analytics.next_id() RETURNS INT DETERMINISTIC \
             RETURN 1 + (@old_auto:=0); \
             CREATE VIEW next_row AS SELECT acme_app_analytics.next_id() AS id",
        )?;
        let from_view = restore.replace("VALUES (1)", "SELECT id FROM next_row");
        let refused = finish_link(self.start(&from_view, force)?)?;
        transcript.extend([
            "# existing view calls a function outside the import".to_owned(),
            failure(&refused)?,
        ]);
        ensure!(self.query("SELECT COUNT(*) FROM acme_app_admin.restored")? == "0");

        // A local SELECT INTO does not change the import's saved setting.
        self.query(
            "USE acme_app_admin; DROP VIEW next_row; \
             CREATE TABLE acme_app_analytics.audit_copy (id INT);\n\
             DELIMITER $$\n\
             CREATE TRIGGER copy_to_audit AFTER INSERT ON restored FOR EACH ROW \
             BEGIN \
               DECLARE copied_id INT; SELECT NEW.id INTO copied_id; \
               INSERT INTO acme_app_analytics.audit_copy (id) VALUES (copied_id); \
             END$$\n\
             DELIMITER ;",
        )?;
        let output = finish_link(self.start(restore, force)?)?;
        ensure!(output.code == Some(0), "{output:?}");
        ensure!(self.query("SELECT id FROM acme_app_admin.restored ORDER BY id")? == "1\n2");
        ensure!(self.query("SELECT id FROM acme_app_analytics.audit_copy ORDER BY id")? == "1\n2");

        let duplicate = "INSERT INTO half VALUES (1);\n";
        let failed = finish_link(self.start(
            &format!("USE admin;\nCREATE TABLE half (id INT PRIMARY KEY);\n{duplicate}{duplicate}"),
            force,
        )?)?;
        transcript.extend(["# failed".to_owned(), failure(&failed)?, self.accounts()?]);

        let mut running = self.start("USE admin;\nUPDATE half SET id = SLEEP(300);\n", force)?;
        let running_session = self.wait_for(
            "SELECT CONCAT(user, '@', account.host), id \
             FROM performance_schema.processlist JOIN mysql.user account USING (user) \
             WHERE state = 'User sleep'",
        )?;
        let (session, connection) = running_session
            .split_once('\t')
            .context("expected connection id")?;
        let connection = connection.parse::<u64>()?;
        running.signal(Signal::INT)?;
        let cancelled = finish_link(running)?;
        let label = self.label(session.to_owned());
        let locked = self.accounts()?;
        transcript.extend([
            format!("# cancelled while {label} replayed"),
            failure(&cancelled)?,
            locked.clone(),
            self.use_stored_objects()?,
        ]);
        let refused = finish_link(self.start(insert, force)?)?;
        transcript.extend([
            "# retry while MySQL is finishing the cancelled import".to_owned(),
            failure(&refused)?,
        ]);
        // End the test's SLEEP without waiting for its five-minute deadline.
        self.query(&format!("KILL QUERY {connection}"))?;
        self.wait_for(&format!(
            "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM performance_schema.processlist WHERE id={connection})"
        ))?;
        // Even a redundant table grant means the owner's permissions no
        // longer match the plan. Leave it locked and do not replay as root.
        let (user, host) = session.split_once('@').context("expected user@host")?;
        self.query(&format!(
            "GRANT SELECT ON acme_app_admin.marker TO `{user}`@`{host}`"
        ))?;
        let refused = finish_link(self.start(insert, force)?)?;
        transcript.extend([
            "# unexpected grant".to_owned(),
            failure(&refused)?.replace(user, &label),
        ]);
        ensure!(self.accounts()? == locked);
        ensure!(self.query("SELECT COUNT(*) FROM acme_app_admin.marker")? == "2");
        Ok(transcript.join("\n"))
    }

    fn start(&self, dump: &str, options: &[&str]) -> Result<ChildGuard> {
        write_fixture(&self.dump, dump)?;
        Ok(ChildGuard::spawn(
            Command::new(env!("CARGO_BIN_EXE_pv"))
                .args(["mysql:import", self.dump.as_str(), "--yes"])
                .args(options)
                .current_dir(&self.project)
                .env("HOME", &self.home)
                .env_remove("NO_COLOR")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?)
    }

    /// Runs SQL as the Project's app would, with the login PV gives it.
    fn query(&self, sql: &str) -> Result<String> {
        let mut client = Command::new(&self.client);
        client
            .arg(format!("--defaults-file={}", self.app_options))
            .args(["--batch", "--raw", "--skip-column-names"]);
        client.args(["--execute", sql]).env("HOME", &self.home);
        let output = command_output(client.output()?)?;
        ensure!(output.code == Some(0), "{sql}: {}", output.stderr);
        Ok(output.stdout.trim_end().to_owned())
    }

    fn wait_for(&self, sql: &str) -> Result<String> {
        let deadline = real::now() + Duration::from_secs(30);
        loop {
            let rows = self.query(sql)?;
            if !rows.is_empty() {
                return Ok(rows);
            }
            ensure!(real::now() < deadline, "no rows from {sql}");
            clock::poll_blocking(Duration::from_millis(100));
        }
    }

    fn label(&self, mut text: String) -> String {
        for (index, account) in self.accounts.iter().enumerate() {
            text = text.replace(account, &format!("import-{}", index + 1));
        }
        text
    }

    /// Each import account's lock, database grants as MySQL stores them, and global privileges.
    fn accounts(&mut self) -> Result<String> {
        let rows = self.query(
            "SELECT CONCAT_WS(' ', CONCAT(user, '@', host), \
                 IF(account_locked = 'Y', 'locked', 'UNLOCKED'), \
                 (SELECT GROUP_CONCAT(db ORDER BY db SEPARATOR ' ') FROM mysql.db \
                  WHERE db.user = account.user AND db.host = account.host), \
                 (SELECT GROUP_CONCAT(privilege_type) FROM information_schema.user_privileges \
                  WHERE grantee = CONCAT('''', user, '''@''', host, ''''))) \
             FROM mysql.user account WHERE user <> 'root' AND user NOT LIKE 'mysql.%'",
        )?;
        for row in rows.lines() {
            let account = row.split(' ').next().unwrap_or_default();
            if !self.accounts.iter().any(|known| known == account) {
                self.accounts.push(account.to_owned());
            }
        }
        let rows = self.label(rows);
        let mut rows = rows.lines().collect::<Vec<_>>();
        rows.sort_unstable();
        Ok(rows.join("\n"))
    }

    /// Each imported view, trigger, routine and event with its definer.
    fn stored_objects(&self) -> Result<String> {
        Ok(self.label(self.query(
            "SELECT CONCAT_WS(' ', name, definer) FROM ( \
                 SELECT CONCAT(table_schema, '.', table_name) name, definer \
                 FROM information_schema.views \
                 UNION ALL SELECT CONCAT(trigger_schema, '.', trigger_name), definer \
                 FROM information_schema.triggers \
                 UNION ALL SELECT CONCAT(routine_schema, '.', routine_name), definer \
                 FROM information_schema.routines \
                 UNION ALL SELECT CONCAT(event_schema, '.', event_name), definer \
                 FROM information_schema.events \
             ) objects WHERE name LIKE 'acme%' ORDER BY name",
        )?))
    }

    /// Uses every imported object with the app's login. Each runs with its definer's privileges.
    fn use_stored_objects(&self) -> Result<String> {
        let used = self.query(
            "DELETE FROM acme_app_admin.users WHERE id = 3; \
             DELETE FROM acme_app_analytics.audit; \
             INSERT INTO acme_app_admin.users VALUES (3, 'trigger', NULL); \
             CALL acme_app_admin.write_audit('procedure'); \
             SELECT CONCAT_WS(' ', 'app:', \
                 (SELECT GROUP_CONCAT(message ORDER BY id SEPARATOR ' ') \
                  FROM acme_app_analytics.audit), \
                 'function', acme_app_admin.user_total(), \
                 'view', (SELECT COUNT(*) FROM acme_app_analytics.admin_names))",
        )?;
        let definer = self.query(
            "SELECT definer FROM information_schema.events WHERE event_name = 'daily_audit'",
        )?;
        // Without DEFINER, ALTER EVENT would hand the event to the app's login.
        let alter = format!(
            "ALTER DEFINER = '{}' EVENT acme_app_analytics.daily_audit",
            definer.replace('@', "'@'")
        );
        self.query(&format!("{alter} ON SCHEDULE EVERY 1 SECOND ENABLE"))?;
        let event = self.wait_for(
            "SELECT message FROM acme_app_analytics.audit WHERE message = 'event' LIMIT 1",
        )?;
        self.query(&format!("{alter} DISABLE"))?;
        Ok(format!("{used} {event}"))
    }
}

fn failure(output: &CommandOutput) -> Result<String> {
    ensure!(output.code == Some(1), "{output:?}");
    Ok(output.stderr.trim_end().to_owned())
}
