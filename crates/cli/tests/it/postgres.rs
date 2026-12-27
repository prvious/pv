use std::iter;
use std::process::ExitCode;

use crate::support::resource_cli::{
    cli_artifact, prepare_existing_release, release_path, resource_environment,
};
use camino::Utf8Path;
use insta::assert_debug_snapshot;
use protocol::{DaemonCommand, DaemonEvent, DaemonResponse};
use resources::{TargetPlatform, testing::postgres_support_files};
use state::Database;
use state::testing::{initialized_home, test_home};

use crate::support::daemon_fixture;
use crate::support::{TestEnvironment, run_pv};

const DEFAULT_TRACK: &str = "16";
const NEW_VERSION: &str = "16.4-pv1";

fn prepare_postgres(
    home: &Utf8Path,
    current_dir: &Utf8Path,
    version: &str,
) -> anyhow::Result<TestEnvironment> {
    let artifact = cli_artifact("postgres", version);
    prepare_existing_release(home, DEFAULT_TRACK, &artifact)?;
    let release = release_path(home, DEFAULT_TRACK, &artifact);
    for file in iter::once("bin/initdb").chain(postgres_support_files(TargetPlatform::DarwinArm64))
    {
        pv_fake::write_fixture(&release.join(file), "postgres support file")?;
    }
    Ok(resource_environment(
        home,
        current_dir,
        DEFAULT_TRACK,
        &[&artifact],
    ))
}

#[test]
fn postgres_update_preserves_user_config_seeded_by_install() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let install_environment = prepare_postgres(paths.home(), tempdir.path(), NEW_VERSION)?;
    let result = run_pv(&["postgres:install", DEFAULT_TRACK], &install_environment)?;
    assert_eq!(result.exit_code, ExitCode::SUCCESS, "{result:?}");
    let config = resources::postgres_user_config(&paths, DEFAULT_TRACK);
    assert!(state::fs::path_is_file(&config)?);
    let settings = "max_locks_per_transaction = 8192\n";
    state::fs::write_sensitive_file(&config, settings)?;

    let update_environment = prepare_postgres(paths.home(), tempdir.path(), "16.5-pv1")?;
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
    let (_tempdir, paths) = initialized_home()?;
    let environment = TestEnvironment::offline(paths.home(), paths.home());
    let _clock = platform::clock::install_fake_for_test();

    for (alias, resource, track, outcome) in [
        ("postgres", "postgres", "18", "succeeded"),
        ("pg", "postgres", "18", "failed"),
        ("php", "php", "8.3", "refused"),
    ] {
        let scope = format!("resource:{resource}:{track}");
        let response = restart_response(&scope, outcome)?;
        let command = DaemonCommand::RunJob {
            kind: "restart".to_owned(),
            scope,
        };
        let output = daemon_fixture::run(
            &paths,
            &environment,
            &[&format!("{alias}:restart"), track],
            [(command, response)],
        )?;
        assert_debug_snapshot!(format!("{alias}_restart_{outcome}"), output);
    }
    Ok(())
}

fn restart_response(scope: &str, outcome: &str) -> serde_json::Result<String> {
    if outcome == "refused" {
        return serde_json::to_string(&DaemonResponse::error(
            "no running PHP workers for track 8.3",
        ));
    }
    let job_id = "postgres-restart";
    let log = |message| DaemonEvent::Log { job_id, message };
    let mut events = vec![
        DaemonEvent::JobStarted {
            job_id,
            kind: "restart",
            scope,
        },
        log("Checking PostgreSQL configuration"),
    ];
    if outcome == "failed" {
        events.push(DaemonEvent::JobFailed {
            job_id,
            error: "PostgreSQL configuration check failed",
        });
    } else {
        events.push(log(
            "warning: Restarting postgres track 18 will disconnect every Project and worktree using this track.",
        ));
        events.push(DaemonEvent::JobCompleted {
            job_id,
            summary: "Restarted postgres track 18",
        });
    }
    let mut lines = vec![serde_json::to_string(&DaemonResponse::accepted(
        "job accepted",
        job_id,
    ))?];
    for event in events {
        lines.push(serde_json::to_string(&event)?);
    }
    Ok(lines.join("\n"))
}
