use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{NamedUtf8TempFile, Utf8TempDir};
use platform::GeneratedLocalCa;
use platform::clock::{self, real};
use state::PvPaths;
use state::testing::test_home;

use crate::events::{Event, EventKind, read_records};
use crate::{
    BUILD_ID, FakeSettings, Lifeline, Persona, Scenario, ScenarioFile, events_path, lifeline,
    scenario_path,
};

/// Atomically publish an owner-only file in a disposable test home. A fake and a
/// test can read each other's updates, but neither needs them after a power loss.
pub fn write_fixture(path: &Utf8Path, content: &str) -> Result<()> {
    let parent = path.parent().context("fixture path needs a parent")?;
    state::fs::ensure_user_dir(parent)?;
    let mut file = NamedUtf8TempFile::new_in(parent)?;
    file.write_all(content.as_bytes())?;
    file.persist(path)
        .with_context(|| format!("publishing {path}"))?;
    Ok(())
}

pub fn acme_project(config: &str) -> Result<(Utf8TempDir, PvPaths, Utf8PathBuf)> {
    let (directory, paths) = test_home()?;
    let project = directory.path().join("acme");
    write_fixture(&project.join("pv.yml"), config)?;
    Ok((directory, paths, project))
}

/// A minimal Laravel project with Vite and managed resource environment keys.
pub fn laravel_project(parent: &Utf8Path, name: &str) -> Result<Utf8PathBuf> {
    let project = parent.join(name);
    for (file, content) in [
        ("artisan", ""),
        ("bootstrap/app.php", "<?php\n"),
        ("config/app.php", "<?php\n"),
        ("public/index.php", "<?php\n"),
        (
            "composer.json",
            r#"{"require":{"php":"^8.4","laravel/framework":"^12.0"}}"#,
        ),
        (
            "package.json",
            r#"{"devDependencies":{"vite":"^7.0.0","laravel-vite-plugin":"^2.0.0"}}"#,
        ),
        (
            ".env.example",
            r#"APP_URL=http://localhost
DB_CONNECTION=mysql
REDIS_HOST=127.0.0.1
CACHE_STORE=redis
MAIL_MAILER=smtp
AWS_ACCESS_KEY_ID=
AWS_SECRET_ACCESS_KEY=
"#,
        ),
    ] {
        write_fixture(&project.join(file), content)?;
    }
    Ok(project)
}

/// Mirror `git worktree add`, with references in both the checkout and the common Git directory.
pub fn register_worktree(repo: &Utf8Path, entry: &str, checkout: &Utf8Path) -> Result<Utf8PathBuf> {
    let directory = repo.join(".git/worktrees").join(entry);
    write_fixture(&directory.join("gitdir"), &format!("{checkout}/.git\n"))?;
    write_fixture(&directory.join("commondir"), "../..\n")?;
    write_fixture(&checkout.join(".git"), &format!("gitdir: {directory}\n"))?;
    Ok(directory)
}

/// Provide the Gateway a local CA without installing trust on the host.
pub fn seed_local_ca(paths: &PvPaths) -> Result<GeneratedLocalCa> {
    let ca = platform::generate_local_ca()?;
    write_fixture(&paths.ca_certificate(), &ca.certificate_pem)?;
    write_fixture(&paths.ca_private_key(), &ca.private_key_pem)?;
    Ok(ca)
}

/// The published manifest for tests that opt into installing real resources.
#[expect(
    clippy::disallowed_methods,
    reason = "real-artifact tests require an explicit opt-in and a manifest URL"
)]
pub fn real_artifact_manifest_url() -> Result<Option<String>> {
    if std::env::var("PV_E2E_REAL_ARTIFACTS").as_deref() != Ok("1") {
        return Ok(None);
    }
    std::env::var("PV_E2E_ARTIFACT_MANIFEST_URL")
        .context("PV_E2E_ARTIFACT_MANIFEST_URL is required")
        .map(Some)
}

/// A fake installed at a runtime's executable path.
#[derive(Clone, Debug)]
pub struct InstalledFake {
    executable: Utf8PathBuf,
}

impl InstalledFake {
    pub fn executable(&self) -> &Utf8Path {
        &self.executable
    }

    /// Events the fake has recorded so far; empty until it first runs.
    pub fn events(&self) -> Result<Vec<Event>> {
        read_records(&events_path(&self.executable))
    }

    pub async fn wait_for_event<T>(
        &self,
        timeout: Duration,
        select: impl Fn(&Event) -> Option<T>,
    ) -> Result<T> {
        let deadline = real::now() + timeout;
        loop {
            let events = self.events()?;
            if let Some(value) = events.iter().find_map(&select) {
                return Ok(value);
            }
            if real::now() >= deadline {
                bail!(
                    "fake {} never recorded the expected event: {events:?}",
                    self.executable
                );
            }
            clock::poll(Duration::from_millis(10)).await;
        }
    }

    pub async fn wait_for_start(&self) -> Result<u32> {
        self.wait_for_event(Duration::from_secs(10), |event| {
            matches!(event.kind, EventKind::Started { .. }).then_some(event.pid)
        })
        .await
    }

    pub async fn wait_for_signal(&self, expected: &str) -> Result<()> {
        self.wait_for_event(Duration::from_secs(10), |event| {
            matches!(&event.kind, EventKind::Signal { signal } if signal == expected).then_some(())
        })
        .await
    }

    pub async fn wait_for_hold(&self, gate: &Utf8Path) -> Result<u32> {
        self.wait_for_event(Duration::from_secs(60), |event| {
            matches!(&event.kind, EventKind::Held { until } if until == gate).then_some(event.pid)
        })
        .await
    }
}

/// Installs the daemon's `pv-fake` example at `executable`, tied to this test process's lifeline.
pub fn install(executable: &Utf8Path, persona: Persona) -> Result<InstalledFake> {
    install_with_settings(executable, persona, FakeSettings::default())
}

/// Installs like [`install`], with behavior chosen by `settings`.
pub fn install_with_settings(
    executable: &Utf8Path,
    persona: Persona,
    settings: FakeSettings,
) -> Result<InstalledFake> {
    lifeline::shared()?.install(executable, persona, settings)
}

impl Lifeline {
    pub fn install(
        &self,
        executable: &Utf8Path,
        persona: Persona,
        settings: FakeSettings,
    ) -> Result<InstalledFake> {
        let scenario = Scenario {
            persona,
            lifeline_fd: Some(self.read.as_raw_fd()),
            settings,
        };
        install_with(&binary()?, executable, &scenario)
    }
}

/// Installs `binary` at `executable` and writes `scenario` next to it. An `executable` inside a PV
/// home gets that home's test monitor too (see [`install_monitor`]): PV starts every runtime
/// through one.
pub fn install_with(
    binary: &Utf8Path,
    executable: &Utf8Path,
    scenario: &Scenario,
) -> Result<InstalledFake> {
    if let Some(parent) = executable.parent() {
        state::fs::ensure_user_dir(parent)?;
    }
    if let Some(home) = executable
        .ancestors()
        .find(|ancestor| ancestor.file_name() == Some(".pv"))
        .and_then(Utf8Path::parent)
    {
        install_monitor(&PvPaths::for_home(home))?;
    }
    // Artifact validation rejects symlinks. A copy is a regular file at the launch path, so it
    // also passes the supervisor's executable identity check. Hard-linked fakes died with SIGKILL
    // at launch on macOS in about half of parallel `pv-fake` suite runs, apparently during
    // Gatekeeper scans of the shared inode. Each copy has its own inode.
    state::fs::copy_file_atomically(binary, executable)?;
    let scenario_file = ScenarioFile {
        build_id: BUILD_ID.to_owned(),
        scenario,
    };
    write_fixture(
        &scenario_path(executable),
        &serde_json::to_string_pretty(&scenario_file)?,
    )?;

    Ok(InstalledFake {
        executable: executable.to_owned(),
    })
}

/// The daemon's `pv-fake` example, which Cargo builds along with the daemon's tests.
pub fn binary() -> Result<Utf8PathBuf> {
    example_binary("pv-fake")
}

/// The daemon's example `name`, which Cargo builds along with the daemon's tests.
#[expect(
    clippy::disallowed_methods,
    reason = "pv-fake finds the example target next to the running test executable"
)]
pub fn example_binary(name: &str) -> Result<Utf8PathBuf> {
    let test_executable = Utf8PathBuf::try_from(std::env::current_exe()?)?;
    // Examples live in target/<profile>/examples. Test executables run from somewhere below
    // target/<profile>, and how deep changes between Cargo releases.
    for directory in test_executable.ancestors().skip(1) {
        let binary = directory.join("examples").join(name);
        if state::fs::path_is_file(&binary)? {
            return Ok(binary);
        }
    }
    bail!(
        "{name} binary is missing above {test_executable}; `cargo nextest run -p daemon` builds \
         the daemon's examples, `cargo test --lib` does not"
    );
}

/// The inheritable read end of this test process's lifeline, for processes a test starts
/// outside a fake, such as a runtime monitor.
pub fn lifeline_fd() -> Result<i32> {
    Ok(lifeline::shared()?.read.as_raw_fd())
}

/// Puts the daemon's `pv-monitor` example where PV starts runtime monitors from,
/// `paths.active_pv_binary()`, and gives every monitor this test process's lifeline, so a test
/// that dies leaves no runtime running. Calling it again changes nothing.
pub fn install_monitor(paths: &PvPaths) -> Result<()> {
    let binary = example_binary("pv-monitor")?;
    let active = paths.active_pv_binary();
    if let Some(parent) = active.parent() {
        state::fs::ensure_user_dir(parent)?;
    }
    // A symlink, so the example's first exec is the only one Gatekeeper scans.
    let temporary = active.with_file_name(format!(".pv-monitor-{}.tmp", std::process::id()));
    state::fs::remove_file_if_exists(&temporary)?;
    symlink(&binary, &temporary)?;
    state::fs::rename(&temporary, &active)?;
    // A test that set its own hooks keeps them.
    let hooks_path = paths.home().join("pv-monitor-hooks.json");
    if !hooks_path.exists() {
        let hooks = serde_json::json!({ "lifeline_fd": lifeline_fd()? });
        write_fixture(&hooks_path, &hooks.to_string())?;
    }

    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "test monitors run the pv-monitor example through PV's active binary path"
)]
fn symlink(target: &Utf8Path, link: &Utf8Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)?;

    Ok(())
}
