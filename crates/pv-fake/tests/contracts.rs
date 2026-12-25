//! Contract tests that run the `pv-fake` binary directly, without the daemon supervisor.
#![cfg(test)]

use std::assert_matches;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use pv_fake::{ChildGuard, EventKind, FakeSettings, InstalledFake, Lifeline, Persona, Scenario};
use rustix::process::Signal;

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
#[test]
fn closing_the_lifeline_kills_the_fake_without_killing_a_shared_process_group() -> Result<()> {
    // In the shared case, signalling the whole group would kill this test too.
    for own_group in [true, false] {
        let tempdir = tempdir()?;
        let Lifeline { read, write } = Lifeline::new()?;
        let fake = install(
            tempdir.path(),
            "frankenphp",
            Persona::LongRunning,
            Some(read.as_raw_fd()),
        )?;
        let mut child = spawn(&fake, own_group)?;
        assert!(wait_for_start(&fake, &mut child)?);
        drop(write);
        assert_eq!(
            child.wait_for_exit(WAIT_TIMEOUT)?.signal(),
            Some(Signal::KILL.as_raw())
        );
        let events = event_kinds(&fake)?;
        assert_matches!(
            events.as_slice(),
            [EventKind::Started { .. }, EventKind::LifelineFired],
            "{events:?}"
        );
    }
    Ok(())
}

fn install(
    root: &Utf8Path,
    name: &str,
    persona: Persona,
    lifeline_fd: Option<i32>,
) -> Result<InstalledFake> {
    pv_fake::install_with(
        Utf8Path::new(env!("CARGO_BIN_EXE_pv-fake")),
        &root.join("bin").join(name),
        &Scenario {
            persona,
            lifeline_fd,
            settings: FakeSettings::default(),
        },
    )
}

fn fake_command(fake: &InstalledFake) -> Result<Command> {
    let mut command = Command::new(fake.executable());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(state::fs::open_private_append_file(&stderr_path(fake))?);
    Ok(command)
}

fn spawn(fake: &InstalledFake, own_process_group: bool) -> Result<ChildGuard> {
    let mut command = fake_command(fake)?;
    if own_process_group {
        command.process_group(0);
    }

    Ok(ChildGuard::spawn(&mut command)?)
}

fn stderr_path(fake: &InstalledFake) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("{}.stderr", fake.executable()))
}

/// Waits for the fake's `started` event and returns whether its lifeline is armed.
fn wait_for_start(fake: &InstalledFake, child: &mut ChildGuard) -> Result<bool> {
    child
        .wait_for_event(fake, |event| match event {
            EventKind::Started { lifeline_armed, .. } => Some(*lifeline_armed),
            _ => None,
        })
        .with_context(|| diagnostics(fake, child))
}

fn diagnostics(fake: &InstalledFake, child: &mut ChildGuard) -> String {
    let stderr = state::fs::read_to_string(&stderr_path(fake)).unwrap_or_default();
    format!(
        "fake {} failed to start; exit status {:?}; events {:?}; stderr:\n{stderr}",
        fake.executable(),
        child.0.try_wait(),
        fake.events()
    )
}

fn event_kinds(fake: &InstalledFake) -> Result<Vec<EventKind>> {
    Ok(fake.events()?.into_iter().map(|event| event.kind).collect())
}
