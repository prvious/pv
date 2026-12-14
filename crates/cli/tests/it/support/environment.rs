use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use cli::{Answer, Environment, Prompt, Terminals};
use resources::{ResourceHttpClient, TargetPlatform, testing::ScriptedClient};
use state::{
    Database, ManagedResourceTrackRecord, PvPaths, RuntimeLifecycleLock, StateError,
    testing::test_home,
};

use super::prompts::{ScriptedPrompts, Step};
use super::resource_cli::resource_records;
use super::{RunOutput, run_pv};

#[derive(Debug, Default)]
pub(crate) struct TestEnvironment {
    home: Utf8PathBuf,
    pub(crate) client: ScriptedClient,
    pub(crate) resource_target: Option<TargetPlatform>,
    exec_calls: RefCell<Vec<ExecCall>>,
    current_dir: RefCell<PathBuf>,
    opened_urls: RefCell<Vec<String>>,
    interactive: bool,
    stderr_width: Option<usize>,
    vars: BTreeMap<String, OsString>,
    pub(crate) prompts: ScriptedPrompts,
    pub(crate) terminal_width: Cell<Option<usize>>,
}

pub(crate) fn cli_home() -> io::Result<(Utf8TempDir, PvPaths, TestEnvironment)> {
    let (directory, paths) = test_home()?;
    let environment = TestEnvironment::at(paths.home());
    Ok((directory, paths, environment))
}

impl TestEnvironment {
    pub(crate) fn at(path: &Utf8Path) -> Self {
        Self::new(path, path)
    }

    pub(crate) fn new(home: &Utf8Path, current_dir: &Utf8Path) -> Self {
        Self {
            home: home.to_owned(),
            current_dir: RefCell::new(current_dir.as_std_path().to_owned()),
            ..Self::default()
        }
    }

    pub(crate) fn offline(home: &Utf8Path, current_dir: &Utf8Path) -> Self {
        Self::for_resources(home, current_dir, ScriptedClient::default())
    }

    pub(crate) fn for_resources(
        home: &Utf8Path,
        current_dir: &Utf8Path,
        client: ScriptedClient,
    ) -> Self {
        Self {
            client,
            resource_target: Some(TargetPlatform::DarwinArm64),
            ..Self::new(home, current_dir)
        }
    }

    pub(crate) fn set_current_dir(&self, path: &Utf8Path) {
        self.current_dir.replace(path.as_std_path().to_owned());
    }

    pub(crate) fn on_terminal(self, width: usize) -> Self {
        self.terminal_width.set(Some(width));
        self
    }

    pub(crate) fn with_stderr(mut self, width: usize) -> Self {
        self.stderr_width = Some(width);
        self
    }

    pub(crate) fn with_var(mut self, key: &str, value: impl Into<OsString>) -> Self {
        self.vars.insert(key.to_owned(), value.into());
        self
    }

    /// Prompts use stdin and stderr. Stdout can still be piped.
    pub(crate) fn interactive(mut self, steps: impl IntoIterator<Item = Step>) -> Self {
        self.interactive = true;
        self.prompts = ScriptedPrompts::new(steps);
        self
    }

    pub(crate) fn opened_urls(&self) -> Vec<String> {
        self.opened_urls.borrow().clone()
    }

    pub(crate) fn run_resource(
        &self,
        args: &[&str],
        root: &Utf8Path,
    ) -> anyhow::Result<(RunOutput, Vec<ManagedResourceTrackRecord>, usize, usize)> {
        let output = run_pv(args, self)?;
        let database = Database::open(&PvPaths::for_home(&self.home))?;
        Ok((
            output,
            resource_records(&database, root)?,
            self.client.text_request_count(),
            self.client.byte_request_count(),
        ))
    }

    pub(crate) fn assert_offline(&self) {
        assert_eq!(self.client.text_request_count(), 0);
        assert_eq!(self.client.byte_request_count(), 0);
    }

    pub(crate) fn exec_calls(&self) -> Vec<ExecCall> {
        self.exec_calls.borrow().clone()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExecCall {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
}

fn exec_env_snapshot(env: &[(OsString, OsString)]) -> Vec<(String, String)> {
    env.iter()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

impl Environment for TestEnvironment {
    fn var_os(&self, key: &str) -> Option<OsString> {
        self.vars.get(key).cloned()
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone().into_std_path_buf())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        // Resource commands must hold the initialization lock while resolving the project.
        if cfg!(target_os = "macos") && self.resource_target.is_some() {
            let paths = PvPaths::for_home(&self.home);
            if !matches!(
                RuntimeLifecycleLock::acquire_exclusive(&paths),
                Err(StateError::CoordinationLockHeld { .. })
            ) {
                return Err(io::Error::other(
                    "initialization must hold lifecycle admission",
                ));
            }
        }
        Ok(self.current_dir.borrow().clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/bin/pv"))
    }

    fn terminals(&self) -> Terminals {
        let stdout = self.terminal_width.get();
        Terminals {
            stdin: self.interactive,
            stdout: stdout.is_some(),
            stderr: self.interactive || self.stderr_width.is_some(),
            width: stdout.or(self.stderr_width),
        }
    }

    fn prompt(&self, prompt: &Prompt<'_>) -> io::Result<Answer> {
        self.prompts.ask(prompt)
    }

    fn exec(
        &self,
        program: &Path,
        args: &[String],
        env: &[(OsString, OsString)],
    ) -> io::Result<ExitCode> {
        if cfg!(target_os = "macos") {
            // PHP must not inherit the initialization lock for its lifetime.
            let paths = PvPaths::for_home(&self.home);
            let _exclusive =
                RuntimeLifecycleLock::acquire_exclusive(&paths).map_err(io::Error::other)?;
        }
        self.exec_calls.borrow_mut().push(ExecCall {
            program: program.to_path_buf(),
            args: args.to_vec(),
            env: exec_env_snapshot(env),
        });

        Ok(ExitCode::SUCCESS)
    }

    fn privileged_helper_status(&self) -> platform::Result<platform::PrivilegedHelperStatus> {
        Ok(platform::PrivilegedHelperStatus {
            version: platform::PRIVILEGED_HELPER_VERSION.to_owned(),
            protocol_version: platform::HELPER_PROTOCOL_VERSION,
            owner_uid: 501,
        })
    }

    fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
        self.resource_target.map(|_| &self.client as _)
    }

    fn target_platform(&self) -> resources::Result<TargetPlatform> {
        self.resource_target
            .map_or_else(TargetPlatform::current, Ok)
    }

    fn open_url(&self, url: &str) -> io::Result<()> {
        self.opened_urls.borrow_mut().push(url.to_string());
        Ok(())
    }
}
