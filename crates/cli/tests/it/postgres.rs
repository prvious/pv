use std::iter;
use std::process::ExitCode;

use crate::support::resource_cli::{
    ResourceCliSpec, ScriptedClient, outside_project, prepare_existing_release, release_path,
    resource_manifest, resource_records,
};
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use protocol::{DaemonCommand, DaemonEvent, DaemonResponse};
use resources::{TargetPlatform, testing::postgres_support_files};
use state::testing::test_home;
use state::{Database, PvPaths};

use crate::support::daemon_fixture::scripted;
use crate::support::{TestEnvironment, run_pv, tempdir_settings};

const RESOURCE: ResourceCliSpec = ResourceCliSpec {
    resource_name: "postgres",
    executable_path: "bin/postgres",
};
const DEFAULT_TRACK: &str = "16";
const NEW_VERSION: &str = "16.4-pv1";

fn prepare_postgres(
    home: &Utf8Path,
    current_dir: &Utf8Path,
    version: &str,
) -> anyhow::Result<TestEnvironment> {
    let artifact = RESOURCE.artifact(version);
    prepare_existing_release(home, DEFAULT_TRACK, &artifact)?;
    let release = release_path(home, DEFAULT_TRACK, &artifact);
    for file in iter::once("bin/initdb").chain(postgres_support_files(TargetPlatform::DarwinArm64))
    {
        pv_fake::write_fixture(&release.join(file), "postgres support file")?;
    }
    let manifest = resource_manifest(DEFAULT_TRACK, &[&artifact], RESOURCE);
    Ok(TestEnvironment::for_resources(
        home,
        current_dir,
        ScriptedClient::default().with_text(&manifest),
    ))
}

#[test]
fn pg_alias_install_records_canonical_postgres_resource() -> anyhow::Result<()> {
    let (tempdir, home, current_dir) = outside_project()?;
    let environment = prepare_postgres(&home, &current_dir, NEW_VERSION)?;
    let output = run_pv(&["pg:install", DEFAULT_TRACK], &environment)?;
    let database = Database::open(&PvPaths::for_home(&home))?;
    let records = resource_records(&database, tempdir.path())?;

    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!((output, records),);

    Ok(())
}

#[test]
fn postgres_update_preserves_user_config_seeded_by_install() -> anyhow::Result<()> {
    let (_tempdir, home, current_dir) = outside_project()?;
    let paths = PvPaths::for_home(&home);
    let install_environment = prepare_postgres(&home, &current_dir, NEW_VERSION)?;
    let result = run_pv(&["postgres:install", DEFAULT_TRACK], &install_environment)?;
    assert_eq!(result.exit_code, ExitCode::SUCCESS, "{result:?}");
    let config = resources::postgres_user_config(&paths, DEFAULT_TRACK);
    assert!(state::fs::path_is_file(&config)?);
    let settings = "max_locks_per_transaction = 8192\n";
    state::fs::write_sensitive_file(&config, settings)?;

    let update_environment = prepare_postgres(&home, &current_dir, "16.5-pv1")?;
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

#[test]
fn resource_restart_commands_stream_daemon_results() -> anyhow::Result<()> {
    let (_tempdir, paths) = test_home()?;
    state::fs::ensure_layout(&paths)?;
    let environment = TestEnvironment::offline(paths.home(), paths.home());
    let _clock = platform::clock::install_fake_for_test();

    for (alias, resource, track, outcome) in [
        ("postgres", "postgres", "18", "succeeded"),
        ("pg", "postgres", "18", "failed"),
        ("mysql", "mysql", "8.4", "succeeded"),
        ("redis", "redis", "8.8", "succeeded"),
        ("mailpit", "mailpit", "1", "succeeded"),
        ("mail", "mailpit", "1", "refused"),
        ("rustfs", "rustfs", "1", "succeeded"),
        ("s3", "rustfs", "1", "refused"),
        ("php", "php", "8.4", "succeeded"),
        ("php", "php", "8.3", "refused"),
    ] {
        let scope = format!("resource:{resource}:{track}");
        let response = restart_response(resource, track, &scope, outcome)?;
        let command = DaemonCommand::RunJob {
            kind: "restart".to_owned(),
            scope,
        };
        let output = scripted::run(
            &paths,
            &environment,
            &[&format!("{alias}:restart"), track],
            [(command, response)],
        )?;
        assert_debug_snapshot!(format!("{alias}_restart_{outcome}"), output);
    }
    Ok(())
}

fn restart_response(
    resource: &str,
    track: &str,
    scope: &str,
    outcome: &str,
) -> anyhow::Result<String> {
    if outcome == "refused" {
        let message = if resource == "php" {
            format!("no running PHP workers for track {track}")
        } else {
            format!("Managed Resource `{resource}` track `{track}` is not running")
        };
        return Ok(serde_json::to_string(&DaemonResponse::error(message))?);
    }
    let job_id = "postgres-restart";
    let mut lines = vec![
        serde_json::to_string(&DaemonResponse::accepted("job accepted", job_id))?,
        serde_json::to_string(&DaemonEvent::JobStarted {
            job_id,
            kind: "restart",
            scope,
        })?,
    ];
    let mut log = |message: &str| -> serde_json::Result<()> {
        lines.push(serde_json::to_string(&DaemonEvent::Log {
            job_id,
            message,
        })?);
        Ok(())
    };
    if resource == "postgres" {
        log("Checking PostgreSQL configuration")?;
    }
    if outcome == "failed" {
        lines.push(serde_json::to_string(&DaemonEvent::JobFailed {
            job_id,
            error: "PostgreSQL configuration check failed",
        })?);
    } else {
        let summary = if resource == "php" {
            log(&format!(
                "warning: Requests to Projects on PHP track {track} may receive a 502 Bad Gateway while their workers restart."
            ))?;
            log(&format!(
                "Restarting PHP worker {track} and waiting for readiness"
            ))?;
            format!("Restarted PHP workers for track {track}")
        } else {
            log(&format!(
                "warning: Restarting {resource} track {track} will disconnect every Project and worktree using this track."
            ))?;
            if resource != "postgres" {
                log(&format!("Stopping {resource} track {track}"))?;
                log(&format!(
                    "Starting {resource} track {track} and waiting for readiness"
                ))?;
            }
            format!("Restarted {resource} track {track}")
        };
        lines.push(serde_json::to_string(&DaemonEvent::JobCompleted {
            job_id,
            summary: &summary,
        })?);
    }
    Ok(lines.join("\n"))
}
