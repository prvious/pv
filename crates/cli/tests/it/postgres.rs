use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{Settings, assert_debug_snapshot};
use protocol::{DaemonCommand, DaemonEvent, DaemonRequest, DaemonResponse, write_line};
use state::Database;
use support::resource_cli::{
    ResourceCliSpec, ScriptedClient, TestEnvironment, create_dir, fixture_artifact,
    managed_resource_records, prepare_existing_release, pv_paths, resource_manifest,
    resource_record_snapshots,
};

use crate::support;
use crate::support::run_pv;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;

const POSTGRES_SUPPORT_FILES: &[(&str, &str)] = &[
    ("bin/initdb", "fixture initdb\n"),
    ("share/postgres.bki", "fixture bki\n"),
    ("lib/libcrypto.3.dylib", "fixture libcrypto\n"),
    ("lib/libssl.3.dylib", "fixture libssl\n"),
    ("lib/postgresql/pg_trgm.dylib", "fixture pg_trgm\n"),
    ("lib/postgresql/pgcrypto.dylib", "fixture pgcrypto\n"),
    ("lib/postgresql/sslinfo.dylib", "fixture sslinfo\n"),
    (
        "share/extension/pg_trgm.control",
        "fixture pg_trgm control\n",
    ),
    (
        "share/extension/pgcrypto.control",
        "fixture pgcrypto control\n",
    ),
    (
        "share/extension/sslinfo.control",
        "fixture sslinfo control\n",
    ),
];
const RESOURCE: ResourceCliSpec = ResourceCliSpec {
    resource_name: "postgres",
    executable_path: "bin/postgres",
    support_files: POSTGRES_SUPPORT_FILES,
};
const DEFAULT_TRACK: &str = "16";
const NEW_VERSION: &str = "16.4-pv1";

#[test]
fn pg_alias_install_records_canonical_postgres_resource() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    create_dir(&current_dir)?;
    let artifact = fixture_artifact(NEW_VERSION);
    prepare_existing_release(&home, DEFAULT_TRACK, &artifact, RESOURCE)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::new().with_text(&resource_manifest(DEFAULT_TRACK, &[&artifact], RESOURCE)),
    );

    let output = run_pv(&["pg:install", DEFAULT_TRACK], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database, RESOURCE)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_resource_snapshot(
        "pg_alias_install_records_canonical_postgres_resource",
        tempdir.path(),
        &(output, resource_record_snapshots(&records, tempdir.path())?),
    );

    Ok(())
}

#[test]
fn postgres_update_preserves_user_config_seeded_by_install() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    let current_dir = tempdir.path().join("outside");
    create_dir(&current_dir)?;
    let first = fixture_artifact(NEW_VERSION);
    let second = fixture_artifact("16.5-pv1");
    prepare_existing_release(&home, DEFAULT_TRACK, &first, RESOURCE)?;
    let install_environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::new().with_text(&resource_manifest(DEFAULT_TRACK, &[&first], RESOURCE)),
    );
    let result = run_pv(&["postgres:install", DEFAULT_TRACK], &install_environment)?;
    assert_eq!(result.exit_code, ExitCode::SUCCESS, "{result:?}");
    let config = resources::postgres_user_config(&paths, DEFAULT_TRACK);
    assert!(state::fs::path_is_file(&config)?);
    let settings = "max_locks_per_transaction = 8192\n";
    state::fs::write_sensitive_file(&config, settings)?;

    prepare_existing_release(&home, DEFAULT_TRACK, &second, RESOURCE)?;
    let update_environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::new().with_text(&resource_manifest(DEFAULT_TRACK, &[&second], RESOURCE)),
    );
    let result = run_pv(&["postgres:update"], &update_environment)?;
    assert_eq!(result.exit_code, ExitCode::SUCCESS, "{result:?}");
    assert_eq!(
        Database::open(&paths)?
            .managed_resource_track("postgres", DEFAULT_TRACK)?
            .installed_version
            .as_deref(),
        Some("16.5-pv1")
    );
    assert_eq!(state::fs::read_to_string(&config)?, settings);
    Ok(())
}

#[tokio::test]
async fn postgres_restart_streams_progress_and_reports_success_or_failure() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let _clock = platform::clock::install_fake_for_test();

    for (command, failure) in [("postgres:restart", false), ("pg:restart", true)] {
        let home = home.clone();
        let output = tokio::task::spawn_blocking(move || {
            let environment = TestEnvironment::new(&home, &home, ScriptedClient::new());
            run_pv(&[command, "18"], &environment)
        });
        let (mut stream, _) =
            platform::clock::real::timeout(Duration::from_secs(5), listener.accept()).await??;
        let mut request = String::new();
        BufReader::new(&mut stream).read_line(&mut request).await?;
        let request: DaemonRequest =
            serde_json::from_str(&request).context("missing restart request")?;
        let mut transport = protocol::transport(stream);
        let DaemonCommand::RunJob { kind, scope } = request.command else {
            anyhow::bail!("expected a daemon job request");
        };
        assert_eq!((&*kind, &*scope), ("restart", "resource:postgres:18"));
        let job_id = "postgres-restart";
        write_line(
            &mut transport,
            &DaemonResponse::accepted("job accepted", job_id),
        )
        .await?;
        write_line(
            &mut transport,
            &DaemonEvent::JobStarted {
                job_id,
                kind: &kind,
                scope: &scope,
            },
        )
        .await?;
        write_line(
            &mut transport,
            &DaemonEvent::Log {
                job_id,
                message: "Checking PostgreSQL configuration",
            },
        )
        .await?;
        if failure {
            write_line(
                &mut transport,
                &DaemonEvent::JobFailed {
                    job_id,
                    error: "PostgreSQL configuration check failed",
                },
            )
            .await?;
        } else {
            write_line(&mut transport, &DaemonEvent::Log {
                job_id,
                    message: "warning: Restarting postgres track 18 will disconnect every Project and worktree using this track.",
            }).await?;
            write_line(
                &mut transport,
                &DaemonEvent::JobCompleted {
                    job_id,
                    summary: "Restarted postgres track 18",
                },
            )
            .await?;
        }
        let output = output.await??;
        if failure {
            assert_ne!(output.exit_code, ExitCode::SUCCESS);
            assert_debug_snapshot!("postgres_restart_failed", output);
        } else {
            assert_eq!(output.exit_code, ExitCode::SUCCESS);
            assert_debug_snapshot!("postgres_restart_succeeded", output);
        }
    }
    Ok(())
}

fn assert_resource_snapshot(
    name: &'static str,
    tempdir: &Utf8Path,
    snapshot: &impl std::fmt::Debug,
) {
    let mut settings = Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.bind(|| {
        assert_debug_snapshot!(name, snapshot);
    });
}
