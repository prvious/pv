use std::collections::BTreeSet;
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt as _;
use std::process::ExitCode;
use std::sync::mpsc;

use camino::{Utf8Path, Utf8PathBuf};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use resources::TrackSelector;
use state::{Database, PvPaths};

use super::pv_paths;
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
    write_initial_tail(&selection, line_count, &mut streams.out)?;

    if args.follow {
        let color_enabled = streams.out.surface.color;
        let stdout = streams.out.writer();
        let mut follower = LogFollower::start(&selection.sources, color_enabled, stdout)?;
        while follower.write_next(stdout)? {}
    }

    Ok(ExitCode::SUCCESS)
}

fn line_count(lines: i64) -> Result<usize, ExecuteError> {
    if lines < 0 {
        return Err(CliError::InvalidLogLineCount.into());
    }

    Ok(usize::try_from(lines)
        .unwrap_or(MAX_LINE_COUNT)
        .min(MAX_LINE_COUNT))
}

struct LogSelection {
    sources: Vec<LogSource>,
    empty_message: String,
}

struct LogSource {
    label: String,
    active_path: Utf8PathBuf,
}

impl LogSource {
    fn new(label: impl Into<String>, active_path: Utf8PathBuf) -> Self {
        Self {
            label: label.into(),
            active_path,
        }
    }

    fn worker(paths: &PvPaths, track: &str) -> Self {
        Self::new(format!("worker:{track}"), paths.worker_log(track))
    }

    fn resource(paths: &PvPaths, name: &str, track: &str) -> Self {
        Self::new(format!("{name}:{track}"), paths.resource_log(name, track))
    }
}

fn select_sources(args: &LogsArgs, paths: &PvPaths) -> Result<LogSelection, ExecuteError> {
    if args.all {
        let mut sources = default_sources(paths);
        sources.extend(gateway_sources(paths));
        if let Some(database) = Database::open_read_only(paths)? {
            let workers = database
                .runtime_observed_states()?
                .into_iter()
                .filter_map(|state| state.subject.into_worker_key())
                .collect::<BTreeSet<_>>();
            sources.extend(
                workers
                    .into_iter()
                    .map(|track| LogSource::worker(paths, &track)),
            );
            for track in database.managed_resource_tracks()? {
                sources.push(LogSource::resource(
                    paths,
                    &track.resource_name,
                    &track.track,
                ));
            }
        }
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
        let worker = resolve_resource_track(paths, "php", Some(worker))?;

        return Ok(LogSelection {
            sources: vec![LogSource::worker(paths, &worker)],
            empty_message: format!("No logs exist for PHP worker track {worker}"),
        });
    }

    if let Some(resource) = &args.resource {
        let resource_name = resources::registry::resolve(resource)?.name;
        let track = resolve_resource_track(paths, resource_name, args.track.as_deref())?;

        return Ok(LogSelection {
            sources: vec![LogSource::resource(paths, resource_name, &track)],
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
        LogSource::new("daemon", paths.daemon_log()),
        LogSource::new(
            format!("{registration}:stdout"),
            paths.daemon_registration_stdout_log(),
        ),
        LogSource::new(
            format!("{registration}:stderr"),
            paths.daemon_registration_stderr_log(),
        ),
    ]
}

fn gateway_sources(paths: &PvPaths) -> Vec<LogSource> {
    let split = vec![
        LogSource::new("gateway:access", paths.gateway_access_log()),
        LogSource::new("gateway:error", paths.gateway_error_log()),
        LogSource::new("gateway:supervisor", paths.gateway_supervisor_log()),
    ];
    if split
        .iter()
        .any(|source| state::fs::path_exists(&source.active_path))
    {
        split
    } else {
        vec![LogSource::new("gateway", paths.gateway_log())]
    }
}

fn resolve_resource_track(
    paths: &PvPaths,
    resource_name: &str,
    requested_track: Option<&str>,
) -> Result<String, ExecuteError> {
    if let Some(track) = requested_track {
        if TrackSelector::is_reserved_alias(track) {
            return super::cached_default_track(paths, resource_name);
        }

        return Ok(track.to_string());
    }

    let missing_track = || CliError::MissingLogResourceTrack {
        resource: resource_name.to_string(),
    };
    let database = Database::open_read_only(paths)?.ok_or_else(missing_track)?;
    let tracks = database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|track| track.resource_name == resource_name)
        .map(|track| track.track)
        .collect::<Vec<_>>();

    match tracks.as_slice() {
        [track] => Ok(track.clone()),
        [] => Err(missing_track().into()),
        tracks => Err(CliError::AmbiguousLogResourceTrack {
            resource: resource_name.to_string(),
            tracks: tracks.join(", "),
        }
        .into()),
    }
}

fn write_initial_tail(
    selection: &LogSelection,
    line_count: usize,
    output: &mut Output<'_>,
) -> Result<(), ExecuteError> {
    // Read all sources before printing so a later error never leaves a partial report.
    let mut tails = Vec::new();
    for source in &selection.sources {
        let mut paths = rotated_log_paths(&source.active_path)?;
        if state::fs::path_exists(&source.active_path) {
            paths.push(source.active_path.clone());
        }
        if !paths.is_empty() {
            tails.push((&source.label, tail_lines(paths, line_count)?));
        }
    }
    if tails.is_empty() {
        let empty_message = selection.empty_message.as_str();
        output.note(empty_message)?;
        if output.surface.decorated
            && matches!(
                empty_message,
                "No PV log files found" | "No PV daemon logs found"
            )
        {
            output.hint("start", "pv setup")?;
        }
        return Ok(());
    }

    for (label, lines) in tails {
        let prefix = log_prefix(label, selection.sources.len() > 1, output.surface.color);
        for line in lines {
            writeln!(output.writer(), "{prefix}{line}")?;
        }
    }

    Ok(())
}

fn tail_lines(paths: Vec<Utf8PathBuf>, count: usize) -> Result<Vec<String>, ExecuteError> {
    let mut lines = Vec::new();
    if count == 0 {
        return Ok(lines);
    }

    // Read archives oldest first, retaining only the requested tail across files.
    for path in paths {
        let Some(text) = state::fs::read_optional_to_string(&path)? else {
            continue;
        };
        let newest = text.lines().rev().take(count).collect::<Vec<_>>();
        lines.drain(..(lines.len() + newest.len()).saturating_sub(count));
        lines.extend(newest.into_iter().rev().map(str::to_owned));
    }
    Ok(lines)
}

fn rotated_log_paths(active_path: &Utf8Path) -> Result<Vec<Utf8PathBuf>, ExecuteError> {
    let (Some(parent), Some(file_name)) = (active_path.parent(), active_path.file_name()) else {
        return Ok(Vec::new());
    };
    let rotated_prefix = format!("{file_name}.");
    let plain_rotated_prefix = file_name
        .strip_suffix(".log")
        .map(|stem| format!("{stem}-"));
    let mut paths = state::fs::read_dir_paths(parent)?
        .into_iter()
        .filter(|path| {
            path.file_name().is_some_and(|candidate| {
                candidate.starts_with(&rotated_prefix)
                    || plain_rotated_prefix.as_deref().is_some_and(|prefix| {
                        candidate.starts_with(prefix) && candidate.ends_with(".log")
                    })
            })
        })
        .collect::<Vec<_>>();

    paths.sort();

    Ok(paths)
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

struct LogFollower {
    _watcher: RecommendedWatcher,
    events: mpsc::Receiver<notify::Result<Event>>,
    logs: Vec<FollowedLog>,
}

impl LogFollower {
    fn start(
        sources: &[LogSource],
        color_enabled: bool,
        stdout: &mut dyn Write,
    ) -> Result<Self, ExecuteError> {
        let (sender, events) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(sender)?;
        let mut logs = Vec::new();
        for source in sources {
            let prefix = log_prefix(&source.label, sources.len() > 1, color_enabled);
            logs.push(FollowedLog::new(source, prefix)?);
        }
        // Watching the directory follows a log that doesn't exist yet.
        let directories = logs
            .iter()
            .filter_map(|log| log.path.parent())
            .collect::<BTreeSet<_>>();
        for directory in directories {
            watcher.watch(directory.as_std_path(), RecursiveMode::NonRecursive)?;
        }
        // Lines appended between opening the log and watching it may have no event.
        for log in &mut logs {
            log.write_new_lines(stdout)?;
        }
        Ok(Self {
            _watcher: watcher,
            events,
            logs,
        })
    }

    /// Wait for one file event. A closed watcher ends the stream.
    fn write_next(&mut self, stdout: &mut dyn Write) -> Result<bool, ExecuteError> {
        let Ok(event) = self.events.recv() else {
            return Ok(false);
        };
        let event = event?;
        // Reading a log can itself generate access events.
        if !matches!(event.kind, EventKind::Access(_)) {
            for log in &mut self.logs {
                if event.need_rescan()
                    || event
                        .paths
                        .iter()
                        .any(|path| path == log.path.as_std_path())
                {
                    log.write_new_lines(stdout)?;
                }
            }
        }
        Ok(true)
    }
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

    fn write_new_lines(&mut self, stdout: &mut dyn Write) -> Result<(), ExecuteError> {
        for line in self
            .read_new_lines()?
            .split_inclusive(|byte| *byte == b'\n')
        {
            stdout.write_all(self.prefix.as_bytes())?;
            stdout.write_all(line)?;
            stdout.flush()?;
        }
        Ok(())
    }

    /// Drains complete lines from the open log before switching to its replacement.
    fn read_new_lines(&mut self) -> Result<Vec<u8>, ExecuteError> {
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
    fn read_open_file(&mut self) -> Result<Vec<u8>, ExecuteError> {
        let Some(file) = &mut self.file else {
            return Ok(Vec::new());
        };
        if file.metadata()?.len() < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let read = file.read_to_end(&mut self.partial)?;
        self.offset += u64::try_from(read).map_err(io::Error::other)?;
        let Some(end) = self.partial.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(Vec::new());
        };
        Ok(self.partial.drain(..=end).collect())
    }
}

#[cfg(test)]
mod tests {
    use camino_tempfile::tempdir;
    use insta::assert_snapshot;

    use super::*;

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
        fs_err::write(&daemon_log, "before follow\n")?;
        fs_err::write(&gateway_log, "")?;
        let sources = vec![
            LogSource::new("daemon", daemon_log.clone()),
            LogSource::new("gateway", gateway_log.clone()),
        ];
        let mut stdout = Vec::new();

        let mut follower = LogFollower::start(&sources, false, &mut stdout)?;
        append_test_file(&daemon_log, "daemon follow\n")?;
        append_test_file(&gateway_log, "gateway follow\n")?;
        while stdout.iter().filter(|byte| **byte == b'\n').count() < 2 {
            assert!(follower.write_next(&mut stdout)?);
        }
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
        fs_err::write(&gateway_log, "")?;
        let source = LogSource::new("gateway", gateway_log.clone());
        let mut log = FollowedLog::new(&source, String::new())?;
        append_test_file(&gateway_log, "before rotation\n")?;
        let mut stdout = log.read_new_lines()?;
        // Consume the first line before rotation: filesystem events may coalesce, and a
        // follower cannot recover a line already truncated before it was read.
        truncate_test_file(&gateway_log)?;
        append_test_file(&gateway_log, "after\n")?;
        stdout.extend(log.read_new_lines()?);

        assert_eq!(String::from_utf8(stdout)?, "before rotation\nafter\n");

        Ok(())
    }

    #[test]
    fn followed_log_drains_the_renamed_file_before_reading_its_replacement() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let daemon_log = tempdir.path().join("daemon.log");
        fs_err::write(&daemon_log, "before follow\n")?;
        let source = LogSource::new("daemon", daemon_log.clone());
        let mut log = FollowedLog::new(&source, String::new())?;
        append_test_file(&daemon_log, "last ")?;
        assert!(log.read_new_lines()?.is_empty());

        append_test_file(&daemon_log, "archived line\nunfinished")?;
        state::fs::rename(
            &daemon_log,
            &tempdir.path().join("daemon-20261208-120000-000.log"),
        )?;
        fs_err::write(&daemon_log, "first active line\n")?;

        let mut stdout = log.read_new_lines()?;
        append_test_file(&daemon_log, "next active line\n")?;
        stdout.extend(log.read_new_lines()?);
        assert_eq!(
            String::from_utf8(stdout)?,
            "last archived line\nfirst active line\nnext active line\n"
        );

        Ok(())
    }

    #[test]
    fn follow_sources_waits_for_complete_lines_and_preserves_bytes_in_new_logs()
    -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let worker = LogSource::new("worker:8.4", tempdir.path().join("worker.log"));
        let mut stdout = Vec::new();
        let mut follower = LogFollower::start(std::slice::from_ref(&worker), false, &mut stdout)?;
        fs_err::write(&worker.active_path, b"first line\nsecond ")?;
        while stdout.is_empty() {
            assert!(follower.write_next(&mut stdout)?);
        }
        assert_eq!(stdout, b"first line\n");

        // Not UTF-8, and a Windows line ending.
        append_test_file(&worker.active_path, b"caf\xe9\r\n")?;
        while stdout == b"first line\n" {
            assert!(follower.write_next(&mut stdout)?);
        }
        assert_eq!(stdout, b"first line\nsecond caf\xe9\r\n");
        Ok(())
    }

    fn truncate_test_file(path: &Utf8Path) -> anyhow::Result<()> {
        fs_err::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(0)?;

        Ok(())
    }

    fn append_test_file(path: &Utf8Path, contents: impl AsRef<[u8]>) -> anyhow::Result<()> {
        let mut file = fs_err::OpenOptions::new().append(true).open(path)?;
        file.write_all(contents.as_ref())?;

        Ok(())
    }
}
