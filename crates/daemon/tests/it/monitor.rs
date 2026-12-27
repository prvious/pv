//! Process contract tests for per-runtime monitors, run through the `pv-monitor` example.
//!
//! Each monitor watches this test process's lifeline, so a test that fails part-way leaves no
//! monitor or runtime behind: when the test process exits, the monitor stops the runtime.

use std::assert_matches;
use std::collections::BTreeMap;
use std::io::{self, BufRead as _, Write as _};
use std::net::SocketAddr;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::os::unix::process::CommandExt as _;
use std::pin::pin;
use std::process::Command;
use std::time::Duration;

use crate::host::{pid_of, poll_until, process_is_alive, wait_until};
use anyhow::{Context, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use daemon::supervisor::MONITOR_CLEANUP_VERIFICATION;
use daemon::{
    DaemonError, LiveRuntime, MonitorCleanup, MonitorErrorKind, MonitorExit, MonitorHooks,
    MonitorPause, MonitorStart, MonitorState, MonitorStop, StopSignal,
};
use futures_util::poll;
use insta::{Settings, assert_snapshot};
use platform::clock::{self, real};
use pv_fake::{ChildGuard, EventKind, FakeSettings, InstalledFake, Lifeline, Persona, Scenario};
use rustix::process::{Signal, kill_process, kill_process_group};
use sqlx::{Connection, PgConnection};
use state::testing::{initialized_home, test_home};
use state::{MonitorReservation, PvPaths, StateError};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};

const SUBJECT: &str = "gateway";
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const FALLBACK: MonitorStop = MonitorStop {
    signal: StopSignal::Terminate,
    grace_ms: 1_000,
};
const STOP: MonitorStop = MonitorStop {
    signal: StopSignal::Terminate,
    grace_ms: 5_000,
};
const POSTGRES_SUBJECT: &str = "resources/postgres/18";
const POSTGRES_STOP: MonitorStop = MonitorStop {
    signal: StopSignal::Interrupt,
    grace_ms: 60_000,
};

#[tokio::test]
async fn monitor_runs_a_runtime_through_stop_and_release() -> Result<()> {
    let harness = Harness::new()?;
    let (fake, started) = harness.start_fake().await?;
    let fake_pid = fake.wait_for_start().await?;
    let record = harness.record()?;
    let instance = harness.instance()?;
    let runtime_birth = platform::inspect_process_start_identity(started.runtime_pid)?;
    let running = daemon::live_runtime(&harness.paths, SUBJECT)?;
    let recorded_subjects = daemon::recorded_monitor_subjects(&harness.paths)?;
    let stopped = daemon::stop_monitor(&harness.paths, SUBJECT, STOP).await?;
    // The monitor still holds the exit until release.
    let after_stop = daemon::live_runtime(&harness.paths, SUBJECT)?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;

    assert_eq!(started.cleanup, MonitorCleanup::Pending);
    assert_eq!(started.exit, None);
    assert_eq!(
        running,
        Some(LiveRuntime {
            instance,
            runtime_pid: started.runtime_pid,
        })
    );
    assert_eq!(recorded_subjects, [SUBJECT]);
    assert_eq!(after_stop, None);
    assert!(daemon::recorded_monitor_subjects(&harness.paths)?.is_empty());
    // The runtime is the gate after exec: same pid, same birth identity.
    assert_eq!(fake_pid, started.runtime_pid);
    assert_eq!(
        runtime_birth.map(|birth| serde_json::json!(birth)),
        Some(record["runtime"]["start_identity"].clone())
    );
    assert_eq!(stopped.stop, Some(STOP));
    assert_eq!(stopped.exit, Some(MonitorExit::Code(0)));
    assert_eq!(stopped.cleanup, MonitorCleanup::Complete);
    assert!(!harness.monitor_dir().exists());
    assert!(harness.reservation_is_free()?);
    let record = serde_json::to_string_pretty(&record)?;
    harness.snapshot(|| assert_snapshot!(record));

    Ok(())
}

/// A Gateway monitor that is still starting holds its reservation, and already the Gateway's
/// listeners, before it publishes the record a stop needs. Stopping the Gateway before the
/// LaunchAgent loads again waits for it instead of finding nothing to stop.
#[tokio::test]
async fn stopping_the_gateway_waits_for_a_monitor_still_starting() -> Result<()> {
    let (_tempdir, paths) = test_home()?;
    let starting = MonitorReservation::acquire(&paths, SUBJECT)?;
    let mut stop = pin!(daemon::stop_recorded_gateway(&paths));
    assert!(poll!(&mut stop).is_pending());
    drop(starting);
    stop.await?;
    let _reservation = MonitorReservation::acquire(&paths, SUBJECT)?;
    Ok(())
}

#[tokio::test]
async fn monitor_requests_follow_the_frozen_contract() -> Result<()> {
    let harness = Harness::new()?;
    harness.start_fake().await?;
    let instance = harness.instance()?;

    let mut replies = Vec::new();
    for request in [
        format!(r#"{{"version":1,"instance":"{instance}","op":"state","added_later":true}}"#),
        format!(r#"{{"version":2,"instance":"{instance}","op":"state"}}"#),
        r#"{"version":1,"instance":"another","op":"state"}"#.to_owned(),
        format!(r#"{{"version":1,"instance":"{instance}","op":"restart"}}"#),
        format!(r#"{{"version":1,"instance":"{instance}","op":"release"}}"#),
        "not json".to_owned(),
    ] {
        let reply = harness.raw_request(&request).await?;
        replies.push(format!("{request}\n{reply}"));
    }
    daemon::stop_monitor(&harness.paths, SUBJECT, STOP).await?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;

    let mut settings = Settings::clone_current();
    settings.add_filter(&instance, "<instance>");
    settings.add_filter(r#""(monitor_pid|runtime_pid)":\d+"#, r#""$1":<pid>"#);
    settings.bind(|| assert_snapshot!(replies.join("\n\n")));

    Ok(())
}

#[tokio::test]
async fn monitor_start_reports_a_missing_command_and_leaves_no_instance() -> Result<()> {
    let harness = Harness::new()?;
    let missing = harness.paths.root().join("runtime/bin/missing");

    let started = harness.start(harness.start_for(&missing, &[])?).await;

    let Err(DaemonError::MonitorStartupFailed { message, .. }) = started else {
        bail!("expected a startup failure, got {started:?}");
    };
    harness.snapshot(|| assert_snapshot!(message));
    assert!(!harness.monitor_dir().exists());
    assert!(harness.reservation_is_free()?);

    Ok(())
}

#[tokio::test]
async fn gate_death_before_exec_is_a_startup_failure() -> Result<()> {
    let (harness, message) = kill_during_startup(StartupDeath::Gate).await?;
    harness.snapshot(|| assert_snapshot!(message));
    assert!(harness.reservation_is_free()?);
    Ok(())
}

#[tokio::test]
async fn exec_then_exit_before_confirmation_preserves_the_status() -> Result<()> {
    let harness = Harness::pausing_at(MonitorPause::AfterPermission)?;
    let listener = StdUnixListener::bind(harness.paths.daemon_socket())?;
    listener.set_nonblocking(true)?;
    let start = harness.start_for(Utf8Path::new("/bin/sh"), &["-c", "exit 7"])?;
    let (started, resumed) = tokio::join!(harness.start(start), async {
        harness.reached(MonitorPause::AfterPermission).await?;
        let runtime_pid = harness.recorded_pid("runtime")?;
        wait_until(WAIT_TIMEOUT, async || {
            Ok(platform::process_is_zombie(runtime_pid)?)
        })
        .await?;
        harness.resume(MonitorPause::AfterPermission)
    });
    resumed?;
    let started = started?;
    let stopped = harness.wait_for_cleanup().await?;
    assert_eq!(started.exit, Some(MonitorExit::Code(7)));
    assert_eq!(stopped.exit, Some(MonitorExit::Code(7)));
    assert_eq!(stopped.cleanup, MonitorCleanup::Complete);
    listener
        .accept()
        .context("the monitor didn't report the crash")?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;
    assert!(harness.reservation_is_free()?);
    Ok(())
}

#[tokio::test]
async fn monitor_retains_an_exit_nobody_was_connected_for() -> Result<()> {
    let harness = Harness::new()?;
    let shell = Utf8Path::new("/bin/sh");

    harness
        .start(harness.start_for(shell, &["-c", "exit 7"])?)
        .await?;
    let exited = harness.wait_for_cleanup().await?;
    // A bare release, as from a controller that disconnects right after: the monitor removes
    // its own records.
    let instance = harness.instance()?;
    harness
        .raw_request(&format!(
            r#"{{"version":1,"instance":"{instance}","op":"release"}}"#
        ))
        .await?;
    wait_until(WAIT_TIMEOUT, async || harness.reservation_is_free()).await?;

    assert_eq!(exited.exit, Some(MonitorExit::Code(7)));
    assert_eq!(exited.stop, None);
    assert_eq!(exited.cleanup, MonitorCleanup::Complete);
    assert!(!harness.monitor_dir().exists());

    Ok(())
}

#[tokio::test]
async fn only_the_gateway_receives_an_admin_stop_and_its_reply_cannot_prove_exit() -> Result<()> {
    for (subject, reply) in [
        (SUBJECT, None),
        (SUBJECT, Some(503)),
        (SUBJECT, Some(200)),
        ("workers/php-8.4", None),
    ] {
        let harness = Harness::new()?;
        let clock = monitor_clock(&harness.paths)?;
        let socket = harness.paths.gateway_admin_socket();
        let config = harness.paths.gateway_root_config();
        pv_fake::write_fixture(&config, &format!("{{\n admin \"unix/{socket}|0600\"\n}}\n"))?;
        pv_fake::write_gateway_control(&config, serde_json::json!({"stop_status": reply}))?;
        let fake = pv_fake::install(&harness.paths.root().join("bin/caddy"), Persona::Caddy)?;
        let mut start =
            harness.start_for(fake.executable(), &["run", "--config", config.as_str()])?;
        start.subject = subject.to_owned();
        harness.start(start).await?;
        // The socket file appears before the fake listens on it.
        wait_until(WAIT_TIMEOUT, async || {
            Ok(UnixStream::connect(&socket).await.is_ok())
        })
        .await?;

        let (stopped, ()) = tokio::try_join!(
            async {
                Ok::<_, anyhow::Error>(
                    daemon::stop_monitor(&harness.paths, subject, FALLBACK).await?,
                )
            },
            async {
                if reply == Some(200) {
                    wait_until(WAIT_TIMEOUT, async || {
                        Ok(!pv_fake::gateway_requests(&config)?.is_empty())
                    })
                    .await?;
                    let state = daemon::monitor_state(&harness.paths, subject).await?;
                    assert_eq!(state.cleanup, MonitorCleanup::Pending);
                    assert_eq!(state.exit, None);
                    // A successful reply from a still-running Gateway must leave
                    // time for the process group to handle SIGTERM.
                    advance_monitor_clock(&clock, "gateway-stop", 250).await?;
                }
                Ok(())
            }
        )?;
        daemon::release_monitor(&harness.paths, subject).await?;
        assert_eq!(stopped.cleanup, MonitorCleanup::Complete);
        let requests = pv_fake::gateway_requests(&config)?;
        if subject == SUBJECT {
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].path, "/stop");
        } else {
            assert!(requests.is_empty());
        }
        assert_eq!(stopped.exit, Some(MonitorExit::Code(0)));
        if subject == SUBJECT && reply.is_none() {
            assert!(signals(&fake)?.is_empty());
        } else {
            assert_eq!(signals(&fake)?, ["SIGTERM"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn gateway_stop_sends_no_bytes_to_a_substitute_admin_socket() -> Result<()> {
    let harness = Harness::new()?;
    let (fake, _) = harness.start_fake().await?;
    fake.wait_for_start().await?;
    let substitute = UnixListener::bind(harness.paths.gateway_admin_socket())?;
    daemon::stop_recorded_gateway(&harness.paths).await?;
    let (mut stream, _) = real::timeout(Duration::from_secs(1), substitute.accept()).await??;
    let mut bytes = Vec::new();
    real::timeout(Duration::from_secs(1), stream.read_to_end(&mut bytes)).await??;
    assert!(bytes.is_empty());
    assert_eq!(signals(&fake)?, ["SIGTERM"]);
    Ok(())
}

#[tokio::test]
async fn monitor_stop_outlives_its_client_and_keeps_its_first_deadline() -> Result<()> {
    let harness = Harness::new()?;
    let clock = monitor_clock(&harness.paths)?;
    let (fake, arguments) = postgres_stop_fixture(&harness.paths, false, false)?;
    let mut start = harness.start_for(fake.executable(), &[])?;
    start.arguments = arguments;
    harness.start(start).await?;
    // This fixture waits on an open client after SIGTERM. Its subject uses the ordinary policy.
    let address = wait_for_postgres_to_serve(&fake).await?;
    let _client =
        PgConnection::connect(&format!("postgres://postgres:password@{address}/postgres")).await?;
    let instance = harness.instance()?;

    // The raw request disconnects as soon as it is accepted.
    harness
        .raw_request(&format!(
            r#"{{"version":1,"instance":"{instance}","op":"stop","signal":"terminate","grace_ms":10000}}"#
        ))
        .await?;
    // A repeated stop waits for the stop the monitor runs, under the first request's deadline.
    let (stopped, ()) = tokio::try_join!(
        async {
            Ok::<_, anyhow::Error>(
                daemon::stop_monitor(&harness.paths, SUBJECT, POSTGRES_STOP).await?,
            )
        },
        async {
            fake.wait_for_signal("SIGTERM").await?;
            advance_monitor_clock(&clock, "stop-grace", 10_000).await
        },
    )?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;

    assert_eq!(
        stopped.stop,
        Some(MonitorStop {
            signal: StopSignal::Terminate,
            grace_ms: 10_000,
        })
    );
    assert_eq!(stopped.exit, Some(MonitorExit::Signal(9)));
    assert_eq!(stopped.cleanup, MonitorCleanup::Complete);

    Ok(())
}

#[tokio::test]
async fn monitor_escalates_postgres_shutdown_only_after_each_grace_period() -> Result<()> {
    for (ignore_sigint, ignore_sigquit, expected_signals, expected_exit) in [
        (false, false, &["SIGINT"][..], MonitorExit::Code(0)),
        (true, false, &["SIGINT", "SIGQUIT"], MonitorExit::Code(0)),
        (true, true, &["SIGINT", "SIGQUIT"], MonitorExit::Signal(9)),
    ] {
        let harness = Harness::new()?;
        let clock = monitor_clock(&harness.paths)?;
        let (fake, arguments) =
            postgres_stop_fixture(&harness.paths, ignore_sigint, ignore_sigquit)?;
        let mut start = harness.start_for(fake.executable(), &[])?;
        start.subject = POSTGRES_SUBJECT.to_owned();
        start.arguments = arguments;
        start.fallback_stop = POSTGRES_STOP;
        harness.start(start).await?;
        wait_for_postgres_to_serve(&fake).await?;

        let (stopped, ()) = tokio::try_join!(
            async {
                Ok::<_, anyhow::Error>(
                    daemon::stop_monitor(&harness.paths, POSTGRES_SUBJECT, POSTGRES_STOP).await?,
                )
            },
            async {
                if ignore_sigint {
                    fake.wait_for_signal("SIGINT").await?;
                    advance_monitor_clock(&clock, "stop-grace", 60_000).await?;
                }
                if ignore_sigquit {
                    fake.wait_for_signal("SIGQUIT").await?;
                    advance_monitor_clock(&clock, "immediate-shutdown", 10_000).await?;
                }
                Ok(())
            },
        )?;
        daemon::release_monitor(&harness.paths, POSTGRES_SUBJECT).await?;

        assert_eq!(stopped.exit, Some(expected_exit));
        assert_eq!(stopped.cleanup, MonitorCleanup::Complete);
        assert_eq!(signals(&fake)?, expected_signals);
    }

    Ok(())
}

/// Something asked for every exit that isn't a crash, such as a logout, and PV must not start the
/// runtime again right away then.
#[tokio::test]
async fn monitor_tells_the_daemon_only_about_a_crash() -> Result<()> {
    for (fake, signal, exit, reported) in [
        (false, Some(Signal::KILL), MonitorExit::Signal(9), true),
        (false, Some(Signal::TERM), MonitorExit::Signal(15), false),
        (true, Some(Signal::TERM), MonitorExit::Code(0), false),
        // PV's own stop, with an exit that would otherwise be a crash.
        (false, None, MonitorExit::Signal(2), false),
    ] {
        let harness = Harness::new()?;
        // This daemon never answers, which must not keep the monitor from its work.
        let listener = StdUnixListener::bind(harness.paths.daemon_socket())?;
        listener.set_nonblocking(true)?;
        let started = if fake {
            let (fake, started) = harness.start_fake().await?;
            fake.wait_for_start().await?;
            started
        } else {
            let start = harness.start_for(Utf8Path::new("/bin/sleep"), &["150"])?;
            harness.start(start).await?
        };
        if let Some(signal) = signal {
            kill(started.runtime_pid, signal)?;
        } else {
            let stop = MonitorStop {
                signal: StopSignal::Interrupt,
                ..STOP
            };
            daemon::stop_monitor(&harness.paths, SUBJECT, stop).await?;
        }
        let exited = harness.wait_for_cleanup().await?;
        // The monitor connects before it answers a request with the exit.
        let report = match listener.accept() {
            Ok((stream, _address)) => {
                stream.set_nonblocking(false)?;
                let mut line = String::new();
                io::BufReader::new(stream).read_line(&mut line)?;
                Some(serde_json::from_str::<serde_json::Value>(&line)?)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
            Err(error) => return Err(error.into()),
        };
        daemon::release_monitor(&harness.paths, SUBJECT).await?;

        assert_eq!(exited.exit, Some(exit));
        assert_eq!(exited.cleanup, MonitorCleanup::Complete);
        let expected = serde_json::json!({
            "protocol_version": daemon::PROTOCOL_VERSION,
            "command": "runtime_crashed",
        });
        assert_eq!(report, reported.then_some(expected), "{exit:?}");
    }

    Ok(())
}

#[tokio::test]
async fn monitor_reports_a_leader_exit_while_its_group_lives_on() -> Result<()> {
    let harness = Harness::new()?;
    let shell = Utf8Path::new("/bin/sh");
    let go = harness.tempdir.path().join("go");
    // The leftover member ignores the stop signal and leaves once the test creates `go`, so the
    // group lives on for exactly as long as the checks below need. It gives up after 150 seconds.
    let mut start = harness.start_for(
        shell,
        &[
            "-c",
            r#"trap '' TERM; (attempt=0; while [ ! -f "$1" ]; do [ "$attempt" -lt 15000 ] || exit 91; attempt=$((attempt + 1)); sleep 0.01; done) & exit 3"#,
            "sh",
            go.as_str(),
        ],
    )?;
    start.fallback_stop.grace_ms = 60_000;
    harness.start(start.clone()).await?;

    let exited = harness.wait_for_state(|state| state.exit.is_some()).await?;
    assert!(daemon::live_runtime(&harness.paths, SUBJECT)?.is_none());
    let release = daemon::release_monitor(&harness.paths, SUBJECT).await;
    let restart = harness.start(start).await;
    state::fs::write_sensitive_file(&go, "")?;
    let cleaned = harness.wait_for_cleanup().await?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;

    assert_eq!(exited.exit, Some(MonitorExit::Code(3)));
    assert_eq!(exited.cleanup, MonitorCleanup::Pending);
    assert_matches!(
        release,
        Err(DaemonError::MonitorRejected {
            kind: MonitorErrorKind::NotReleasable,
            ..
        })
    );
    assert_matches!(restart, Err(DaemonError::MonitorUnavailable { .. }));
    assert_eq!(cleaned.cleanup, MonitorCleanup::Complete);

    Ok(())
}

#[tokio::test]
async fn monitor_cleans_up_a_killed_group_whose_member_is_still_exiting() -> Result<()> {
    let harness = Harness::new()?;
    // Tearing down the descendant's resident memory outlasts the small leader's exit, so the
    // fallback stop starts while a member can no longer take a signal yet is no zombie.
    let fake = pv_fake::install_with_settings(
        &harness.paths.root().join("runtime/bin/runtime"),
        Persona::LongRunning,
        FakeSettings {
            descendant: true,
            descendant_resident_mib: 256,
            ..FakeSettings::default()
        },
    )?;
    let started = harness
        .start(harness.start_for(fake.executable(), &[])?)
        .await?;
    fake.wait_for_event(Duration::from_secs(10), |event| {
        matches!(event.kind, EventKind::DescendantResident).then_some(())
    })
    .await?;
    kill_process_group(pid_of(started.runtime_pid)?, Signal::KILL)?;
    let cleaned = harness.wait_for_cleanup().await?;
    let release = daemon::release_monitor(&harness.paths, SUBJECT).await;

    assert_eq!(cleaned.exit, Some(MonitorExit::Signal(9)));
    assert_eq!(cleaned.cleanup, MonitorCleanup::Complete);
    release?;

    Ok(())
}

#[tokio::test]
async fn monitor_keeps_its_records_when_group_cleanup_is_unproven() -> Result<()> {
    let clock = clock::install_fake_for_test();
    let directory = tempdir()?;
    let harness = Harness::with_hooks(MonitorHooks {
        unknown_group_check_until: Some(directory.path().join("verified")),
        ..MonitorHooks::default()
    })?;
    let (fake, started) = harness.start_fake().await?;
    fake.wait_for_start().await?;

    let (stopped, advanced) = tokio::join!(
        daemon::stop_monitor(&harness.paths, SUBJECT, STOP),
        clock.advance_when_waiting(&MONITOR_CLEANUP_VERIFICATION),
    );
    advanced?;
    let stopped = stopped?;
    let release = daemon::release_monitor(&harness.paths, SUBJECT).await;
    let records_kept = harness.monitor_dir().join("monitor.json").exists();
    let leader_held = platform::process_is_zombie(started.runtime_pid)?;
    kill(started.monitor_pid, Signal::KILL)?;
    wait_until(WAIT_TIMEOUT, async || harness.reservation_is_free()).await?;
    daemon::recover_monitor(&harness.paths, SUBJECT).await?;

    assert_eq!(stopped.exit, Some(MonitorExit::Code(0)));
    assert_eq!(stopped.cleanup, MonitorCleanup::Unproven);
    assert_matches!(
        release,
        Err(DaemonError::MonitorRejected {
            kind: MonitorErrorKind::NotReleasable,
            ..
        })
    );
    assert!(records_kept);
    assert!(leader_held);
    assert!(!harness.monitor_dir().exists());

    Ok(())
}

#[tokio::test]
async fn monitor_verifies_late_cleanup_during_stop_or_on_a_later_attempt() -> Result<()> {
    let clock = clock::install_fake_for_test();
    for retry in [false, true] {
        let directory = tempdir()?;
        let resume = directory.path().join("verified");
        let harness = Harness::with_hooks(MonitorHooks {
            unknown_group_check_until: Some(resume.clone()),
            ..MonitorHooks::default()
        })?;
        let (fake, started) = harness.start_fake().await?;
        fake.wait_for_start().await?;
        let (stopped, ()) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(daemon::stop_recorded_gateway(&harness.paths).await) },
            async {
                let pending = harness
                    .wait_for_state(|state| state.cleanup == MonitorCleanup::Unproven)
                    .await?;
                assert_eq!(pending.exit, Some(MonitorExit::Code(0)));
                assert!(platform::process_is_zombie(started.runtime_pid)?);
                if retry {
                    clock
                        .advance_when_waiting(&MONITOR_CLEANUP_VERIFICATION)
                        .await?;
                } else {
                    state::fs::write_sensitive_file(&resume, "")?;
                }
                Ok(())
            }
        )?;
        if retry {
            assert_matches!(stopped, Err(DaemonError::RuntimeCleanupUnproven { pid, .. })
                if pid == started.runtime_pid);
            assert!(harness.monitor_dir().join("monitor.json").exists());
            state::fs::write_sensitive_file(&resume, "")?;
            daemon::stop_recorded_gateway(&harness.paths).await?;
        } else {
            stopped?;
        }
        assert_eq!(signals(&fake)?, ["SIGTERM"]);
        assert!(!harness.monitor_dir().exists());
    }
    Ok(())
}

#[tokio::test]
async fn monitor_death_during_startup_starts_nothing_and_is_recovered() -> Result<()> {
    for point in [
        MonitorPause::BeforePublication,
        MonitorPause::BeforePermission,
        MonitorPause::GateAfterPermission,
    ] {
        kill_during_startup(StartupDeath::Monitor(point)).await?;
    }

    Ok(())
}

#[tokio::test]
async fn recovery_refuses_a_live_monitor_and_stops_a_killed_monitors_runtime() -> Result<()> {
    let harness = Harness::new()?;
    let (fake, started) = harness.start_fake().await?;
    fake.wait_for_start().await?;

    kill(started.monitor_pid, Signal::STOP)?;
    let refused = daemon::recover_monitor(&harness.paths, SUBJECT).await;
    kill(started.monitor_pid, Signal::KILL)?;
    wait_until(WAIT_TIMEOUT, async || harness.reservation_is_free()).await?;
    daemon::recover_monitor(&harness.paths, SUBJECT).await?;

    assert_matches!(refused, Err(DaemonError::MonitorUnavailable { .. }));
    // launchd reaps the orphaned runtime.
    wait_until(WAIT_TIMEOUT, async || {
        Ok(!process_is_alive(started.runtime_pid)?)
    })
    .await?;

    assert_eq!(signals(&fake)?, ["SIGTERM"]);
    assert!(!harness.monitor_dir().exists());

    Ok(())
}

#[tokio::test]
async fn recovery_never_signals_a_changed_foreign_or_previous_boot_runtime() -> Result<()> {
    let harness = Harness::new()?;
    let mut bystander = ChildGuard::spawn(Command::new("/bin/sleep").arg("30").process_group(0))?;
    let pid = bystander.0.id();
    let birth = platform::inspect_process_start_identity(pid)?
        .ok_or_else(|| anyhow!("bystander {pid} has no identity"))?;
    let current_boot = String::from(platform::current_boot_session_id()?);
    let changed_birth = serde_json::json!({
        "seconds": 1,
        "microseconds": 0,
    });

    // The exact runtime identity, but recorded during another boot.
    harness.write_record(
        1,
        pid,
        &serde_json::json!(birth),
        "00000000-0000-0000-0000-000000000001",
    )?;
    let previous_boot_recovery = daemon::recover_monitor(&harness.paths, SUBJECT).await;
    let previous_boot_records = harness.monitor_dir().exists();
    // The exact runtime identity from this boot, but written by another protocol version.
    harness.write_record(2, pid, &serde_json::json!(birth), &current_boot)?;
    let foreign_recovery = daemon::recover_monitor(&harness.paths, SUBJECT).await;
    let foreign_records = harness.monitor_dir().join("monitor.json").exists();
    let record_path = harness.monitor_dir().join("monitor.json");
    for corrupt_record in [
        br#"{"version":1,"boot_session_id":"#.as_slice(),
        b"{\"version\":1,\"subject\":\"\xff\"}",
    ] {
        state::fs::remove_file_if_exists(&record_path)?;
        state::fs::open_private_append_file(&record_path)?.write_all(corrupt_record)?;
        let recovery = daemon::recover_monitor(&harness.paths, SUBJECT).await;
        assert_matches!(recovery, Err(DaemonError::CorruptMonitorRecord { .. }));
    }
    // The truncated record cannot prove which boot it came from. Moving it aside manually
    // after a restart leaves an empty reservation that can be recovered without signalling.
    state::fs::rename(
        &record_path,
        &harness.tempdir.path().join("corrupt-monitor.json"),
    )?;
    daemon::recover_monitor(&harness.paths, SUBJECT).await?;
    let (fake, _) = harness.start_fake().await?;
    fake.wait_for_start().await?;
    daemon::stop_monitor(&harness.paths, SUBJECT, STOP).await?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;
    harness.write_record(1, pid, &changed_birth, &current_boot)?;
    let changed_recovery = daemon::recover_monitor(&harness.paths, SUBJECT).await;

    assert!(previous_boot_recovery.is_ok());
    assert!(!previous_boot_records);
    assert_matches!(
        foreign_recovery,
        Err(DaemonError::IncompatibleMonitorRecord { .. })
    );
    assert!(foreign_records);
    assert_matches!(
        changed_recovery,
        Err(DaemonError::UnverifiedProcessGroup { pid: refused }) if refused == pid
    );
    assert!(bystander.0.try_wait()?.is_none());
    assert!(harness.monitor_dir().exists());

    bystander.0.kill()?;
    bystander.0.wait()?;
    daemon::recover_monitor(&harness.paths, SUBJECT).await?;
    assert!(!harness.monitor_dir().exists());

    Ok(())
}

#[tokio::test]
async fn concurrent_spawns_never_inherit_the_reservation() -> Result<()> {
    let harness = Harness::pausing_at(MonitorPause::BeforePublication)?;
    let (_, start) = harness.prepare_fake()?;

    let (started, bystander) = tokio::join!(harness.start(start), async {
        harness.reached(MonitorPause::BeforePublication).await?;
        // Spawned while the controller holds the reservation and the monitor's startup is open.
        let bystander = ChildGuard::spawn(Command::new("/bin/sleep").arg("30"))?;
        harness.resume(MonitorPause::BeforePublication)?;
        anyhow::Ok(bystander)
    });
    let _bystander = bystander?;
    started?;
    daemon::stop_monitor(&harness.paths, SUBJECT, STOP).await?;
    // Release waits for the reservation, which a bystander holding it would block.
    daemon::release_monitor(&harness.paths, SUBJECT).await?;

    assert!(harness.reservation_is_free()?);

    Ok(())
}

#[tokio::test]
async fn closed_lifeline_stops_the_runtime_and_releases_the_monitor() -> Result<()> {
    let lifeline = Lifeline::new()?;
    // Through the hooks, as for a daemon running inside a test, whose starts pass no lifeline.
    let harness = Harness::with_hooks(MonitorHooks {
        lifeline_fd: Some(lifeline.read.as_raw_fd()),
        ..MonitorHooks::default()
    })?;
    let executable = harness.paths.root().join("runtime/bin/runtime");
    // The fake's own lifeline is off, so only the monitor can stop it.
    let fake = pv_fake::install_with(
        &pv_fake::binary()?,
        &executable,
        &Scenario {
            persona: Persona::LongRunning,
            lifeline_fd: None,
            settings: FakeSettings::default(),
        },
    )?;
    let mut start = harness.start_for(fake.executable(), &[])?;
    start.lifeline_fd = None;
    let started = harness.start(start).await?;
    fake.wait_for_start().await?;

    // The controller dies.
    drop(lifeline);
    wait_until(WAIT_TIMEOUT, async || Ok(!harness.monitor_dir().exists())).await?;
    wait_until(WAIT_TIMEOUT, async || harness.reservation_is_free()).await?;

    assert_eq!(signals(&fake)?, ["SIGTERM"]);
    assert!(!process_is_alive(started.runtime_pid)?);

    Ok(())
}

#[tokio::test]
async fn overlong_socket_paths_are_rejected_before_anything_starts() -> Result<()> {
    let tempdir = tempdir()?;
    let paths = PvPaths::for_home(tempdir.path().join("a".repeat(80)));
    let start = Harness::new()?.start_for(Utf8Path::new("/bin/sh"), &[])?;

    assert_matches!(
        daemon::start_monitor(&paths, Utf8Path::new("/nonexistent"), start, None).await,
        Err(DaemonError::MonitorSocketPathTooLong { limit: 103, .. })
    );
    assert!(!paths.monitors().exists());

    Ok(())
}

#[tokio::test]
async fn symlinked_logs_are_rejected_before_the_runtime_starts() -> Result<()> {
    let harness = Harness::new()?;
    let (fake, start) = harness.prepare_fake()?;
    let target = harness.tempdir.path().join("elsewhere.log");
    state::fs::write_sensitive_file(&target, "")?;
    fs_err::os::unix::fs::symlink(&target, &start.log_path)?;

    let started = harness.start(start).await;

    assert_matches!(started, Err(DaemonError::MonitorStartupFailed { .. }));
    assert_eq!(state::fs::read_to_string(&target)?, "");
    assert!(fake.events()?.is_empty());
    assert!(!harness.monitor_dir().exists());

    Ok(())
}

#[tokio::test]
async fn held_rotation_still_lets_the_monitor_exit() -> Result<()> {
    let harness = Harness::with_hooks(MonitorHooks {
        pauses: vec![MonitorPause::RotationCopy],
        rotation_bytes: Some(1),
        rotation_interval_ms: Some(20),
        ..MonitorHooks::default()
    })?;
    let shell = Utf8Path::new("/bin/sh");
    harness
        .start(harness.start_for(shell, &["-c", "echo started; while :; do sleep 0.1; done"])?)
        .await?;

    harness.reached(MonitorPause::RotationCopy).await?;
    daemon::stop_monitor(&harness.paths, SUBJECT, STOP).await?;
    daemon::release_monitor(&harness.paths, SUBJECT).await?;

    assert!(harness.reservation_is_free()?);
    assert!(!harness.monitor_dir().exists());

    Ok(())
}

enum StartupDeath {
    Monitor(MonitorPause),
    Gate,
}

async fn kill_during_startup(death: StartupDeath) -> Result<(Harness, String)> {
    let point = match death {
        StartupDeath::Monitor(point) => point,
        StartupDeath::Gate => MonitorPause::GateAfterPermission,
    };
    let harness = Harness::pausing_at(point)?;
    let (fake, start) = harness.prepare_fake()?;
    let (started, killed) = tokio::join!(harness.start(start), async {
        let paused = harness.reached(point).await?;
        let pid = match death {
            // The gate wrote this pause file. Find its parent in the record.
            StartupDeath::Monitor(MonitorPause::GateAfterPermission) => {
                harness.recorded_pid("monitor")?
            }
            _ => paused,
        };
        kill(pid, Signal::KILL)
    });
    killed?;
    let Err(DaemonError::MonitorStartupFailed { message, .. }) = started else {
        bail!("{point:?}: expected startup failure, got {started:?}");
    };
    assert!(!harness.monitor_dir().exists(), "{point:?}");
    assert!(fake.events()?.is_empty(), "{point:?}");
    Ok((harness, message))
}

struct Harness {
    tempdir: Utf8TempDir,
    paths: PvPaths,
    monitor: Utf8PathBuf,
}

impl Harness {
    fn new() -> Result<Self> {
        Self::with_hooks(MonitorHooks::default())
    }

    fn pausing_at(point: MonitorPause) -> Result<Self> {
        Self::with_hooks(MonitorHooks {
            pauses: vec![point],
            ..MonitorHooks::default()
        })
    }

    fn with_hooks(mut hooks: MonitorHooks) -> Result<Self> {
        let (tempdir, paths) = initialized_home()?;
        let pauses = tempdir.path().join("pauses");
        state::fs::ensure_user_dir(&pauses)?;
        hooks.pause_dir = Some(pauses);
        state::fs::write_sensitive_file(
            &paths.home().join("pv-monitor-hooks.json"),
            &serde_json::to_string(&hooks)?,
        )?;

        Ok(Self {
            tempdir,
            paths,
            monitor: pv_fake::example_binary("pv-monitor")?,
        })
    }

    fn start_for(&self, command: &Utf8Path, arguments: &[&str]) -> Result<MonitorStart> {
        Ok(MonitorStart {
            subject: SUBJECT.to_owned(),
            command: command.to_owned(),
            arguments: arguments.iter().map(ToString::to_string).collect(),
            private_environment: BTreeMap::new(),
            log_path: self.paths.logs().join("runtime.log"),
            fallback_stop: FALLBACK,
            lifeline_fd: Some(pv_fake::lifeline_fd()?),
        })
    }

    fn prepare_fake(&self) -> Result<(InstalledFake, MonitorStart)> {
        let fake = pv_fake::install(
            &self.paths.root().join("runtime/bin/runtime"),
            Persona::LongRunning,
        )?;
        let start = self.start_for(fake.executable(), &[])?;
        Ok((fake, start))
    }

    async fn start_fake(&self) -> Result<(InstalledFake, MonitorState)> {
        let (fake, start) = self.prepare_fake()?;
        Ok((fake, self.start(start).await?))
    }

    async fn start(&self, start: MonitorStart) -> daemon::Result<MonitorState> {
        daemon::start_monitor(&self.paths, &self.monitor, start, None).await
    }

    fn monitor_dir(&self) -> Utf8PathBuf {
        self.paths.monitor_dir(SUBJECT)
    }

    fn record(&self) -> Result<serde_json::Value> {
        let record = state::fs::read_to_string(&self.monitor_dir().join("monitor.json"))?;

        Ok(serde_json::from_str(&record)?)
    }

    fn recorded_pid(&self, process: &str) -> Result<u32> {
        Ok(serde_json::from_value(
            self.record()?[process]["pid"].take(),
        )?)
    }

    fn instance(&self) -> Result<String> {
        self.record()?["instance"]
            .as_str()
            .map(ToOwned::to_owned)
            .context("record has no instance")
    }

    /// Writes a record as a dead monitor of protocol `version` would have left it, naming `pid`
    /// as its runtime.
    fn write_record(
        &self,
        version: u32,
        pid: u32,
        start_identity: &serde_json::Value,
        boot_session_id: &str,
    ) -> Result<()> {
        let record = serde_json::json!({
            "version": version,
            "subject": SUBJECT,
            "instance": "0123456789abcdef0123456789abcdef",
            "boot_session_id": boot_session_id,
            "monitor": { "pid": pid, "start_identity": start_identity },
            "runtime": { "pid": pid, "start_identity": start_identity },
            "command": "/bin/sleep",
            "arguments": ["30"],
            "log_path": self.paths.logs().join("runtime.log"),
            "fallback_stop": { "signal": "terminate", "grace_ms": 1_000 },
        });
        state::fs::write_sensitive_file(
            &self.monitor_dir().join("monitor.json"),
            &serde_json::to_string_pretty(&record)?,
        )?;

        Ok(())
    }

    async fn raw_request(&self, line: &str) -> Result<String> {
        let stream = UnixStream::connect(self.monitor_dir().join("sock")).await?;
        let (read, mut write) = stream.into_split();
        write.write_all(format!("{line}\n").as_bytes()).await?;
        let mut reply = String::new();
        BufReader::new(read).read_line(&mut reply).await?;

        Ok(reply.trim_end().to_owned())
    }

    async fn wait_for_cleanup(&self) -> Result<MonitorState> {
        self.wait_for_state(|state| state.cleanup != MonitorCleanup::Pending)
            .await
    }

    async fn wait_for_state(&self, done: impl Fn(&MonitorState) -> bool) -> Result<MonitorState> {
        poll_until(WAIT_TIMEOUT, POLL_INTERVAL, async || {
            let state = daemon::monitor_state(&self.paths, SUBJECT).await?;
            Ok(done(&state).then_some(state))
        })
        .await
        .context("monitor never reached the expected state")
    }

    /// Waits for the monitor or gate to pause at `point`, and returns the paused pid.
    async fn reached(&self, point: MonitorPause) -> Result<u32> {
        let reached = self.pause_file(point, "reached")?;
        wait_until(WAIT_TIMEOUT, async || Ok(reached.exists())).await?;

        Ok(state::fs::read_to_string(&reached)?.trim().parse()?)
    }

    fn resume(&self, point: MonitorPause) -> Result<()> {
        state::fs::write_sensitive_file(&self.pause_file(point, "continue")?, "")?;

        Ok(())
    }

    fn pause_file(&self, point: MonitorPause, suffix: &str) -> Result<Utf8PathBuf> {
        let name = serde_json::to_value(point)?
            .as_str()
            .map(ToOwned::to_owned)
            .context("pause point is not a string")?;

        Ok(self.tempdir.path().join(format!("pauses/{name}.{suffix}")))
    }

    fn reservation_is_free(&self) -> Result<bool> {
        match MonitorReservation::acquire(&self.paths, SUBJECT) {
            Ok(_reservation) => Ok(true),
            Err(StateError::CoordinationLockHeld { .. }) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn snapshot(&self, assertion: impl FnOnce()) {
        let mut settings = Settings::clone_current();
        settings.add_filter(self.tempdir.path().as_str(), "<tempdir>");
        settings.add_filter(r#""(pid|seconds|microseconds)": \d+"#, r#""$1": <number>"#);
        settings.add_filter(
            r#""instance": "[0-9a-f]{32}""#,
            r#""instance": "<instance>""#,
        );
        settings.add_filter(
            r#""boot_session_id": "[0-9A-F-]{36}""#,
            r#""boot_session_id": "<boot>""#,
        );

        settings.bind(assertion)
    }
}

fn signals(fake: &InstalledFake) -> Result<Vec<String>> {
    Ok(fake
        .events()?
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Signal { signal } => Some(signal),
            _ => None,
        })
        .collect())
}

pub(super) fn postgres_stop_fixture(
    paths: &PvPaths,
    ignore_sigint: bool,
    ignore_sigquit: bool,
) -> Result<(InstalledFake, Vec<String>)> {
    let fake = pv_fake::install_with_settings(
        &paths.root().join("runtime/bin/postgres"),
        Persona::Postgres,
        FakeSettings {
            postgres_ignore_sigint: ignore_sigint,
            postgres_ignore_sigquit: ignore_sigquit,
            ..FakeSettings::default()
        },
    )?;
    let data = paths.resource_data_dir("postgres", "18");
    state::fs::ensure_user_dir(&data)?;
    for (file, value) in [
        ("PG_VERSION", "18\n"),
        ("initdb.username", "postgres"),
        ("initdb.password", "password"),
        ("databases/postgres", ""),
    ] {
        state::fs::write_sensitive_file(&data.join(file), value)?;
    }
    resources::ensure_postgres_user_config(paths, "18")?;
    let user_config = resources::postgres_user_config(paths, "18");
    state::fs::write_sensitive_file(
        &data.join("postgresql.conf"),
        &format!("include = '{user_config}'\n"),
    )?;
    let mut arguments = vec!["-D".to_owned(), data.to_string()];
    let settings = [
        format!("data_directory={data}"),
        format!("hba_file={data}/pg_hba.conf"),
        format!("ident_file={data}/pg_ident.conf"),
        "listen_addresses=127.0.0.1".to_owned(),
        format!("port={}", pv_fake::port()?),
        "unix_socket_directories=".to_owned(),
        "dynamic_library_path=$libdir".to_owned(),
        "logging_collector=off".to_owned(),
        "log_destination=stderr".to_owned(),
    ];
    arguments.extend(
        settings
            .into_iter()
            .flat_map(|setting| ["-c".to_owned(), setting]),
    );

    Ok((fake, arguments))
}

pub(super) fn monitor_clock(paths: &PvPaths) -> Result<Utf8PathBuf> {
    let directory = paths.home().join("pv-monitor-clock");
    state::fs::ensure_user_dir(&directory)?;

    Ok(directory)
}

pub(super) async fn wait_for_postgres_to_serve(fake: &InstalledFake) -> Result<SocketAddr> {
    fake.wait_for_event(Duration::from_secs(10), |event| match event.kind {
        EventKind::TcpReady { address } => Some(address),
        _ => None,
    })
    .await
}

async fn advance_monitor_clock(directory: &Utf8Path, stage: &str, expected_ms: u64) -> Result<()> {
    let request = directory.join(stage);
    state::fs::write_sensitive_file(&request, "")?;
    let elapsed = request.with_extension("elapsed");
    wait_until(WAIT_TIMEOUT, async || Ok(elapsed.exists())).await?;
    assert_eq!(
        state::fs::read_to_string(&elapsed)?.parse::<u64>()?,
        expected_ms
    );

    Ok(())
}

fn kill(pid: u32, signal: Signal) -> Result<()> {
    kill_process(pid_of(pid)?, signal)?;

    Ok(())
}
