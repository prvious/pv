use std::collections::BTreeSet;
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::sync::mpsc;

use camino::{Utf8Path, Utf8PathBuf};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use resources::TrackSelector;
use state::{Database, PvPaths};

use super::pv_paths;
use crate::args::LogsArgs;
use crate::error::{CliError, ExecuteResult};
use crate::output::{CommandContext, Output, Tone};

const MAX_LINE_COUNT: usize = 5000;

pub(crate) fn run(args: LogsArgs, context: &mut CommandContext<'_>) -> ExecuteResult<()> {
    let line_count = line_count(args.lines)?;
    let paths = pv_paths(context.environment)?;
    let selection = select_sources(&args, &paths)?;
    let logs = write_initial_tail(&selection, line_count, args.follow, &mut context.out)?;

    if args.follow {
        let stdout = context.out.writer();
        let mut follower = LogFollower::start(logs, stdout)?;
        while follower.write_next(stdout)? {}
    }

    Ok(())
}

fn line_count(lines: i64) -> ExecuteResult<usize> {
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

fn select_sources(args: &LogsArgs, paths: &PvPaths) -> ExecuteResult<LogSelection> {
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
    if split.iter().any(|source| source.active_path.exists()) {
        split
    } else {
        vec![LogSource::new("gateway", paths.gateway_log())]
    }
}

fn resolve_resource_track(
    paths: &PvPaths,
    resource_name: &str,
    requested_track: Option<&str>,
) -> ExecuteResult<String> {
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
    follow: bool,
    output: &mut Output<'_>,
) -> ExecuteResult<Vec<FollowedLog>> {
    // Read all sources before printing so a later error never leaves a partial report.
    let mut tails = Vec::new();
    let mut logs = Vec::new();
    for source in &selection.sources {
        let archives = rotated_log_paths(&source.active_path)?;
        let prefix = log_prefix(
            &source.label,
            selection.sources.len() > 1,
            output.surface.color,
        );
        if !follow && line_count == 0 {
            if source.active_path.exists() || !archives.is_empty() {
                tails.push((prefix, Vec::new()));
            }
            continue;
        }
        let mut log = FollowedLog::new(source, prefix)?;
        if log.file.is_some() || !archives.is_empty() {
            tails.push((log.prefix.clone(), log.tail_lines(archives, line_count)?));
        }
        // Lines can arrive during the archive reads or output. Keep the open handle.
        if follow {
            logs.push(log);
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
        return Ok(logs);
    }

    let mut writer = io::BufWriter::new(output.writer());
    for (prefix, lines) in tails {
        for line in lines {
            writeln!(writer, "{prefix}{line}")?;
        }
    }
    writer.flush()?;
    Ok(logs)
}

fn read_tail(
    mut file: impl Read + Seek,
    end: u64,
    mut remaining: usize,
) -> io::Result<(String, u64)> {
    const BLOCK_SIZE: u64 = 32 * 1024;
    let mut start = 0;
    let mut offset = end;
    let mut block = Vec::new();
    // Count line boundaries before decoding. A block can start inside a UTF-8 character,
    // and a final newline terminates the last line without starting another one.
    'blocks: while offset > BLOCK_SIZE {
        offset -= BLOCK_SIZE;
        file.seek(SeekFrom::Start(offset))?;
        block.clear();
        (&mut file).take(BLOCK_SIZE).read_to_end(&mut block)?;
        for (index, byte) in block.iter().enumerate().rev() {
            if *byte == b'\n' && offset + index as u64 + 1 < end {
                remaining -= 1;
                if remaining == 0 {
                    start = offset + index as u64 + 1;
                    break 'blocks;
                }
            }
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut text = String::new();
    let read = file.take(end - start).read_to_string(&mut text)?;
    Ok((text, start + read as u64))
}

fn rotated_log_paths(active_path: &Utf8Path) -> ExecuteResult<Vec<Utf8PathBuf>> {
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
    fn start(mut logs: Vec<FollowedLog>, stdout: &mut dyn Write) -> ExecuteResult<Self> {
        let (sender, events) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(sender)?;
        for log in &mut logs {
            // File events name the canonical directory, even if the log doesn't exist yet.
            if let (Some(directory), Some(name)) = (log.path.parent(), log.path.file_name()) {
                log.path = state::fs::canonicalize(directory)?.join(name);
            }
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
    fn write_next(&mut self, stdout: &mut dyn Write) -> ExecuteResult<bool> {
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
    /// The active log. The follower canonicalizes its directory before watching.
    path: Utf8PathBuf,
    prefix: String,
    file: Option<std::fs::File>,
    offset: u64,
    /// The start of a line whose end hasn't been written yet.
    partial: Vec<u8>,
}

impl FollowedLog {
    /// Follows `source` from its current end.
    fn new(source: &LogSource, prefix: String) -> ExecuteResult<Self> {
        let path = source.active_path.clone();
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

    fn tail_lines(
        &mut self,
        archives: Vec<Utf8PathBuf>,
        count: usize,
    ) -> ExecuteResult<Vec<String>> {
        let mut lines = Vec::new();
        if count == 0 {
            return Ok(lines);
        }
        if let Some(file) = &self.file {
            let (text, end) = read_tail(file, self.offset, count)
                .map_err(|source| pv_fs::Error::new(&self.path, source))?;
            // In-place rotation can shorten the file between opening it and reading the tail.
            self.offset = end;
            lines.extend(text.lines().rev().take(count).map(str::to_owned));
        }
        for path in archives.into_iter().rev() {
            let remaining = count - lines.len();
            if remaining == 0 {
                break;
            }
            if let Some(file) = state::fs::open_read_file(&path)? {
                let end = file.metadata()?.len();
                let (text, _) = read_tail(file, end, remaining)
                    .map_err(|source| pv_fs::Error::new(&path, source))?;
                lines.extend(text.lines().rev().take(remaining).map(str::to_owned));
            }
        }
        lines.reverse();
        Ok(lines)
    }

    fn write_new_lines(&mut self, stdout: &mut dyn Write) -> ExecuteResult<()> {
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
    fn read_new_lines(&mut self) -> ExecuteResult<Vec<u8>> {
        if let Some(file) = &self.file {
            #[cfg(unix)]
            let opened = {
                let metadata = file.metadata()?;
                (metadata.dev(), metadata.ino())
            };
            #[cfg(windows)]
            let opened = pv_fs::windows::identity(file)?;
            if state::fs::file_identity(&self.path)?.is_none_or(|identity| identity == opened) {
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
    fn read_open_file(&mut self) -> ExecuteResult<Vec<u8>> {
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
        let sources = [
            LogSource::new("daemon", daemon_log.clone()),
            LogSource::new("gateway", gateway_log.clone()),
        ];
        let mut stdout = Vec::new();

        let logs = sources
            .iter()
            .map(|source| FollowedLog::new(source, log_prefix(&source.label, true, false)))
            .collect::<ExecuteResult<Vec<_>>>()?;
        let mut follower = LogFollower::start(logs, &mut stdout)?;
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
        fs_err::write(&gateway_log, "old line before rotation\n")?;
        let source = LogSource::new("gateway", gateway_log.clone());
        let mut log = FollowedLog::new(&source, String::new())?;
        truncate_test_file(&gateway_log)?;
        append_test_file(&gateway_log, "new line\n")?;
        assert_eq!(log.tail_lines(Vec::new(), 1)?, ["new line"]);
        assert!(log.read_new_lines()?.is_empty());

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
        let archive = tempdir.path().join("daemon.log.1");
        fs_err::write(&archive, "previous file\n")?;
        append_test_file(&daemon_log, "during tail\n")?;
        assert_eq!(
            log.tail_lines(vec![archive], 2)?,
            ["previous file", "before follow"]
        );
        assert_eq!(log.read_new_lines()?, b"during tail\n");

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
        let mut follower =
            LogFollower::start(vec![FollowedLog::new(&worker, String::new())?], &mut stdout)?;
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
