use std::cell::{Cell, RefCell};
use std::io;
use std::path::PathBuf;

use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use cli::{Answer, Environment, Prompt};
use state::{PvPaths, testing::test_home};

use super::prompts::{ScriptedPrompts, Step};

#[derive(Debug, Default)]
pub(crate) struct TestEnvironment {
    home: PathBuf,
    current_dir: RefCell<PathBuf>,
    opened_urls: RefCell<Vec<String>>,
    interactive: bool,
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
            home: home.as_std_path().to_owned(),
            current_dir: RefCell::new(current_dir.as_std_path().to_owned()),
            ..Self::default()
        }
    }

    pub(crate) fn set_current_dir(&self, path: &Utf8Path) {
        self.current_dir.replace(path.as_std_path().to_owned());
    }

    pub(crate) fn on_terminal(self, width: usize) -> Self {
        self.terminal_width.set(Some(width));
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
}

impl Environment for TestEnvironment {
    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.current_dir.borrow().clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/bin/pv"))
    }

    fn stdout_is_terminal(&self) -> bool {
        self.terminal_width.get().is_some()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.terminal_width.get()
    }

    fn stdin_is_terminal(&self) -> bool {
        self.interactive
    }

    fn stderr_is_terminal(&self) -> bool {
        self.interactive
    }

    fn prompt(&self, prompt: &Prompt<'_>) -> io::Result<Answer> {
        self.prompts.ask(prompt)
    }

    fn open_url(&self, url: &str) -> io::Result<()> {
        self.opened_urls.borrow_mut().push(url.to_string());
        Ok(())
    }
}
