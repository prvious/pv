use std::collections::BTreeSet;
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::process::ExitCode;
use std::sync::mpsc;

use camino::{Utf8Path, Utf8PathBuf};
use notify::event::Flag;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use resources::{ArtifactManifestCache, ResourceName, TrackSelector};
use state::{Database, PvPaths, StateError};

use crate::args::LogsArgs;
use crate::environment::Environment;
use crate::error::{CliError, ExecuteError};
use crate::output::{Output, Streams, Tone};

const MAX_LINE_COUNT: usize = 5000;

pub(crate) fn run(
    args: LogsArgs,
    environment: &impl Environment,
    streams: &mut Streams<'_>,
) -> Result<ExitCode, ExecuteError> {
    let line_count = line_count(args.lines)?;
    let paths = pv_paths(environment)?;
    let selection = select_sources(&args, &paths)?;
    let color_enabled = streams.out.surface().color();

    write_initial_tail(
        &selection.sources,
        line_count,
        &selection.empty_message,
        color_enabled,
        &mut streams.out,
    )?;

    if args.follow {
        follow_sources(&selection.sources, color_enabled, streams.out.writer())?;
    }

    Ok(ExitCode::SUCCESS)
}

fn line_count(lines: i64) -> Result<usize, ExecuteError> {
    if lines < 0 {
        return Err(CliError::InvalidLogLineCount.into());
    }

    let lines = match usize::try_from(lines) {
        Ok(lines) => lines,
        Err(_) => MAX_LINE_COUNT,
    };

    Ok(lines.min(MAX_LINE_COUNT))
}

#[derive(Clone, Debug)]
struct LogSelection {
    sources: Vec<LogSource>,
    empty_message: String,
}

#[derive(Clone, Debug)]
struct LogSource {
    label: String,
    active_path: Utf8PathBuf,
}

fn select_sources(args: &LogsArgs, paths: &PvPaths) -> Result<LogSelection, ExecuteError> {
    if args.all {
        let mut sources = default_sources(paths);
        sources.extend(gateway_sources(paths));
        sources.extend(installed_worker_sources(paths)?);
        sources.extend(installed_resource_sources(paths)?);

        return Ok(LogSelection {
            sources,
            empty_message: "No PV log files found".to_string(),
        });
    }

    if args.gateway {
        return Ok(LogSelection {
            sources: gateway_sources(paths),
            empty_message: "No log files found for gateway".to_string(),
        });
    }

    if let Some(worker) = &args.worker {
        let worker = resolve_worker_track(paths, worker)?;

        return Ok(LogSelection {
            sources: vec![LogSource {
                label: format!("worker:{worker}"),
                active_path: paths.worker_log(&worker),
            }],
            empty_message: format!("No logs exist for PHP worker track {worker}"),
        });
    }

    if let Some(resource) = &args.resource {
        let descriptor = resources::registry::resolve(resource)?;
        let resource_name = descriptor.name();
        let track = resolve_resource_track(paths, resource_name, args.track.as_deref())?;

        return Ok(LogSelection {
            sources: vec![LogSource {
                label: format!("{resource_name}:{track}"),
                active_path: paths.resource_log(resource_name, &track),
            }],
            empty_message: format!("No logs exist for {resource_name} track {track}"),
        });
    }

    Ok(LogSelection {
        sources: default_sources(paths),
        empty_message: "No PV daemon logs found".to_string(),
    })
}

fn default_sources(paths: &PvPaths) -> Vec<LogSource> {
    let registration = if cfg!(target_os = "linux") {
        "systemd"
    } else {
        "launchd"
    };
    vec![
        LogSource {
            label: "daemon".to_string(),
            active_path: paths.daemon_log(),
        },
        LogSource {
            label: format!("{registration}:stdout"),
            active_path: paths.daemon_registration_stdout_log(),
        },
        LogSource {
            label: format!("{registration}:stderr"),
            active_path: paths.daemon_registration_stderr_log(),
        },
    ]
}

fn gateway_sources(paths: &PvPaths) -> Vec<LogSource> {
    let access = paths.gateway_access_log();
    let error = paths.gateway_error_log();
    let supervisor = paths.gateway_supervisor_log();

    if state::fs::path_exists(&access)
        || state::fs::path_exists(&error)
        || state::fs::path_exists(&supervisor)
    {
        return vec![
            LogSource {
                label: "gateway:access".to_string(),
                active_path: access,
            },
            LogSource {
                label: "gateway:error".to_string(),
                active_path: error,
            },
            LogSource {
                label: "gateway:supervisor".to_string(),
                active_path: supervisor,
            },
        ];
    }

    vec![LogSource {
        label: "gateway".to_string(),
        active_path: paths.gateway_log(),
    }]
}

fn installed_worker_sources(paths: &PvPaths) -> Result<Vec<LogSource>, ExecuteError> {
    let Some(database) = Database::open_read_only(paths)? else {
        return Ok(Vec::new());
    };
    let mut tracks = BTreeSet::new();

    for state in database.runtime_observed_states()? {
        match state.subject {
            state::RuntimeSubject::PhpWorker { php_track } => {
                tracks.insert(php_track);
            }
            state::RuntimeSubject::PhpRuntimeWorker { php_runtime_key } => {
                tracks.insert(php_runtime_key);
            }
            state::RuntimeSubject::Gateway | state::RuntimeSubject::Resource { .. } => {}
        }
    }

    Ok(tracks
        .into_iter()
        .map(|track| LogSource {
            label: format!("worker:{track}"),
            active_path: paths.worker_log(&track),
        })
        .collect())
}

fn installed_resource_sources(paths: &PvPaths) -> Result<Vec<LogSource>, ExecuteError> {
    let Some(database) = Database::open_read_only(paths)? else {
        return Ok(Vec::new());
    };

    Ok(database
        .managed_resource_tracks()?
        .into_iter()
        .map(|track| LogSource {
            label: format!("{}:{}", track.resource_name, track.track),
            active_path: paths.resource_log(&track.resource_name, &track.track),
        })
        .collect())
}

fn resolve_resource_track(
    paths: &PvPaths,
    resource_name: &str,
    requested_track: Option<&str>,
) -> Result<String, ExecuteError> {
    if let Some(track) = requested_track {
        if TrackSelector::is_reserved_alias(track) {
            let resource = ResourceName::new(resource_name)?;
            let manifest = ArtifactManifestCache::new(paths.downloads()).load_cached()?;
            let track = manifest.resolve_track(&resource, TrackSelector::Latest)?;

            return Ok(track.as_str().to_string());
        }

        return Ok(track.to_string());
    }

    let Some(database) = Database::open_read_only(paths)? else {
        return Err(CliError::MissingLogResourceTrack {
            resource: resource_name.to_string(),
        }
        .into());
    };
    let tracks = database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|track| track.resource_name == resource_name)
        .map(|track| track.track)
        .collect::<Vec<_>>();

    match tracks.as_slice() {
        [track] => Ok(track.clone()),
        [] => Err(CliError::MissingLogResourceTrack {
            resource: resource_name.to_string(),
        }
        .into()),
        tracks => Err(CliError::AmbiguousLogResourceTrack {
            resource: resource_name.to_string(),
            tracks: tracks.join(", "),
        }
        .into()),
    }
}

fn resolve_worker_track(paths: &PvPaths, worker: &str) -> Result<String, ExecuteError> {
    if !TrackSelector::is_reserved_alias(worker) {
        return Ok(worker.to_string());
    }

    let php = ResourceName::new("php")?;
    let manifest = ArtifactManifestCache::new(paths.downloads()).load_cached()?;
    let track = manifest.resolve_track(&php, TrackSelector::Latest)?;

    Ok(track.as_str().to_string())
}

fn write_initial_tail(
    sources: &[LogSource],
    line_count: usize,
    empty_message: &str,
    color_enabled: bool,
    output: &mut Output<'_>,
) -> Result<(), ExecuteError> {
    let tails = sources
        .iter()
        .map(|source| source_tail(source, line_count))
        .collect::<Result<Vec<_>, _>>()?;
    let available_count = tails.iter().filter(|tail| tail.available).count();

    if available_count == 0 {
        output.note(empty_message)?;
        if output.surface().decorated()
            && matches!(
                empty_message,
                "No PV log files found" | "No PV daemon logs found"
            )
        {
            output.hint("start", "pv setup")?;
        }
        return Ok(());
    }

    let prefixed = sources.len() > 1;
    for tail in tails {
        let prefix = log_prefix(&tail.source.label, prefixed, color_enabled);
        for line in tail.lines {
            writeln!(output.writer(), "{prefix}{line}")?;
        }
    }

    Ok(())
}

#[derive(Debug)]
struct SourceTail<'source> {
    source: &'source LogSource,
    available: bool,
    lines: Vec<String>,
}

fn source_tail(source: &LogSource, line_count: usize) -> Result<SourceTail<'_>, ExecuteError> {
    let paths = log_paths_for_initial_tail(&source.active_path)?;
    let available = !paths.is_empty();
    let mut lines = Vec::new();

    if line_count == 0 {
        return Ok(SourceTail {
            source,
            available,
            lines,
        });
    }

    for path in paths {
        lines.extend(read_log_lines(&path)?);
    }

    if lines.len() > line_count {
        lines = lines.split_off(lines.len() - line_count);
    }

    Ok(SourceTail {
        source,
        available,
        lines,
    })
}

fn log_paths_for_initial_tail(active_path: &Utf8Path) -> Result<Vec<Utf8PathBuf>, ExecuteError> {
    let mut paths = rotated_log_paths(active_path)?;

    if state::fs::path_exists(active_path) {
        paths.push(active_path.to_path_buf());
    }

    Ok(paths)
}

fn rotated_log_paths(active_path: &Utf8Path) -> Result<Vec<Utf8PathBuf>, ExecuteError> {
    let Some(parent) = active_path.parent() else {
        return Ok(Vec::new());
    };
    let Some(file_name) = active_path.file_name() else {
        return Ok(Vec::new());
    };
    let rotated_prefix = format!("{file_name}.");
    let plain_rotated_prefix = file_name
        .strip_suffix(".log")
        .map(|stem| format!("{stem}-"));
    let mut paths = state::fs::read_dir_paths(parent)?
        .into_iter()
        .filter(|path| {
            path.file_name()
                .map(|candidate| {
                    candidate.starts_with(&rotated_prefix)
                        || plain_rotated_prefix.as_deref().is_some_and(|prefix| {
                            candidate.starts_with(prefix) && candidate.ends_with(".log")
                        })
                })
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();

    paths.sort();

    Ok(paths)
}

fn read_log_lines(path: &Utf8Path) -> Result<Vec<String>, ExecuteError> {
    match state::fs::read_to_string(path) {
        Ok(content) => Ok(content.lines().map(ToOwned::to_owned).collect()),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(Vec::new())
        }
        Err(error) => Err(error.into()),
    }
}

/// The source prefix PV adds before each stored log line when streams are
/// combined; empty for a single stream. Only this prefix may be colored: the
/// stored body is always written unchanged after it.
fn log_prefix(label: &str, prefixed: bool, color_enabled: bool) -> String {
    if !prefixed {
        return String::new();
    }

    format!(
        "{}{}",
        source_tone(label).paint(label, color_enabled),
        Tone::Dim.paint(" | ", color_enabled)
    )
}

fn source_tone(label: &str) -> Tone {
    if label.starts_with("daemon") {
        Tone::Value
    } else if label.starts_with("launchd") || label.starts_with("systemd") {
        Tone::Accent
    } else if label.starts_with("gateway") {
        Tone::Strong
    } else {
        Tone::Success
    }
}

fn follow_sources(
    sources: &[LogSource],
    color_enabled: bool,
    stdout: &mut dyn Write,
) -> Result<(), ExecuteError> {
    follow_sources_until(sources, color_enabled, stdout, None)
}

/// Prints the lines appended to each source's active log, as file events report them, until
/// `max_lines` have been printed or forever.
fn follow_sources_until(
    sources: &[LogSource],
    color_enabled: bool,
    stdout: &mut dyn Write,
    max_lines: Option<usize>,
) -> Result<(), ExecuteError> {
    let (sender, events) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(sender)?;
    let prefixed = sources.len() > 1;
    let mut logs = Vec::new();
    let mut directories = BTreeSet::new();

    for source in sources {
        let log = FollowedLog::new(source, log_prefix(&source.label, prefixed, color_enabled))?;
        if let Some(directory) = log.path.parent() {
            directories.insert(directory.to_path_buf());
        }
        logs.push(log);
    }
    // Watching the directory follows a log that doesn't exist yet.
    for directory in directories {
        watcher.watch(directory.as_std_path(), RecursiveMode::NonRecursive)?;
    }

    let mut emitted_lines = 0usize;
    // Lines written while the watch started have no event, so every log is read once first.
    let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
    for event in std::iter::once(Ok(rescan)).chain(events) {
        let event = event?;
        // Reading a log doesn't change it, and this loop reads them.
        if matches!(event.kind, EventKind::Access(_)) {
            continue;
        }
        for log in &mut logs {
            if !event.need_rescan()
                && !event
                    .paths
                    .iter()
                    .any(|path| path == log.path.as_std_path())
            {
                continue;
            }
            for line in log.read_new_lines()? {
                stdout.write_all(log.prefix.as_bytes())?;
                stdout.write_all(&line)?;
                stdout.flush()?;
                emitted_lines += 1;
                if max_lines.is_some_and(|max_lines| emitted_lines >= max_lines) {
                    return Ok(());
                }
            }
        }
    }

    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "following rotation requires retaining the active log's open handle"
)]
struct FollowedLog {
    /// The active log in its canonical directory, as file events name it.
    path: Utf8PathBuf,
    prefix: String,
    file: Option<std::fs::File>,
    offset: u64,
    /// The start of a line whose end hasn't been written yet.
    partial: Vec<u8>,
}

impl FollowedLog {
    /// Follows `source` from its current end.
    fn new(source: &LogSource, prefix: String) -> Result<Self, ExecuteError> {
        let (Some(directory), Some(file_name)) =
            (source.active_path.parent(), source.active_path.file_name())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("log path {} has no file name", source.active_path),
            )
            .into());
        };
        let path = state::fs::canonicalize(directory)?.join(file_name);
        let file = state::fs::open_read_file(&path)?;
        let offset = match &file {
            Some(file) => file.metadata()?.len(),
            None => 0,
        };

        Ok(Self {
            path,
            prefix,
            file,
            offset,
            partial: Vec::new(),
        })
    }

    /// Drains complete lines from the open log before switching to its replacement.
    fn read_new_lines(&mut self) -> Result<Vec<Vec<u8>>, ExecuteError> {
        #[cfg(unix)]
        if let Some(file) = &self.file {
            let metadata = file.metadata()?;
            if state::fs::file_identity(&self.path)?
                .is_none_or(|identity| identity == (metadata.dev(), metadata.ino()))
            {
                return self.read_open_file();
            }
            let Some(replacement) = state::fs::open_read_file(&self.path)? else {
                return self.read_open_file();
            };
            let mut lines = self.read_open_file()?;
            self.file = Some(replacement);
            self.offset = 0;
            self.partial.clear();
            lines.extend(self.read_open_file()?);
            return Ok(lines);
        }

        self.file = state::fs::open_read_file(&self.path)?;
        self.read_open_file()
    }

    /// Returns complete lines with their newlines as stored. Service monitors truncate in place.
    fn read_open_file(&mut self) -> Result<Vec<Vec<u8>>, ExecuteError> {
        let length = match &self.file {
            Some(file) => file.metadata()?.len(),
            None => 0,
        };
        if length < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        let Some(file) = &mut self.file else {
            return Ok(Vec::new());
        };
        file.seek(SeekFrom::Start(self.offset))?;
        let read = file.read_to_end(&mut self.partial)?;
        self.offset += u64::try_from(read).map_err(io::Error::other)?;
        let Some(end) = self.partial.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(Vec::new());
        };
        let complete = self.partial.drain(..=end).collect::<Vec<_>>();

        Ok(complete
            .split_inclusive(|byte| *byte == b'\n')
            .map(<[u8]>::to_vec)
            .collect())
    }
}

fn pv_paths(environment: &impl Environment) -> Result<PvPaths, ExecuteError> {
    let home = environment.home_dir().ok_or(StateError::MissingHome)?;
    let home = Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

    Ok(PvPaths::for_home(home))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use camino_tempfile::tempdir;
    use insta::assert_snapshot;
    use platform::clock::real;

    use super::*;

    /// How long a writer waits for the follower to catch up: to record where each log ends, or to
    /// read what was written so far. Nothing signals that moment, so this is a real wait.
    const FOLLOWER_START: Duration = Duration::from_millis(250);

    const BODIES: [&str; 4] = [
        "error: upstream worker:8.3 refused for legacy-shop.test",
        r#"{"level":"fatal","msg":"allowed memory size exhausted"}"#,
        "\u{1b}[31mnot PV color\u{1b}[0m [Warning] debug trace",
        "plain line",
    ];

    fn render(prefixed: bool, color: bool) -> String {
        let prefix = log_prefix("gateway:error", prefixed, color);
        BODIES
            .iter()
            .map(|body| format!("{prefix}{body}"))
            .collect::<Vec<_>>()
            .join("\n")
            .replace('\u{1b}', "␛")
    }

    #[test]
    fn log_bodies_are_emitted_unchanged_even_with_color() {
        assert_eq!(log_prefix("daemon", false, true), "");
        assert_snapshot!(render(false, true), @r#"
        error: upstream worker:8.3 refused for legacy-shop.test
        {"level":"fatal","msg":"allowed memory size exhausted"}
        ␛[31mnot PV color␛[0m [Warning] debug trace
        plain line
        "#);
        assert_snapshot!(render(true, true), @r#"
        ␛[1mgateway:error␛[0m␛[2m | ␛[0merror: upstream worker:8.3 refused for legacy-shop.test
        ␛[1mgateway:error␛[0m␛[2m | ␛[0m{"level":"fatal","msg":"allowed memory size exhausted"}
        ␛[1mgateway:error␛[0m␛[2m | ␛[0m␛[31mnot PV color␛[0m [Warning] debug trace
        ␛[1mgateway:error␛[0m␛[2m | ␛[0mplain line
        "#);
        assert_snapshot!(render(true, false), @r#"
        gateway:error | error: upstream worker:8.3 refused for legacy-shop.test
        gateway:error | {"level":"fatal","msg":"allowed memory size exhausted"}
        gateway:error | ␛[31mnot PV color␛[0m [Warning] debug trace
        gateway:error | plain line
        "#);
    }

    #[test]
    fn follow_sources_multiplexes_active_files() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let daemon_log = tempdir.path().join("daemon.log");
        let gateway_log = tempdir.path().join("gateway.log");
        write_test_file(&daemon_log, "before follow\n")?;
        write_test_file(&gateway_log, "")?;
        let sources = vec![
            LogSource {
                label: "daemon".to_string(),
                active_path: daemon_log.clone(),
            },
            LogSource {
                label: "gateway".to_string(),
                active_path: gateway_log.clone(),
            },
        ];
        let mut stdout = Vec::new();

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                real::sleep_blocking(FOLLOWER_START);
                append_test_file(&daemon_log, "daemon follow\n")?;
                append_test_file(&gateway_log, "gateway follow\n")
            });
            follow_sources_until(&sources, false, &mut stdout, Some(2))?;
            writer
                .join()
                .map_err(|_panic| anyhow::anyhow!("log writer panicked"))?
        })?;

        let output = String::from_utf8(stdout)?;
        let mut lines = output.lines().collect::<Vec<_>>();
        lines.sort();
        assert_eq!(
            lines,
            vec!["daemon | daemon follow", "gateway | gateway follow"]
        );

        Ok(())
    }

    #[test]
    fn followed_log_resumes_after_a_rotation_truncates_the_log() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let gateway_log = tempdir.path().join("gateway.log");
        write_test_file(&gateway_log, "")?;
        let source = LogSource {
            label: "gateway".to_string(),
            active_path: gateway_log.clone(),
        };
        let mut log = FollowedLog::new(&source, String::new())?;
        append_test_file(&gateway_log, "before rotation\n")?;
        let mut stdout = log.read_new_lines()?.concat();
        // Consume the first line before rotation: filesystem events may coalesce, and a
        // follower cannot recover a line already truncated before it was read.
        truncate_test_file(&gateway_log)?;
        append_test_file(&gateway_log, "after\n")?;
        stdout.extend(log.read_new_lines()?.concat());

        assert_eq!(String::from_utf8(stdout)?, "before rotation\nafter\n");

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn followed_log_drains_the_renamed_file_before_reading_its_replacement() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let daemon_log = tempdir.path().join("daemon.log");
        write_test_file(&daemon_log, "before follow\n")?;
        let source = LogSource {
            label: "daemon".to_string(),
            active_path: daemon_log.clone(),
        };
        let mut log = FollowedLog::new(&source, String::new())?;
        append_test_file(&daemon_log, "last ")?;
        assert!(log.read_new_lines()?.is_empty());

        append_test_file(&daemon_log, "archived line\nunfinished")?;
        state::fs::rename(
            &daemon_log,
            &tempdir.path().join("daemon-20261208-120000-000.log"),
        )?;
        write_test_file(&daemon_log, "first active line\n")?;

        let mut stdout = log.read_new_lines()?.concat();
        append_test_file(&daemon_log, "next active line\n")?;
        stdout.extend(log.read_new_lines()?.concat());
        assert_eq!(
            String::from_utf8(stdout)?,
            "last archived line\nfirst active line\nnext active line\n"
        );

        Ok(())
    }

    #[test]
    fn follow_sources_reads_a_log_created_later_and_holds_partial_lines() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let worker_log = tempdir.path().join("worker.log");
        let sources = vec![LogSource {
            label: "worker:8.4".to_string(),
            active_path: worker_log.clone(),
        }];
        let mut stdout = Vec::new();

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                real::sleep_blocking(FOLLOWER_START);
                write_test_file(&worker_log, "first line\nsecond ")?;
                real::sleep_blocking(FOLLOWER_START);
                append_test_file(&worker_log, "line\n")
            });
            follow_sources_until(&sources, false, &mut stdout, Some(2))?;
            writer
                .join()
                .map_err(|_panic| anyhow::anyhow!("log writer panicked"))?
        })?;

        assert_eq!(String::from_utf8(stdout)?, "first line\nsecond line\n");

        Ok(())
    }

    #[test]
    fn follow_sources_writes_stored_bytes_unchanged() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let mysql_log = tempdir.path().join("mysql.log");
        write_test_file(&mysql_log, "")?;
        let sources = vec![LogSource {
            label: "mysql:8.4".to_string(),
            active_path: mysql_log.clone(),
        }];
        let mut stdout = Vec::new();

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                real::sleep_blocking(FOLLOWER_START);
                // Not UTF-8, and a Windows line ending.
                append_test_file(&mysql_log, b"caf\xe9\r\n")
            });
            follow_sources_until(&sources, false, &mut stdout, Some(1))?;
            writer
                .join()
                .map_err(|_panic| anyhow::anyhow!("log writer panicked"))?
        })?;

        assert_eq!(stdout, b"caf\xe9\r\n");

        Ok(())
    }

    #[expect(
        clippy::disallowed_types,
        reason = "logs tests truncate fixture logs as rotation does"
    )]
    fn truncate_test_file(path: &Utf8Path) -> anyhow::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(0)?;

        Ok(())
    }

    #[expect(clippy::disallowed_methods, reason = "logs tests create fixture files")]
    fn write_test_file(path: &Utf8Path, contents: &str) -> anyhow::Result<()> {
        std::fs::write(path, contents)?;

        Ok(())
    }

    #[expect(
        clippy::disallowed_types,
        reason = "logs tests append fixture log lines"
    )]
    fn append_test_file(path: &Utf8Path, contents: impl AsRef<[u8]>) -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(contents.as_ref())?;

        Ok(())
    }
}
