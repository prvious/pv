use crate::support::tempdir_settings;
use std::process::ExitCode;
use std::time::Duration;

use crate::support::resource_cli::release_path;
use anyhow::Context;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use protocol::{DaemonCommand, DaemonEvent, DaemonRequest, DaemonResponse, write_line};
use resources::testing::FixtureArtifact;
use state::Database;
use support::resource_cli::{
    ResourceCliSpec, ScriptedClient, TestEnvironment, managed_resource_records,
    prepare_existing_release, pv_paths, resource_manifest, resource_record_snapshots,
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
};
const DEFAULT_TRACK: &str = "16";
const NEW_VERSION: &str = "16.4-pv1";

fn prepare_postgres(home: &Utf8Path, artifact: &FixtureArtifact) -> anyhow::Result<()> {
    prepare_existing_release(home, DEFAULT_TRACK, artifact)?;
    let release = release_path(home, DEFAULT_TRACK, artifact);
    for (path, contents) in POSTGRES_SUPPORT_FILES {
        pv_fake::write_fixture(&release.join(path), contents)?;
    }
    Ok(())
}

#[test]
fn pg_alias_install_records_canonical_postgres_resource() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifact = RESOURCE.artifact(NEW_VERSION);
    prepare_postgres(&home, &artifact)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&artifact],
            RESOURCE,
        )),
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
    fs_err::create_dir_all(&current_dir)?;
    let first = RESOURCE.artifact(NEW_VERSION);
    let second = RESOURCE.artifact("16.5-pv1");
    prepare_postgres(&home, &first)?;
    let install_environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(DEFAULT_TRACK, &[&first], RESOURCE)),
    );
    let result = run_pv(&["postgres:install", DEFAULT_TRACK], &install_environment)?;
    assert_eq!(result.exit_code, ExitCode::SUCCESS, "{result:?}");
    let config = resources::postgres_user_config(&paths, DEFAULT_TRACK);
    assert!(state::fs::path_is_file(&config)?);
    let settings = "max_locks_per_transaction = 8192\n";
    state::fs::write_sensitive_file(&config, settings)?;

    prepare_postgres(&home, &second)?;
    let update_environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&resource_manifest(
            DEFAULT_TRACK,
            &[&second],
            RESOURCE,
        )),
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
async fn resource_restart_commands_stream_daemon_results() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let paths = pv_paths(&home);
    state::fs::ensure_layout(&paths)?;
    let listener = UnixListener::bind(paths.daemon_socket())?;
    let _clock = platform::clock::install_fake_for_test();

    for (command, resource, track, failure, snapshot) in [
        (
            "postgres:restart",
            "postgres",
            "18",
            false,
            "postgres_restart_succeeded",
        ),
        (
            "pg:restart",
            "postgres",
            "18",
            true,
            "postgres_restart_failed",
        ),
        (
            "mysql:restart",
            "mysql",
            "8.4",
            false,
            "mysql_restart_succeeded",
        ),
        (
            "redis:restart",
            "redis",
            "8.8",
            false,
            "redis_restart_succeeded",
        ),
        (
            "mailpit:restart",
            "mailpit",
            "1",
            false,
            "mailpit_restart_succeeded",
        ),
        ("mail:restart", "mailpit", "1", true, "mail_restart_refused"),
        (
            "rustfs:restart",
            "rustfs",
            "1",
            false,
            "rustfs_restart_succeeded",
        ),
        ("s3:restart", "rustfs", "1", true, "s3_restart_refused"),
        ("php:restart", "php", "8.4", false, "php_restart_succeeded"),
        ("php:restart", "php", "8.3", true, "php_restart_refused"),
    ] {
        let home = home.clone();
        let output = tokio::task::spawn_blocking(move || {
            let environment = TestEnvironment::new(&home, &home, ScriptedClient::default());
            run_pv(&[command, track], &environment)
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
        assert_eq!(kind, "restart");
        assert_eq!(scope, format!("resource:{resource}:{track}"));

        if failure && resource != "postgres" {
            let message = if resource == "php" {
                format!("no running PHP workers for track {track}")
            } else {
                format!("Managed Resource `{resource}` track `{track}` is not running")
            };
            write_line(&mut transport, &DaemonResponse::error(message)).await?;
            let output = output.await??;
            assert_ne!(output.exit_code, ExitCode::SUCCESS);
            assert_debug_snapshot!(snapshot, output);
            continue;
        }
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
        if resource == "postgres" {
            write_line(
                &mut transport,
                &DaemonEvent::Log {
                    job_id,
                    message: "Checking PostgreSQL configuration",
                },
            )
            .await?;
        }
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
            let (messages, summary) = match resource {
                "php" => (
                    vec![
                        format!(
                            "warning: Requests to Projects on PHP track {track} may receive a 502 Bad Gateway while their workers restart."
                        ),
                        format!("Restarting PHP worker {track} and waiting for readiness"),
                    ],
                    format!("Restarted PHP workers for track {track}"),
                ),
                _ => {
                    let mut messages = vec![format!(
                        "warning: Restarting {resource} track {track} will disconnect every Project and worktree using this track."
                    )];
                    if resource != "postgres" {
                        messages.extend([
                            format!("Stopping {resource} track {track}"),
                            format!("Starting {resource} track {track} and waiting for readiness"),
                        ]);
                    }
                    (messages, format!("Restarted {resource} track {track}"))
                }
            };
            for message in messages {
                write_line(
                    &mut transport,
                    &DaemonEvent::Log {
                        job_id,
                        message: &message,
                    },
                )
                .await?;
            }
            write_line(
                &mut transport,
                &DaemonEvent::JobCompleted {
                    job_id,
                    summary: &summary,
                },
            )
            .await?;
        }
        let output = output.await??;
        assert_eq!(output.exit_code == ExitCode::SUCCESS, !failure);
        assert_debug_snapshot!(snapshot, output);
    }
    Ok(())
}

fn assert_resource_snapshot(
    name: &'static str,
    tempdir: &Utf8Path,
    snapshot: &impl std::fmt::Debug,
) {
    tempdir_settings(tempdir).bind(|| assert_debug_snapshot!(name, snapshot));
}
