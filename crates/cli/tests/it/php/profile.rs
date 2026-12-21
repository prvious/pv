use std::io::Write;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use daemon::profile::{self, PROFILE_OBSERVATION};
use flate2::Compression;
use flate2::write::GzEncoder;
use insta::{allow_duplicates, assert_debug_snapshot};
use platform::clock;
use protocol::{ProfileAction, ProfileMetrics, WebProfile};
use pv_fake::{Persona, gateway_requests, write_fixture, write_gateway_control};
use resources::php_extensions::SPX_EXTENSION_PATH;
use serde_json::{Value, json};
use state::{Database, JobStatus, PortRequest, ProjectRecord, PvPaths, fs};

use super::{
    finish_php_daemon_test, linked_project, select_project_php_track, wait_for_php_reconciliation,
};
use crate::support::php_cli::{php83, php84};
use crate::support::{
    TestEnvironment, register_project, run_pv, start_offline_daemon, tempdir_settings,
};

#[test]
fn profiling_rejects_unsupported_builds_before_exec() -> Result<()> {
    let (directory, paths, project) = linked_project("php: 8.4\n")?;
    select_project_php_track(paths.home(), &project, "8.4")?;
    php84().record_cli_only(paths.home())?;
    let environment = TestEnvironment::offline(paths.home(), &project.path);
    let _settings = tempdir_settings(directory.path()).bind_to_scope();
    assert_debug_snapshot!(run_pv(&["profile", "--", "php", "artisan"], &environment)?);
    assert!(environment.exec_calls().is_empty());
    assert!(!fs::path_entry_exists(&paths.profiles())?);
    environment.assert_offline();
    Ok(())
}

fn command_json(environment: &TestEnvironment, arguments: &[&str]) -> Result<Value> {
    let output = run_pv(arguments, environment)?;
    ensure!(
        output.exit_code == ExitCode::SUCCESS,
        "{arguments:?} {output:?}"
    );
    ensure!(output.stderr.is_empty(), "{output:?}");
    Ok(serde_json::from_str(&output.stdout)?)
}

async fn with_worker(
    blog_track: &str,
    check: impl AsyncFnOnce(PvPaths, ProjectRecord, Utf8PathBuf, Utf8PathBuf) -> Result<()>,
) -> Result<()> {
    let (directory, paths, project) = linked_project("php: 8.4\n")?;
    let other = directory.path().join("blog");
    write_fixture(&other.join("pv.yml"), &format!("php: {blog_track}\n"))?;
    let other = register_project(paths.home(), &other, Some("blog.test"))?.path;
    let (cli, worker) = php84().record(paths.home())?;
    for release in [&cli, &worker] {
        write_fixture(&release.join(SPX_EXTENSION_PATH), "")?;
    }
    pv_fake::install(&worker.join("bin/frankenphp"), Persona::FrankenPhp)?;
    let caddy = paths.resources().join("caddy/2/releases/test-pv1");
    pv_fake::install(&caddy.join("bin/caddy"), Persona::Caddy)?;
    pv_fake::seed_local_ca(&paths)?;
    let mut database = Database::open(&paths)?;
    database.record_managed_resource_track_installed("caddy", "2", "test-pv1", &caddy)?;
    database.assign_port(PortRequest::php_worker("8.4", pv_fake::port()?), |_| true)?;
    if blog_track == "8.3" {
        let (_, older) = php83().record(paths.home())?;
        pv_fake::install(&older.join("bin/frankenphp"), Persona::FrankenPhp)?;
        database.assign_port(PortRequest::php_worker("8.3", pv_fake::port()?), |_| true)?;
    }
    let daemon = start_offline_daemon(&paths).await?;
    let outcome = async {
        let startup = wait_for_php_reconciliation(&paths, "job_000001").await?;
        ensure!(startup.status == JobStatus::Succeeded, "{startup:?}");
        write_gateway_control(
            &paths.worker_root_config("8.4"),
            json!({"profile":{"active":true,"admitted":0,"pending":0}}),
        )?;
        check(paths.clone(), project, other, cli).await
    }
    .await;
    finish_php_daemon_test(&paths, daemon, outcome).await
}

#[tokio::test]
async fn an_older_serving_track_requires_an_update_before_any_project_can_record() -> Result<()> {
    with_worker("8.3", async |paths, project, _, _| {
        for action in [
            ProfileAction::Start(WebProfile::default()),
            ProfileAction::Command {
                pid: std::process::id(),
                metrics: ProfileMetrics::Default,
            },
        ] {
            let error = profile::control(&paths, &project.id, action).await.unwrap_err();
            allow_duplicates! {
                assert_debug_snapshot!(error.to_string(), @r#""PHP worker 8.3 cannot protect saved profiles. Run `pv php:update` and check `pv status`""#);
            }
        }
        assert!(!fs::path_entry_exists(&paths.profiles())?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_temporary_admin_outage_cannot_finish_a_live_rule_or_suppress_stop() -> Result<()> {
    with_worker("8.4", async |paths, project, _, _| {
        let clock = clock::install_fake_for_test();
        let settings = WebProfile::default();
        let status = profile::control(&paths, &project.id, ProfileAction::Start(settings)).await?;
        let recording = profile::find(&paths, &project.id, &status.id)?;
        let socket = paths.worker_admin_socket("8.4");
        let held = socket.with_extension("held");
        fs_err::rename(&socket, &held)?;
        // Advance through the old two-second abandonment window while
        // FrankenPHP is still running and serving the same Project.
        for _ in 0..12 {
            clock.advance_when_waiting(&PROFILE_OBSERVATION).await?;
        }
        fs_err::rename(&held, &socket)?;
        let progress = recording.progress(&paths)?;
        assert!(progress.status.active && !progress.complete());
        let stop = ProfileAction::Stop { id: status.id };
        assert!(!profile::control(&paths, &project.id, stop).await?.active);
        let calls = gateway_requests(&paths.worker_root_config("8.4"))?;
        assert!(
            calls
                .iter()
                .any(|call| call.method == "DELETE" && call.path == "/pv/profile")
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn lost_admission_reply_stops_the_rule_and_recovers_an_unpublished_trace() -> Result<()> {
    with_worker("8.4", async |paths, project, _, _| {
        let clock = clock::install_fake_for_test();
        let config = paths.worker_root_config("8.4");
        // A worker may have armed the rule before returning an invalid reply.
        write_gateway_control(&config, json!({"profile":{"active":true}}))?;
        let action = ProfileAction::Start(WebProfile::default());
        assert!(profile::control(&paths, &project.id, action).await.is_err());
        let history = profile::history(&paths, &project.id)?;
        let recording = history.first().context("lost admission")?;
        // PHP opened the trace but never published a count or metadata.
        let directory = recording.directory(&paths);
        for name in [
            "spx-full-1.txt.gz",
            "spx-full-09.txt.gz",
            "unrelated-8.txt.gz",
        ] {
            write_fixture(&directory.join(name), "partial")?;
        }
        write_gateway_control(
            &config,
            json!({"profile":{"active":true,"admitted":0,"pending":0}}),
        )?;
        clock.advance_when_waiting(&PROFILE_OBSERVATION).await?;
        clock.advance_when_waiting(&PROFILE_OBSERVATION).await?;
        let progress = recording.progress(&paths)?;
        assert!(progress.interrupted && !progress.status.active);
        assert_eq!(progress.status.admitted, 1);
        assert!(
            gateway_requests(&config)?
                .iter()
                .any(|call| { call.method == "DELETE" && call.path == "/pv/profile" })
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn captures_stay_with_their_project_and_command_profiling_keeps_php_arguments() -> Result<()>
{
    with_worker("8.4", async |paths, project, other, cli| {
        tokio::task::spawn_blocking(move || exercise_capture(&paths, &project, &other, &cli))
            .await?
    })
    .await
}

fn exercise_capture(
    paths: &PvPaths,
    project: &ProjectRecord,
    other: &Utf8Path,
    cli: &Utf8Path,
) -> Result<()> {
    let home = paths.home();
    let config = paths.worker_root_config("8.4");
    let environment = TestEnvironment::new(home, &project.path);
    for args in [
        &["profile", "--route", "POST /checkout?api_key=secret"][..],
        &["profile", "--route", "GET /café"],
        &["profile", "--route", "GET /incomplete%2"],
        &["profile", "--route", "GET /invalid%xy"],
        &["profile", "--next", "0"],
        &["profile", "--next", "1", "--", "php", "artisan"],
        &["profile", "--json", "--", "php", "artisan"],
        &["profile", "--", "bash", "-c", "foo"],
        &["profile:show", "--wait"],
        &["profile:show", "../../config"],
    ] {
        assert_ne!(
            run_pv(args, &environment)?.exit_code,
            ExitCode::SUCCESS,
            "{args:?}"
        );
    }
    assert!(environment.exec_calls().is_empty());
    assert!(!fs::path_entry_exists(&paths.profiles())?);
    let receipt = command_json(
        &environment,
        &[
            "profile",
            "--next",
            "2",
            "--route",
            "POST /checkout",
            "--json",
        ],
    )?;
    assert_eq!(receipt["project"], "acme.test");
    let id = receipt["id"].as_str().context("no recording id")?;
    let requests = gateway_requests(&config)?;
    let action = requests
        .iter()
        .find(|request| request.method == "POST" && request.path == "/pv/profile")
        .context("no worker admission")?;
    assert_eq!(
        serde_json::from_str::<Value>(&action.body)?,
        json!({
            "id":id, "project":project.id, "seconds":300,"limit":2, "method":"POST","path":"/checkout","metrics":"wt,zm","builtins":false
        })
    );
    let blog = TestEnvironment::new(home, other);
    assert_eq!(
        command_json(&blog, &["profile:show", "--json"])?,
        json!({"recordings":[]})
    );
    for command in ["profile:show", "profile:stop"] {
        assert_eq!(
            run_pv(&[command, id, "--json"], &blog)?.exit_code,
            ExitCode::FAILURE
        );
    }

    let args = ["artisan", "route:list", "--json", "--no-color"];
    let output = run_pv(
        &[&["profile", "--metrics", "all", "--", "php"][..], &args].concat(),
        &environment,
    )?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    run_pv(&["shim:php", "artisan"], &environment)?;
    let calls = environment.exec_calls();
    let [capture, ordinary] = calls.as_slice() else {
        anyhow::bail!("unexpected calls: {calls:?}")
    };
    assert_eq!(capture.program, cli.join("bin/php").as_std_path());
    assert_eq!(capture.program, ordinary.program);
    assert_eq!(ordinary.args, ["artisan"]);
    assert_eq!(capture.args[2..], args);
    assert_eq!(
        capture.args[1],
        format!("extension={}", cli.join(SPX_EXTENSION_PATH))
    );
    assert!(
        capture
            .env
            .contains(&("SPX_METRICS".into(), ProfileMetrics::All.keys().into()))
    );
    assert!(!ordinary.env.iter().any(|(key, _)| key.starts_with("SPX_")));
    let history = command_json(&environment, &["profile:show", "--json"])?;
    let recordings = history["recordings"].as_array().context("no history")?;
    assert_eq!(recordings.len(), 2);
    let command = recordings.iter().find(|r| r["kind"] == "cli").unwrap();
    assert!(
        capture.env.contains(&(
            "PV_SPX_DIRECTORY".into(),
            paths
                .profiles()
                .join(command["id"].as_str().unwrap())
                .into_string()
        ))
    );
    write_gateway_control(
        &config,
        json!({"profile":{"active":true,"admitted":2,"pending":1}}),
    )?;
    let stopped = command_json(&environment, &["profile:stop", "--json"])?;
    assert_eq!(
        stopped,
        json!({"id":id,"active":false,"admitted":2,"pending":1})
    );
    let directory = paths.profiles().join(id);
    write_fixture(
        &directory.join("spx-full-1.error"),
        "SPX call depth exceeded\n",
    )?;
    publish_report(&directory)?;
    write_gateway_control(
        &config,
        json!({"profile":{"active":false,"admitted":2,"pending":0}}),
    )?;
    let result = command_json(&environment, &["profile:show", id, "--wait", "--json"])?;
    assert_eq!(result["complete"], true);
    assert_eq!(result["failed"], 1);
    assert_eq!(result["admitted"], 2);
    assert_eq!(
        result["failures"],
        json!([{"index":1,"error":"SPX call depth exceeded"}])
    );
    assert_eq!(result["reports"][0]["index"], 2);
    assert_eq!(result["reports"][0]["path"], "/checkout");
    assert_eq!(
        result["reports"][0]["analysis"]["functions"][0]["costs"][0]["self_cost"],
        3000.0
    );
    assert!(!result.to_string().contains("secret"));

    // A valid summary does not guarantee the gzip trailer survived.
    let trace = directory.join("spx-full-2.txt.gz");
    let mut bytes = fs_err::read(&trace)?;
    bytes.pop();
    fs_err::write(&trace, bytes)?;
    let damaged = command_json(&environment, &["profile:show", id, "--json"])?;
    assert_eq!(damaged["failed"], 2);
    assert!(damaged["reports"][0]["error"].is_string());

    // Missing status for one result cannot make the CLI result undiscoverable.
    write_fixture(&directory.join("status.json"), "broken")?;
    let history = command_json(&environment, &["profile:show", "--json"])?;
    assert_eq!(history["recordings"][0]["id"], command["id"]);
    assert_eq!(history["unavailable"][0]["id"], id);
    assert!(history["unavailable"][0]["error"].is_string());
    environment.assert_offline();
    Ok(())
}

fn publish_report(directory: &Utf8Path) -> Result<()> {
    let mut trace = GzEncoder::new(Vec::new(), Compression::fast());
    trace.write_all(b"[events]\n0 1 0 0\n0 0 3000 128\n[functions]\ncheckout\n")?;
    fs_err::write(directory.join("spx-full-2.txt.gz"), trace.finish()?)?;
    let metadata = json!({
        "key":"spx-full-2","exec_ts":100,"host_name":"local","process_pid":22,"process_tid":0,
        "process_pwd":"/private/secret","cli":0,"cli_command_line":"","http_request_uri":"/checkout?token=secret",
        "http_method":"POST","http_host":"acme.test","custom_metadata_str":null,
        "wall_time_ms":3,"peak_memory_usage":128,"called_function_count":1,
        "call_count":1,"recorded_call_count":1,"enabled_metrics":["wt","zm"]
    });
    write_fixture(&directory.join("spx-full-2.json"), &metadata.to_string())
}
