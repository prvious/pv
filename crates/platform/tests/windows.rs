#![cfg(windows)]

use std::io::ErrorKind;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use platform::clock::{self, Limit};
use platform::hooks::{
    HookCommandContext, HookError, HookOutput, capture_environment, login_shell, run_commands,
};
use platform::windows::{Job, admin, pipe, powershell, registration, shell};
use platform::{inspect_process_identity, inspect_process_start_identity};
use socket2::{Domain, SockAddr, Socket, Type};
use state::testing::initialized_home;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[test]
fn read_the_sign_in_task_without_registering_anything() -> Result<()> {
    let (home, paths) = initialized_home()?;
    let label = platform::daemon_registration_path(home.path().as_std_path());
    let target = platform::DaemonRegistrationConfig::for_paths(&paths);
    let path = label.to_str().context("invalid registration path")?;
    if let platform::DaemonRegistrationFileState::Unreadable { message, .. } =
        platform::inspect_daemon_registration_file(path.into(), Some(&target))
    {
        panic!("cannot inspect sign-in task: {message}");
    }
    Ok(())
}

#[tokio::test]
async fn cooperative_stop_is_scoped_to_the_daemon_home() -> Result<()> {
    let (_first, paths) = initialized_home()?;
    let (_second, other) = initialized_home()?;
    state::fs::remove_dir_all_if_exists(paths.run())?;
    let listener = registration::bind_stop(&paths)?;
    registration::request_stop(&other).await?;
    tokio::try_join!(
        registration::wait_for_stop(listener),
        registration::request_stop(&paths)
    )?;
    registration::request_stop(&paths).await?;
    Ok(())
}

#[test]
fn machine_roots_can_be_inspected_without_elevation() -> Result<()> {
    let _roots = platform::trusted_ca_certificates()?;
    assert!(pv_fs::windows::current_user_sid()?.starts_with("S-1-"));
    Ok(())
}

#[test]
fn read_effective_dns_policy_without_elevation() {
    if let platform::ResolverFileState::Unreadable { message, .. } =
        platform::inspect_system_resolver(None)
    {
        panic!("cannot inspect the local and effective NRPT rules: {message}");
    }
}

#[tokio::test]
async fn runtime_waits_for_publication_and_dies_if_the_monitor_abandons_it() -> Result<()> {
    let boot = platform::current_boot_session_id()?;
    let (_directory, paths) = initialized_home()?;
    let marker = paths.run().join("permitted");
    let limit = Limit::new("runtime first instruction", Duration::from_secs(5));
    for publish in [false, true] {
        let mut command = Command::new(powershell()?);
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[IO.File]::WriteAllText($env:PV_MARKER, [string]$PID); Start-Sleep -Seconds 60",
            ])
            .env("PV_MARKER", &marker)
            .stdin(Stdio::null());
        let mut job = Job::spawn_suspended(command)?;
        let pid = job.id().context("missing suspended child")?;
        let start = inspect_process_start_identity(pid)?.context("child already exited")?;
        assert!(!marker.exists());
        if publish {
            job.resume()?;
            clock::timeout(&limit, async {
                while !marker.exists() {
                    clock::poll(Duration::from_millis(10)).await;
                }
            })
            .await?;
        }
        drop(job);
        clock::timeout(&limit, async {
            while inspect_process_start_identity(pid)? == Some(start) {
                clock::poll(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert_eq!(marker.exists(), publish);
        assert_eq!(platform::current_boot_session_id()?, boot);
    }
    Ok(())
}

#[tokio::test]
async fn admin_uses_a_private_filesystem_socket() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let endpoint = paths.run().join("pv café.sock");
    let listener = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    listener.bind(&SockAddr::unix(&endpoint)?)?;
    listener.listen(1)?;
    let limit = Limit::new("admin round trip", Duration::from_secs(5));
    clock::timeout(&limit, async {
        let mut stream = admin::UnixStream::connect(endpoint.as_std_path()).await?;
        let (mut server, _) = listener.accept()?;
        assert_eq!(stream.peer_pid()?, std::process::id());
        server.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(b"GET /config/").await?;
        let mut request = [0; 12];
        std::io::Read::read_exact(&mut server, &mut request)?;
        assert_eq!(&request, b"GET /config/");
        std::io::Write::write_all(&mut server, b"ok")?;
        let mut response = [0; 2];
        stream.read_exact(&mut response).await?;
        assert_eq!(&response, b"ok");
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    drop(listener);
    pv_fs::remove_file(&endpoint)?;
    assert!(
        admin::UnixStream::connect(endpoint.as_std_path())
            .await
            .is_err()
    );
    Ok(())
}

#[test]
fn exited_process_is_absent_even_while_its_handle_is_open() -> Result<()> {
    let program = powershell()?;
    #[expect(
        clippy::disallowed_methods,
        reason = "retain the Windows handle after reaping this child"
    )]
    let mut child = std::process::Command::new(&program)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::ReadLine() | Out-Null",
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let identity = inspect_process_identity(pid)?.context("missing live child")?;
    assert!(
        identity
            .executable
            .canonicalize()?
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&program.canonicalize()?.to_string_lossy())
    );
    assert_eq!(
        inspect_process_start_identity(pid)?,
        Some(identity.start_identity)
    );
    drop(child.stdin.take());
    assert!(child.wait()?.success());
    assert_eq!(inspect_process_start_identity(pid)?, None);
    assert!(inspect_process_identity(pid)?.is_none());
    Ok(())
}

#[tokio::test]
async fn private_pipe_serves_concurrent_requests_and_releases_its_name() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let endpoint = paths.daemon_socket();
    let limit = Limit::new("pipe round trip", Duration::from_secs(5));
    clock::timeout(&limit, async {
        let mut listener = pipe::Listener::bind(&endpoint).context("bind first")?;
        assert!(pipe::Listener::bind(&endpoint).is_err());
        let alternate = paths.root().join("RUN/pv.sock");
        let mut first = pipe::connect(&alternate).await.context("connect first")?;
        let (mut second, mut peer) = tokio::try_join!(pipe::connect(&endpoint), listener.accept())
            .context("second connect")?;
        let mut second_peer = listener.accept().await?;
        assert_eq!(pipe::server_pid(&first)?, std::process::id());
        first.write_u8(1).await?;
        second.write_u8(2).await?;
        assert_eq!(second_peer.read_u8().await?, 2);
        assert_eq!(peer.read_u8().await?, 1);
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    // Tokio can still have cancelled, overlapped I/O awaiting completion.
    let _restarted = clock::timeout(&limit, async {
        loop {
            match pipe::Listener::bind(&endpoint) {
                Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                    clock::poll(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn client_rejects_a_pipe_with_default_permissions() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let endpoint = paths.daemon_socket();
    let name = pipe::name(&endpoint)?;
    let _untrusted = ServerOptions::new().create(&name)?;
    let err = pipe::connect(&endpoint).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err:?}");
    Ok(())
}

#[tokio::test]
async fn git_bash_activates_interactive_directory_hooks_before_capture() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let project = paths.home().join("Client Café");
    fs_err::create_dir(&project)?;
    let home = paths.home().join("Git home");
    fs_err::create_dir(&home)?;
    fs_err::write(
        home.join(".bash_profile"),
        r#"
[[ $- == *i* ]] || return
cd() { builtin cd "$@" && export PROJECT_AT_CAPTURE="$(basename "$PWD")"; }
"#,
    )?;
    let mut bash = tokio::task::spawn_blocking(|| shell::discover(Some("bash"))).await??;
    bash.path = home.join(".bash_profile");
    shell::Integration {
        profiles: vec![bash.clone()],
        added_path: false,
    }
    .save(&paths)?;
    let shutdown = CancellationToken::new();
    let environment = capture_environment(
        bash.executable.as_std_path(),
        paths.home(),
        &project,
        &shutdown,
    )
    .await?;
    run_commands(
        &HookCommandContext {
            paths: &paths,
            project_path: &project,
            source_path: None,
            environment: &environment,
            output: HookOutput::Terminal,
        },
        "setup",
        &["[IO.File]::WriteAllText((Join-Path $PWD 'captured'), $env:PROJECT_AT_CAPTURE)".into()],
        &shutdown,
        |_| Ok(()),
    )
    .await?;
    assert_eq!(
        fs_err::read_to_string(project.join("captured"))?,
        "Client Café"
    );
    Ok(())
}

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
        "begin { if ($env:PV_TEST_STEP) { exit 1 } }\nend { [IO.File]::WriteAllText((Join-Path $PWD 'second'), $env:PV_SOURCE_PATH) }".into(),
        "cmd.exe /d /c exit 4\nif ($LASTEXITCODE -ne 4) { exit 1 }\nWrite-Output handled".into(),
        "cmd.exe /d /c exit 23".into(),
        "New-Item should-not-run".into(),
      ], &shutdown, |_| Ok(())).await;
    assert!(
        matches!(&result, Err(HookError::CommandFailed {command, status}) if command=="cmd.exe /d /c exit 23" && status.contains("23")),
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
