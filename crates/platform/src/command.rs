use std::io::{self, Read};
use std::process::{Child, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wait_timeout::ChildExt;

use crate::PlatformError;

pub(crate) fn run_system_command(program: &str, args: &[&str]) -> Result<(), PlatformError> {
    let status = StdCommand::new(program).args(args).status();
    let (command, status) = command_result(program, args, status)?;
    if status.success() {
        Ok(())
    } else {
        Err(PlatformError::SystemIntegrationCommandStatus {
            command,
            status: status.to_string(),
        })
    }
}

pub(crate) fn run_system_command_output(
    program: &str,
    args: &[&str],
) -> Result<String, PlatformError> {
    let output = StdCommand::new(program).args(args).output();
    let (command, output) = command_result(program, args, output)?;
    system_command_output(command, output)
}

pub(crate) fn run_system_command_output_with_timeout(
    program: &str,
    args: &[&str],
    wait: Duration,
    empty_exit_code: Option<i32>,
) -> Result<String, PlatformError> {
    let output = command_output_with_timeout(program, args, wait);
    let (command, output) = command_result(program, args, output)?;
    if empty_exit_code.is_some()
        && output.status.code() == empty_exit_code
        && output.stdout.is_empty()
        && output.stderr.is_empty()
    {
        return Ok(String::new());
    }
    system_command_output(command, output)
}

fn system_command_output(command: String, output: Output) -> Result<String, PlatformError> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(PlatformError::SystemIntegrationCommandStatus {
            command,
            status: command_failure_status(&output),
        })
    }
}

fn command_failure_status(output: &Output) -> String {
    let status = output.status.to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        status
    } else {
        format!("{status}: {stderr}")
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "platform system integration helper owns privileged process execution"
)]
type StdCommand = std::process::Command;

fn command_result<T>(
    program: &str,
    args: &[&str],
    result: io::Result<T>,
) -> Result<(String, T), PlatformError> {
    let command = format!("{program} {}", args.join(" "));
    match result {
        Ok(value) => Ok((command, value)),
        Err(source) => Err(PlatformError::SystemIntegrationCommand { command, source }),
    }
}

fn command_output_with_timeout(program: &str, args: &[&str], wait: Duration) -> io::Result<Output> {
    let mut child = StdCommand::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("stdout was piped at spawn");
    let stderr = child.stderr.take().expect("stderr was piped at spawn");
    let stdout_reader = match spawn_output_reader(stdout) {
        Ok(reader) => reader,
        Err(error) => {
            terminate_and_reap(&mut child)?;
            return Err(error);
        }
    };
    let stderr_reader = match spawn_output_reader(stderr) {
        Ok(reader) => reader,
        Err(error) => {
            terminate_and_reap(&mut child)?;
            let _ = finish_output_reader(stdout_reader);
            return Err(error);
        }
    };

    let status = match child.wait_timeout(wait) {
        Ok(Some(status)) => Ok(status),
        Ok(None) => {
            terminate_and_reap(&mut child)?;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("command exceeded {} ms", wait.as_millis()),
            ))
        }
        Err(error) => {
            if terminate_and_reap(&mut child).is_err() {
                return Err(error);
            }
            Err(error)
        }
    };
    // Join both readers even when the wait or the first reader failed.
    let stdout = finish_output_reader(stdout_reader);
    let stderr = finish_output_reader(stderr_reader);
    Ok(Output {
        status: status?,
        stdout: stdout?,
        stderr: stderr?,
    })
}

fn spawn_output_reader(
    mut output: impl Read + Send + 'static,
) -> io::Result<JoinHandle<io::Result<Vec<u8>>>> {
    thread::Builder::new()
        .name("platform-command-output".to_owned())
        .spawn(move || {
            let mut bytes = Vec::new();
            output.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
}

fn finish_output_reader(reader: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
    reader
        .join()
        .map_err(|_| io::Error::other("command output reader panicked"))?
}

fn terminate_and_reap(child: &mut Child) -> io::Result<()> {
    if let Err(error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error);
    }
    child.wait()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use camino_tempfile::tempdir;
    use state::fs;

    use crate::PlatformError;

    use super::{StdCommand, run_system_command_output, run_system_command_output_with_timeout};

    #[test]
    fn command_failure_includes_only_non_empty_stderr() -> anyhow::Result<()> {
        for (script, expected) in [
            (
                "printf 'pf inspection failed\\n' >&2; exit 7",
                "exit status: 7: pf inspection failed",
            ),
            ("exit 9", "exit status: 9"),
        ] {
            let result = run_system_command_output("/bin/sh", &["-c", script]);

            let Err(PlatformError::SystemIntegrationCommandStatus { status, .. }) = result else {
                anyhow::bail!("expected a system integration command status error for {script}");
            };
            assert_eq!(status, expected);
        }

        Ok(())
    }

    #[test]
    fn bounded_command_accepts_only_the_requested_empty_exit_status() {
        let verdicts = [
            ("empty exit 1", "exit 1"),
            ("nonempty stdout", "printf owner; exit 1"),
            ("nonempty stderr", "printf failure >&2; exit 1"),
            ("different exit status", "exit 2"),
        ]
        .into_iter()
        .map(|(name, script)| {
            let result = run_system_command_output_with_timeout(
                "/bin/sh",
                &["-c", script],
                Duration::from_secs(1),
                Some(1),
            )
            .map_err(|error| error.to_string());
            (name, result)
        })
        .collect::<Vec<_>>();
        insta::assert_debug_snapshot!(verdicts);
    }

    #[test]
    fn bounded_command_drains_stderr_and_preserves_all_stdout() -> anyhow::Result<()> {
        let output = run_system_command_output_with_timeout(
            "/bin/sh",
            &[
                "-c",
                "yes e | head -c 262144 >&2; yes o | head -c 262144; printf bounded",
            ],
            Duration::from_secs(5),
            None,
        )?;

        assert_eq!(output, "o\n".repeat(131_072) + "bounded");

        Ok(())
    }

    #[test]
    fn command_timeout_kills_and_reaps_child() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let pid_path = tempdir.path().join("pid");
        let result = run_system_command_output_with_timeout(
            "/bin/sh",
            &[
                "-c",
                "printf '%s' $$ > \"$1\"; exec /bin/sleep 30",
                "sh",
                pid_path.as_str(),
            ],
            Duration::from_millis(100),
            None,
        );

        let Err(PlatformError::SystemIntegrationCommand { source, .. }) = result else {
            anyhow::bail!("expected a command timeout, got {result:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::TimedOut);
        let pid = fs::read_to_string(&pid_path)?;
        let status = StdCommand::new("/bin/kill")
            .args(["-0", pid.as_str()])
            .status()?;
        assert!(!status.success());

        Ok(())
    }
}
