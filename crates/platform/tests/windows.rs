#![cfg(windows)]

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use platform::clock::{self, Limit};
use platform::hooks::{
    HookCommandContext, HookError, HookOutput, capture_environment, login_shell, run_commands,
};
use platform::windows::{Job, powershell};
use state::testing::initialized_home;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn powershell_runs_multiline_steps_in_fresh_processes_and_stops_on_failure() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let project = paths.home().join("Client Café");
    fs_err::create_dir(&project)?;
    let log = paths.logs().join("hooks.log");
    let shutdown = CancellationToken::new();
    let environment =
        capture_environment(&login_shell()?, paths.home(), &project, &shutdown).await?;
    let result = run_commands(
      &HookCommandContext { paths: &paths, project_path: &project, source_path: Some(paths.home()), environment: &environment, output: HookOutput::Log(&log) },
      "setup",
      &[
        "using namespace System.IO\n$env:PV_TEST_STEP = 'tête'\n[File]::WriteAllText((Join-Path $PWD 'first'), $env:PV_TEST_STEP)".into(),
        "if ($env:PV_TEST_STEP) { exit 1 }\n[IO.File]::WriteAllText((Join-Path $PWD 'second'), $env:PV_SOURCE_PATH)".into(),
        "exit 23".into(),
        "New-Item should-not-run".into(),
      ], &shutdown, |_| Ok(())).await;
    assert!(
        matches!(&result, Err(HookError::CommandFailed {command,..}) if command=="exit 23"),
        "{result:?}"
    );
    assert_eq!(fs_err::read_to_string(project.join("first"))?, "tête");
    assert_eq!(
        fs_err::read_to_string(project.join("second"))?,
        paths.home().as_str()
    );
    assert!(!project.join("should-not-run").exists());
    Ok(())
}

#[tokio::test]
async fn a_leader_can_exit_before_the_job_and_cleanup_releases_a_descendants_file() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let mut command = Command::new(powershell()?);
    let marker = paths.home().join("held");
    command.current_dir(paths.home()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .env("PV_HELD_FILE",&marker)
        .args(["-NoProfile", "-NonInteractive", "-Command",r#"
        $child = '$file = [IO.File]::Create($env:PV_HELD_FILE); Start-Sleep -Seconds 120'
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($child))
        Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -NoNewWindow -ArgumentList @('-NoProfile','-EncodedCommand',$encoded)
        while (!(Test-Path $env:PV_HELD_FILE)) { Start-Sleep -Milliseconds 20 }
        "#]);
    let mut job = Job::spawn(command)?;
    let limit = Limit::new("test job", Duration::from_secs(15));
    let status = clock::timeout(&limit, job.wait())
        .await
        .context("leader did not exit")??;
    assert!(status.success());
    assert!(marker.exists());
    assert!(fs_err::remove_file(&marker).is_err());
    job.stop().await?;
    clock::timeout(&limit, async {
        loop {
            match pv_fs::remove_file(&marker) {
                Ok(()) => return Ok::<_, anyhow::Error>(()),
                Err(error) if error.source.raw_os_error() == Some(32) => {
                    clock::poll(Duration::from_millis(10)).await
                }
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await??;
    Ok(())
}
