#![cfg(target_os = "macos")]

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use crate::support::prompts::{ScriptedPrompts, Step};
use crate::support::{run_pv, seed_rotated_openssl_ca};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use cli::{Answer, Environment, Prompt, run_with_environment};
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::clock::{self, real};
use platform::{
    DAEMON_REGISTRATION_LABEL, DaemonRegistrationConfig, HELPER_PROTOCOL_VERSION,
    KeychainCertificate, KeychainTrustResult, LocalCaMetadata, LowPortInspection, LowPortState,
    PRIVILEGED_HELPER_VERSION, PrivilegedHelperStatus, ResolverConfig, ResolverFileState,
    generate_local_ca,
};
use resources::{
    ManagedResourceCommands, ResourceHttpClient, ResourcesError, TargetPlatform, TrackSelector,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use state::{
    Database, ManagedResourceDesiredState, MonitorReservation, PortOwner, PvPaths, StateError,
};

const MANIFEST_URL: &str = "https://artifacts.example.test/manifest.json";

use crate::support::runtime::{ForeignMonitorRecord, RuntimeFixture, gateway_spec};

#[test]
fn uninstall_stops_live_runtime_before_removing_files() -> anyhow::Result<()> {
    for arguments in [&["uninstall"][..], &["uninstall", "--prune", "--force"][..]] {
        let tempdir = tempdir()?;
        let fixture = Fixture::new(tempdir.path());
        seed_uninstall_files(&fixture.paths)?;
        let mut runtime = RuntimeFixture::start(&fixture.paths, gateway_spec(&fixture.paths))?;
        let pid = runtime.pid()?;
        let descendant_pid = runtime.descendant_pid()?;
        let output = run_pv(arguments, fixture.environment.as_ref())?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(!platform::process_group_has_live_members(pid)?);
        assert!(platform::inspect_process_start_identity(descendant_pid)?.is_none());
        assert!(runtime.records_absent()?);
        assert!(!state::fs::path_entry_exists(fixture.paths.run())?);
        runtime.cleanup()?;
    }
    Ok(())
}

#[test]
fn disable_and_prune_preserve_postgres_data_when_shutdown_is_unproven() -> anyhow::Result<()> {
    let commands = [
        &["daemon:disable"][..],
        &["uninstall", "--prune", "--force"][..],
    ];
    for has_postmaster_lock in [true, false] {
        let tempdir = tempdir()?;
        let fixture = Fixture::new(tempdir.path());
        let data = fixture.paths.resource_data_dir("postgres", "18");
        let lock = data.join("postmaster.pid");
        let database_file = data.join("PG_VERSION");
        write_file(&database_file, "18\n")?;

        let (lock_contents, reservation) = if has_postmaster_lock {
            let contents = format!(
                "{}\n{data}\n{}\n",
                std::process::id(),
                platform::current_boot_time_secs()?
            );
            write_file(&lock, &contents)?;
            (Some(contents), None)
        } else {
            (
                None,
                Some(MonitorReservation::acquire(
                    &fixture.paths,
                    "resources/postgres/18",
                )?),
            )
        };

        for arguments in commands {
            let output = run_pv(arguments, fixture.environment.as_ref())?;
            assert_eq!(output.exit_code, ExitCode::FAILURE, "{output:?}");
            assert_eq!(state::fs::read_to_string(&database_file)?, "18\n");
            if let Some(contents) = &lock_contents {
                assert_eq!(&state::fs::read_to_string(&lock)?, contents);
            } else if arguments == ["daemon:disable"] {
                assert_snapshot!("disable_while_a_monitor_is_starting", output.stderr);
            }
        }

        if let Some(reservation) = reservation {
            drop(reservation);
            assert!(state::fs::path_is_file(
                &fixture.paths.monitor_lock("resources/postgres/18")
            )?);
            for arguments in commands {
                let output = run_pv(arguments, fixture.environment.as_ref())?;
                assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            }
            assert!(!state::fs::path_entry_exists(&database_file)?);
        }
    }
    Ok(())
}

#[test]
fn uninstall_keeps_recovery_files_when_runtime_identity_is_unproven() -> anyhow::Result<()> {
    for arguments in [&["uninstall"][..], &["uninstall", "--prune", "--force"][..]] {
        let tempdir = tempdir()?;
        let fixture = Fixture::new(tempdir.path());
        seed_uninstall_files(&fixture.paths)?;
        let mut runtime = RuntimeFixture::start(&fixture.paths, gateway_spec(&fixture.paths))?;
        let monitor_record = ForeignMonitorRecord::write(&fixture.paths, "gateway")?;
        let output = run_pv(arguments, fixture.environment.as_ref())?;
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(runtime.records_exist()?);
        assert!(platform::process_group_has_live_members(runtime.pid()?)?);
        assert!(state::fs::path_entry_exists(
            &fixture.paths.bin().join("pv")
        )?);
        assert!(state::fs::path_entry_exists(
            &gateway_spec(&fixture.paths).command
        )?);
        monitor_record.restore()?;
        runtime.cleanup()?;
    }
    Ok(())
}

#[derive(Debug)]
struct TestEnvironment {
    home: PathBuf,
    current_dir: PathBuf,
    current_exe: PathBuf,
    daemon_registration_path: PathBuf,
    resolver_path: PathBuf,
    openssl_ca_directory: Utf8PathBuf,
    shell: Option<OsString>,
    certificates: Mutex<Vec<KeychainCertificate>>,
    operations: Mutex<Vec<String>>,
    client: ScriptedClient,
    target_platform: TargetPlatform,
    helper_status: Mutex<Option<PrivilegedHelperStatus>>,
    helper_cleanup_warning: Mutex<Option<String>>,
    terminal_width: Mutex<Option<usize>>,
    terminal_surfaces: Mutex<Option<(bool, bool)>>,
    prompts: Mutex<Option<ScriptedPrompts>>,
}

impl TestEnvironment {
    fn new(
        paths: TestEnvironmentPaths<'_>,
        shell: Option<OsString>,
        target_platform: TargetPlatform,
    ) -> Self {
        Self {
            home: paths.home.as_std_path().to_path_buf(),
            current_dir: paths.current_dir.as_std_path().to_path_buf(),
            current_exe: paths.current_exe.as_std_path().to_path_buf(),
            daemon_registration_path: paths.daemon_registration_path.as_std_path().to_path_buf(),
            resolver_path: paths.resolver_path.as_std_path().to_path_buf(),
            openssl_ca_directory: paths.home.join("etc/ssl/certs"),
            shell,
            certificates: Mutex::new(Vec::new()),
            operations: Mutex::new(Vec::new()),
            client: ScriptedClient::new(),
            target_platform,
            helper_status: Mutex::new(Some(PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: HELPER_PROTOCOL_VERSION,
                owner_uid: 501,
            })),
            helper_cleanup_warning: Mutex::new(None),
            terminal_width: Mutex::new(None),
            terminal_surfaces: Mutex::new(None),
            prompts: Mutex::new(None),
        }
    }

    fn operations(&self) -> Vec<String> {
        lock(&self.operations).clone()
    }

    fn certificates(&self) -> Vec<KeychainCertificate> {
        lock(&self.certificates).clone()
    }

    fn script_manifest_text(&self, text: String) {
        self.client.with_text(text);
    }

    fn script_manifest_error(&self, error: ResourcesError) {
        self.client.with_text_error(error);
    }

    fn text_request_count(&self) -> usize {
        self.client.text_request_count()
    }

    fn set_helper_missing(&self) {
        *lock(&self.helper_status) = None;
    }

    fn set_terminal_surfaces(&self, stdout: bool, stderr: bool, width: usize) {
        *lock(&self.terminal_surfaces) = Some((stdout, stderr));
        *lock(&self.terminal_width) = Some(width);
    }
}

#[derive(Debug)]
struct ScriptedClient {
    text_responses: Mutex<VecDeque<resources::Result<String>>>,
    text_request_count: Mutex<usize>,
    byte_request_count: Mutex<usize>,
}

impl ScriptedClient {
    fn new() -> Self {
        Self {
            text_responses: Mutex::new(VecDeque::new()),
            text_request_count: Mutex::new(0),
            byte_request_count: Mutex::new(0),
        }
    }

    fn with_text(&self, text: String) {
        lock(&self.text_responses).push_back(Ok(text));
    }

    fn with_text_error(&self, error: ResourcesError) {
        lock(&self.text_responses).push_back(Err(error));
    }

    fn text_request_count(&self) -> usize {
        *lock(&self.text_request_count)
    }
}

impl ResourceHttpClient for ScriptedClient {
    fn get_text(&self, url: &str) -> resources::Result<String> {
        *lock(&self.text_request_count) += 1;
        lock(&self.text_responses).pop_front().unwrap_or_else(|| {
            Err(ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "no scripted text response".to_string(),
            })
        })
    }

    fn download(&self, url: &str, writer: &mut dyn Write) -> resources::Result<()> {
        let _writer = writer;
        *lock(&self.byte_request_count) += 1;
        Err(ResourcesError::HttpRequestFailed {
            url: url.to_string(),
            reason: "no scripted byte response".to_string(),
        })
    }
}

#[derive(Debug)]
struct TestEnvironmentPaths<'path> {
    home: &'path Utf8Path,
    current_dir: &'path Utf8Path,
    current_exe: &'path Utf8Path,
    daemon_registration_path: &'path Utf8Path,
    resolver_path: &'path Utf8Path,
}

impl Environment for TestEnvironment {
    fn var_os(&self, key: &str) -> Option<OsString> {
        if key == "SHELL" {
            self.shell.clone()
        } else {
            None
        }
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.current_dir.clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(self.current_exe.clone())
    }

    fn stdout_is_terminal(&self) -> bool {
        (*lock(&self.terminal_surfaces)).map_or_else(
            || lock(&self.terminal_width).is_some(),
            |(stdout, _)| stdout,
        )
    }

    fn stderr_is_terminal(&self) -> bool {
        (*lock(&self.terminal_surfaces)).map_or_else(
            || lock(&self.terminal_width).is_some(),
            |(_, stderr)| stderr,
        )
    }

    fn terminal_width(&self) -> Option<usize> {
        *lock(&self.terminal_width)
    }

    fn stdin_is_terminal(&self) -> bool {
        lock(&self.prompts).is_some()
    }

    fn prompt(&self, prompt: &Prompt<'_>) -> io::Result<Answer> {
        lock(&self.prompts)
            .as_ref()
            .ok_or_else(|| io::Error::other("prompts are not scripted"))?
            .ask(prompt)
    }

    fn open_url(&self, _url: &str) -> io::Result<()> {
        Ok(())
    }

    fn exec(&self, program: &Path, _args: &[String]) -> io::Result<ExitCode> {
        lock(&self.operations).push(format!("exec {}", program.display()));
        Ok(ExitCode::SUCCESS)
    }

    fn daemon_registration_path(&self) -> PathBuf {
        self.daemon_registration_path.clone()
    }

    fn enable_daemon_registration(
        &self,
        plist_path: &Utf8Path,
    ) -> Result<(), platform::PlatformError> {
        lock(&self.operations).push(format!("bootstrap {plist_path}"));

        Ok(())
    }

    fn stop_daemon_registration(&self) -> Result<(), platform::PlatformError> {
        lock(&self.operations).push(format!("bootout {DAEMON_REGISTRATION_LABEL}"));

        Ok(())
    }

    fn restart_daemon_registration(&self) -> Result<(), platform::PlatformError> {
        lock(&self.operations).push(format!("kickstart {DAEMON_REGISTRATION_LABEL}"));

        Ok(())
    }

    /// The system resolver is a file in the fixture, read as macOS reads `/etc/resolver/test`.
    fn inspect_system_resolver(&self, expected: Option<&ResolverConfig>) -> ResolverFileState {
        let Some(path) = Utf8Path::from_path(&self.resolver_path) else {
            return ResolverFileState::Unreadable {
                path: self.resolver_path.display().to_string().into(),
                message: "not UTF-8".to_owned(),
            };
        };
        let path = path.to_path_buf();
        let content = match read_optional_file(&path) {
            Ok(Some(content)) => content,
            Ok(None) => return ResolverFileState::Missing { path },
            Err(error) => {
                return ResolverFileState::Unreadable {
                    path,
                    message: error.to_string(),
                };
            }
        };
        if !content.lines().any(|line| line == "# Managed by PV") {
            return ResolverFileState::Conflict { path };
        }

        match (ResolverConfig::parse(&content), expected) {
            (Some(actual), Some(expected)) if &actual == expected => ResolverFileState::Current {
                path,
                port: actual.port,
            },
            (Some(actual), None) => ResolverFileState::Current {
                path,
                port: actual.port,
            },
            (actual, expected) => ResolverFileState::Stale {
                path,
                expected_port: expected.map(|config| config.port),
                actual_port: actual.map(|config| config.port),
            },
        }
    }

    fn apply_system_resolver(&self, port: u16) -> Result<(), platform::PlatformError> {
        let path = Utf8Path::from_path(&self.resolver_path).ok_or_else(|| {
            platform::PlatformError::SystemIntegration("resolver path is not UTF-8".to_owned())
        })?;
        write_file(path, &ResolverConfig::new(port).render())
            .map_err(|error| platform::PlatformError::SystemIntegration(error.to_string()))?;
        lock(&self.operations).push("apply resolver".to_owned());

        Ok(())
    }

    fn remove_system_resolver(&self) -> Result<(), platform::PlatformError> {
        let path = Utf8Path::from_path(&self.resolver_path).ok_or_else(|| {
            platform::PlatformError::SystemIntegration("resolver path is not UTF-8".to_owned())
        })?;
        delete_optional_file(path)
            .map_err(|error| platform::PlatformError::SystemIntegration(error.to_string()))?;
        lock(&self.operations).push("remove resolver".to_owned());

        Ok(())
    }

    fn inspect_low_ports(&self) -> Result<LowPortInspection, platform::PlatformError> {
        Ok(LowPortInspection {
            ports: [80, 443]
                .into_iter()
                .map(|port| LowPortState {
                    port,
                    available: true,
                    owners: Vec::new(),
                })
                .collect(),
        })
    }

    fn trusted_ca_certificates(&self) -> Result<Vec<KeychainCertificate>, platform::PlatformError> {
        Ok(lock(&self.certificates).clone())
    }

    fn trust_system_ca(&self, certificate_path: &Utf8Path) -> Result<(), platform::PlatformError> {
        let certificate_pem = state::fs::read_to_string(certificate_path)
            .map_err(|error| platform::PlatformError::SystemIntegration(error.to_string()))?;
        let metadata = LocalCaMetadata::from_certificate_pem(&certificate_pem)?;
        let mut certificates = lock(&self.certificates);

        certificates.retain(|certificate| certificate.metadata.fingerprint != metadata.fingerprint);
        certificates.push(KeychainCertificate {
            metadata: metadata.clone(),
            trust: KeychainTrustResult::TrustRoot,
        });
        lock(&self.operations).push(format!("trust {}", metadata.fingerprint));

        Ok(())
    }

    fn openssl_ca_directory(&self) -> Option<&Utf8Path> {
        state::fs::path_exists(&self.openssl_ca_directory).then_some(&self.openssl_ca_directory)
    }

    fn remove_openssl_ca(&self) -> Result<(), platform::PlatformError> {
        let actual = self.privileged_helper_status()?.protocol_version;
        if actual != HELPER_PROTOCOL_VERSION {
            return Err(platform::PlatformError::PrivilegedHelperProtocolMismatch {
                expected: HELPER_PROTOCOL_VERSION,
                actual,
            });
        }
        platform::remove_openssl_ca_files(&self.openssl_ca_directory)
    }

    fn untrust_system_ca(&self, fingerprint: &str) -> Result<(), platform::PlatformError> {
        self.remove_openssl_ca()?;
        lock(&self.certificates)
            .retain(|certificate| certificate.metadata.fingerprint != fingerprint);
        lock(&self.operations).push(format!("untrust {fingerprint}"));

        Ok(())
    }

    fn privileged_helper_status(&self) -> Result<PrivilegedHelperStatus, platform::PlatformError> {
        lock(&self.helper_status)
            .clone()
            .ok_or(platform::PlatformError::PrivilegedHelperUnavailable)
    }

    fn install_privileged_helper(
        &self,
        candidate_path: &Utf8Path,
        prepared_directory: &Utf8Path,
        expected_sha256: &str,
        helper_version: &str,
        protocol_version: u32,
    ) -> Result<platform::PrivilegedHelperInstallOutcome, platform::PlatformError> {
        let status = PrivilegedHelperStatus {
            version: helper_version.to_string(),
            protocol_version,
            owner_uid: 501,
        };
        *lock(&self.helper_status) = Some(status.clone());
        lock(&self.operations).push(format!(
            "install helper {candidate_path} prepared {prepared_directory} version {helper_version} protocol {protocol_version} sha256 {expected_sha256}"
        ));

        let mut outcome = platform::PrivilegedHelperInstallOutcome::successful(status);
        if let Some(warning) = lock(&self.helper_cleanup_warning).take() {
            outcome = outcome.with_cleanup_warning(warning);
        }

        Ok(outcome)
    }

    fn remove_privileged_helper(&self) -> Result<(), platform::PlatformError> {
        *lock(&self.helper_status) = None;
        lock(&self.operations).push("remove helper".to_string());

        Ok(())
    }

    fn artifact_manifest_url(&self) -> Option<String> {
        Some(MANIFEST_URL.to_string())
    }

    fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
        Some(&self.client)
    }

    fn target_platform(&self) -> Option<TargetPlatform> {
        Some(self.target_platform)
    }
}

#[test]
fn setup_no_path_configures_system_integrations_and_waits_for_reconciliation() -> anyhow::Result<()>
{
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_bundled_helper_metadata(&fixture)?;
    script_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let output = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    let daemon_requests = daemon.finish()?;
    let tracks = Database::open(&fixture.paths)?.managed_resource_tracks()?;
    let observed_tracks = tracks
        .iter()
        .map(|track| {
            (
                track.resource_name.as_str(),
                track.track.as_str(),
                track.desired_state,
            )
        })
        .collect::<Vec<_>>();
    let system_resolver = read_required_file(&fixture.system_resolver_path)?;
    let dns_port = Database::open(&fixture.paths)?
        .assigned_ports()?
        .into_iter()
        .find(|assignment| assignment.owner == PortOwner::Dns)
        .map(|assignment| assignment.port);
    let launch_agent = read_required_file(&fixture.daemon_registration_path)?;
    let parsed_resolver = ResolverConfig::parse(&system_resolver);
    let parsed_launch_agent = DaemonRegistrationConfig::parse(&launch_agent);

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_eq!(parsed_resolver.map(|config| config.port), dns_port);
    assert_eq!(fixture.environment.certificates().len(), 1);
    assert!(output.stdout.contains("PV setup complete"));
    assert!(daemon_requests.iter().any(|request| {
        request.contains(r#""kind":"reconcile""#) && request.contains(r#""scope":"system""#)
    }));
    assert_eq!(reconciliation_request_count(&daemon_requests), 1);
    // The manifest is fetched and the default tracks are recorded before reconciliation.
    assert_eq!(fixture.environment.text_request_count(), 1);
    assert!(read_optional_file(&fixture.paths.downloads().join("manifest.json"))?.is_some());
    assert_eq!(observed_tracks, expected_setup_tracks());
    for shim in ["php", "composer"] {
        let path = fixture.paths.bin().join(shim);
        assert_eq!(
            read_required_file(&path)?,
            format!(
                "#!/bin/sh\nexec {} shim:{shim} \"$@\"\n",
                shell_quote(&fixture.environment.current_exe.to_string_lossy())
            )
        );
        assert_eq!(file_mode(&path)?, 0o700);
    }

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            parsed_launch_agent,
            fixture.environment.operations(),
            daemon_requests,
        ));
    });

    Ok(())
}

#[test]
fn setup_preserves_default_resource_uninstall_intent() -> anyhow::Result<()> {
    for (installed_php_tracks, selected_php, expected_php) in [
        (&[][..], None, "8.5"),
        (&["8.3", "8.4"][..], None, "8.4"),
        (&["8.3", "8.4"][..], Some("8.3"), "8.3"),
    ] {
        assert_setup_preserves_resource_intent(installed_php_tracks, selected_php, expected_php)?;
    }
    Ok(())
}

fn assert_setup_preserves_resource_intent(
    installed_php_tracks: &[&str],
    selected_php: Option<&str>,
    expected_php: &str,
) -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_bundled_helper_metadata(&fixture)?;
    let setup = |manifest| -> anyhow::Result<()> {
        fixture.environment.script_manifest_text(manifest);
        let daemon = DaemonFixture::start(&fixture.paths)?;
        let output = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
        daemon.finish()?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        Ok(())
    };

    let mut expected_tracks = expected_setup_tracks_except(&[]);
    if !installed_php_tracks.is_empty() {
        expected_tracks = expected_setup_tracks_except(&["frankenphp", "php"]);
        for resource in ["frankenphp", "php"] {
            for &track in installed_php_tracks {
                expected_tracks.push((
                    resource.to_owned(),
                    track.to_owned(),
                    ManagedResourceDesiredState::Installed,
                ));
            }
        }
        expected_tracks.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        let mut database = Database::open(&fixture.paths)?;
        for (resource, track, _) in &expected_tracks {
            let version = format!("{track}.0-pv1");
            let release = fixture
                .paths
                .resources()
                .join(format!("{resource}/{track}/releases/{version}"));
            database
                .record_managed_resource_track_installed(resource, track, &version, &release)?;
            match resource.as_str() {
                "php" => write_file(&release.join("bin/php"), "fixture executable\n")?,
                "composer" => write_file(&release.join("composer.phar"), "fixture executable\n")?,
                _ => {}
            }
        }
        if let Some(track) = selected_php {
            database.record_global_php_default_track(track)?;
        }
    }

    if installed_php_tracks.is_empty() {
        script_setup_manifest(&fixture)?;
        let daemon = setup_daemon_installing_php(&fixture, expected_php)?;
        let output = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
        daemon.finish()?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    } else {
        setup(setup_manifest_json()?)?;
    }
    assert_eq!(observed_setup_tracks(&fixture.paths)?, expected_tracks);
    assert_eq!(
        Database::open(&fixture.paths)?
            .global_php_default_track()?
            .as_deref(),
        Some(expected_php)
    );
    if !installed_php_tracks.is_empty() {
        let executable = fixture.paths.resources().join(format!(
            "php/{expected_php}/releases/{expected_php}.0-pv1/bin/php"
        ));
        for shim in ["shim:php", "shim:composer"] {
            let output = run_pv(&[shim, "--version"], fixture.environment.as_ref())?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            assert_eq!(
                fixture.environment.operations().last(),
                Some(&format!("exec {executable}"))
            );
        }
    }
    Database::open(&fixture.paths)?.record_managed_resource_track_installed(
        "redis",
        "8.8",
        "8.8.0-pv1",
        &fixture
            .paths
            .resources()
            .join("redis/8.8/releases/8.8.0-pv1"),
    )?;
    let output = run_pv(
        &["redis:uninstall", "8.8", "--force", "--prune"],
        fixture.environment.as_ref(),
    )?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);

    let previous_tracks = observed_setup_tracks(&fixture.paths)?;
    for (php_default, postgres_default, redis_default) in
        [("8.5", "18", "8.8"), ("8.4", "17", "7.2")]
    {
        setup(setup_manifest_with_defaults(
            php_default,
            postgres_default,
            redis_default,
        )?)?;
        assert_eq!(observed_setup_tracks(&fixture.paths)?, previous_tracks);
        let redis = Database::open(&fixture.paths)?.managed_resource_track("redis", "8.8")?;
        assert_eq!(redis.desired_state, ManagedResourceDesiredState::Removed);
        assert!(redis.removal_force);
        assert!(redis.removal_prune);
        assert_eq!(
            Database::open(&fixture.paths)?
                .global_php_default_track()?
                .as_deref(),
            Some(expected_php)
        );
    }
    Ok(())
}

#[test]
fn setup_saves_the_older_php_track_only_after_its_pair_is_installed() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_bundled_helper_metadata(&fixture)?;
    let mut database = Database::open(&fixture.paths)?;
    for resource in ["php", "frankenphp"] {
        database.record_managed_resource_track_desired(
            resource,
            "8.4",
            ManagedResourceDesiredState::Installed,
        )?;
    }
    database.record_managed_resource_track_installed(
        "php",
        "8.4",
        "8.4.0-pv1",
        &fixture.paths.resources().join("php/8.4/releases/8.4.0-pv1"),
    )?;
    drop(database);
    script_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start_with_job(&fixture.paths, "php install", || {
        anyhow::bail!("fixture could not install the FrankenPHP artifact");
    })?;
    let failed = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    daemon.finish()?;
    assert_eq!(failed.exit_code, ExitCode::FAILURE, "{failed:?}");
    assert_eq!(
        Database::open(&fixture.paths)?.global_php_default_track()?,
        None
    );

    script_setup_manifest(&fixture)?;
    let daemon = setup_daemon_installing_php(&fixture, "8.4")?;
    let setup = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    daemon.finish()?;
    assert_eq!(setup.exit_code, ExitCode::SUCCESS, "{setup:?}");
    let database = Database::open(&fixture.paths)?;
    assert_eq!(database.global_php_default_track()?.as_deref(), Some("8.4"));
    assert!(
        database
            .managed_resource_track("frankenphp", "8.4")?
            .current_artifact_path
            .is_some()
    );
    Ok(())
}

fn setup_daemon_installing_php(fixture: &Fixture, track: &str) -> anyhow::Result<DaemonFixture> {
    let paths = fixture.paths.clone();
    for (resource, executable) in [("php", "php"), ("frankenphp", "frankenphp")] {
        let executable = paths.resources().join(format!(
            "{resource}/{track}/releases/{track}.0-pv1/bin/{executable}"
        ));
        write_file(&executable, "fixture executable\n")?;
    }
    let selector = TrackSelector::parse(track)?;
    let environment = Arc::clone(&fixture.environment);
    DaemonFixture::start_with_job(&fixture.paths, "php installed", move || {
        anyhow::ensure!(
            Database::open(&paths)?
                .global_php_default_track()?
                .is_none(),
            "setup saved PHP before the pair was installed"
        );
        ManagedResourceCommands::new(paths, MANIFEST_URL, environment.target_platform)
            .install_php_pair(selector, &environment.client)?;
        Ok(())
    })
}

#[test]
fn setup_uses_cached_manifest_with_warning_when_refresh_fails() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());

    seed_setup_manifest(&fixture)?;
    fixture
        .environment
        .script_manifest_error(ResourcesError::HttpRequestFailed {
            url: MANIFEST_URL.to_string(),
            reason: "offline".to_string(),
        });
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let output = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    let daemon_requests = daemon.finish()?;
    let database = Database::open(&fixture.paths)?;
    let tracks = database.managed_resource_tracks()?;
    let observed = tracks
        .iter()
        .map(|track| {
            (
                track.resource_name.as_str(),
                track.track.as_str(),
                track.desired_state,
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(fixture.environment.text_request_count(), 1);
    assert!(
        output
            .stderr
            .contains("warning: artifact manifest refresh failed")
    );
    assert_eq!(observed, expected_setup_tracks());
    assert!(daemon_requests.iter().any(|request| {
        request.contains(r#""kind":"reconcile""#) && request.contains(r#""scope":"system""#)
    }));

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((output, fixture.environment.operations()));
    });

    Ok(())
}

#[test]
fn setup_manifest_fetch_failure_without_cache_stops_before_system_mutation() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    fixture
        .environment
        .script_manifest_error(ResourcesError::HttpRequestFailed {
            url: MANIFEST_URL.to_string(),
            reason: "offline".to_string(),
        });

    let output = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert_eq!(fixture.environment.text_request_count(), 1);
    assert!(output.stderr.contains("artifact manifest is unavailable"));
    assert!(fixture.environment.operations().is_empty());
    assert!(read_optional_file(&fixture.system_resolver_path)?.is_none());
    assert!(fixture.environment.certificates().is_empty());
    assert_no_managed_resource_tracks(&fixture.paths)?;

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((output, fixture.environment.operations()));
    });

    Ok(())
}

#[test]
fn setup_manifest_missing_default_continues_core_setup_and_records_remaining_defaults()
-> anyhow::Result<()> {
    for (name, terminal) in [
        ("setup_manifest_missing_default_plain", false),
        ("setup_manifest_missing_default_terminal", true),
    ] {
        let tempdir = tempdir()?;
        let fixture = Fixture::new(tempdir.path());
        seed_bundled_helper_metadata(&fixture)?;
        fixture
            .environment
            .script_manifest_text(setup_manifest_json_without("mysql")?);
        if terminal {
            fixture.environment.set_terminal_surfaces(true, false, 200);
        }
        let daemon = DaemonFixture::start(&fixture.paths)?;

        let output = run_pv(
            &["setup", "--no-path", "--no-color"],
            fixture.environment.as_ref(),
        )?;
        let daemon_requests = daemon.finish()?;
        let observed = observed_setup_tracks(&fixture.paths)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
        assert_eq!(fixture.environment.text_request_count(), 1, "{name}");
        assert!(
            output
                .stdout
                .contains("artifact manifest does not include Managed Resource `mysql`"),
            "{name}"
        );
        assert!(read_optional_file(&fixture.system_resolver_path)?.is_some());
        assert_eq!(fixture.environment.certificates().len(), 1, "{name}");
        assert_eq!(observed, expected_setup_tracks_except(&["mysql"]), "{name}");
        assert_eq!(reconciliation_request_count(&daemon_requests), 1, "{name}");
        with_normalized_tempdir(tempdir.path(), || {
            assert_snapshot!(name, output.stdout);
        });
    }

    Ok(())
}

#[test]
fn setup_non_interactive_fails_before_privileged_system_changes() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    fixture.environment.set_helper_missing();

    let output = run_pv(
        &["setup", "--no-path", "--non-interactive"],
        fixture.environment.as_ref(),
    )?;

    // Without --non-interactive, a missing helper still needs confirmation first.
    script_setup_manifest(&fixture)?;
    let unconfirmed = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stderr.contains("requires macOS authentication"));
    assert_eq!(unconfirmed.exit_code, ExitCode::FAILURE);
    assert!(unconfirmed.stderr.contains("requires confirmation"));
    assert!(fixture.environment.operations().is_empty());
    assert!(read_optional_file(&fixture.system_resolver_path)?.is_none());
    assert!(fixture.environment.certificates().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((output, fixture.environment.operations()));
    });

    Ok(())
}

#[test]
fn setup_installs_missing_helper_before_system_integrations() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    fixture.environment.set_helper_missing();
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let output = run_pv(
        &["setup", "--no-path", "--yes"],
        fixture.environment.as_ref(),
    )?;
    let _daemon_requests = daemon.finish()?;
    let operations = fixture.environment.operations();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.contains("Installed privileged helper 5.0.0"));
    assert!(operations.first().is_some_and(|operation| {
        operation == &format!(
            "install helper {}/bin/pv-helper prepared {}/home/.pv/config/helper version 5.0.0 protocol 5 sha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            tempdir.path(),
            tempdir.path()
        )
    }));

    Ok(())
}

#[test]
fn setup_requires_bundled_helper_release_metadata() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    let metadata_path = Utf8Path::from_path(&fixture.environment.current_exe)
        .ok_or_else(|| anyhow::anyhow!("test executable path is not UTF-8"))?
        .with_file_name("pv-helper.json");
    state::fs::delete_file(&metadata_path)?;
    fixture.environment.set_helper_missing();

    let output = run_pv(
        &["setup", "--no-path", "--yes"],
        fixture.environment.as_ref(),
    )?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(fixture.environment.operations().is_empty());
    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!(output);
    });

    Ok(())
}

#[test]
fn setup_repairs_from_active_release_helper_metadata() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    fixture.environment.set_helper_missing();
    let helper_bytes = b"pv helper 5.1.0\n";
    let helper_sha256 = format!("{:x}", Sha256::digest(helper_bytes));
    let release_version = env!("CARGO_PKG_VERSION");
    let app_source = tempdir.path().join("release-pv");
    state::fs::write_sensitive_file(&app_source, "pv\n")?;
    let layout = state::AppReleaseLayout::new(fixture.paths.clone());
    layout.install_release_binary(release_version, &app_source)?;
    let release_helper = fixture.paths.app_release_helper(release_version);
    state::fs::write_sensitive_file(&release_helper, std::str::from_utf8(helper_bytes)?)?;
    state::fs::write_sensitive_file(
        &release_helper.with_file_name("pv-helper.json"),
        &format!(
            "{{\n  \"version\": \"5.1.0\",\n  \"protocol_version\": 5,\n  \"sha256\": \"{helper_sha256}\"\n}}\n"
        ),
    )?;
    layout.activate_release(release_version)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let output = run_pv(
        &["setup", "--no-path", "--yes"],
        fixture.environment.as_ref(),
    )?;
    let _daemon_requests = daemon.finish()?;
    let operations = fixture.environment.operations();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        operations.first(),
        Some(&format!(
            "install helper {release_helper} prepared {}/config/helper version 5.1.0 protocol 5 sha256 {helper_sha256}",
            fixture.paths.root()
        ))
    );
    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((output, operations));
    });

    Ok(())
}

#[test]
fn setup_non_interactive_fails_before_shell_profile_mutation() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new_with_shell(tempdir.path(), "/bin/zsh");
    let profile_path = fixture.paths.home().join(".zprofile");
    let resolver_config = ResolverConfig::new(35353).render();
    let generated = generate_local_ca()?;

    seed_online_setup_manifest(&fixture)?;
    write_file(&fixture.system_resolver_path, &resolver_config)?;
    write_file(&fixture.paths.ca_certificate(), &generated.certificate_pem)?;
    write_file(&fixture.paths.ca_private_key(), &generated.private_key_pem)?;
    write_file(&profile_path, "export EXISTING=1\n")?;
    lock(&fixture.environment.certificates).push(KeychainCertificate {
        metadata: generated.metadata,
        trust: KeychainTrustResult::TrustRoot,
    });

    let output = run_pv(
        &["setup", "--non-interactive"],
        fixture.environment.as_ref(),
    )?;
    let profile_after_setup = read_required_file(&profile_path)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(
        output
            .stderr
            .contains("Shell profile integration requires update")
    );
    assert_eq!(profile_after_setup, "export EXISTING=1\n");
    assert!(fixture.environment.operations().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            profile_after_setup,
            fixture.environment.operations()
        ));
    });

    Ok(())
}

#[test]
fn uninstall_preserves_user_data_by_default() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let setup = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    let _daemon_requests = daemon.finish()?;
    seed_uninstall_files(&fixture.paths)?;
    let project_path = tempdir.path().join("project-outside-pv");
    let project_env_path = project_path.join(".env");
    write_file(
        &project_env_path,
        "APP_NAME=user-project\n# >>> PV MANAGED\nAPP_URL=https://project.test\n# <<< PV MANAGED\n",
    )?;
    let dns_port_assigned = |paths: &PvPaths| -> anyhow::Result<bool> {
        Ok(Database::open(paths)?
            .assigned_ports()?
            .iter()
            .any(|assignment| assignment.owner == PortOwner::Dns))
    };
    let dns_port_assigned_after_setup = dns_port_assigned(&fixture.paths)?;

    let uninstall = run_pv(&["uninstall"], fixture.environment.as_ref())?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(dns_port_assigned_after_setup);
    assert!(!dns_port_assigned(&fixture.paths)?);
    assert!(read_optional_file(&fixture.system_resolver_path)?.is_none());
    assert!(read_optional_file(&fixture.daemon_registration_path)?.is_none());
    assert!(fixture.environment.certificates().is_empty());
    assert!(path_exists(fixture.paths.root()));
    assert!(path_exists(fixture.paths.db()));
    assert!(read_optional_file(&fixture.paths.logs().join("daemon.log"))?.is_some());
    assert!(read_optional_file(&fixture.paths.ca_certificate())?.is_some());
    assert!(read_optional_file(&fixture.paths.composer().join("cache.txt"))?.is_some());
    assert!(read_optional_file(&fixture.paths.resources().join("mysql/data.txt"))?.is_some());
    assert!(read_optional_file(&fixture.paths.bin().join("pv"))?.is_none());
    assert!(read_optional_file(&fixture.paths.run().join("runtime.json"))?.is_none());
    assert!(read_optional_file(&fixture.paths.config().join("generated.txt"))?.is_none());
    assert!(read_optional_file(&fixture.paths.downloads().join("artifact.tar"))?.is_none());
    assert_eq!(
        read_required_file(&project_env_path)?,
        "APP_NAME=user-project\n# >>> PV MANAGED\nAPP_URL=https://project.test\n# <<< PV MANAGED\n"
    );

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((uninstall, fixture.environment.operations()));
    });

    Ok(())
}

#[test]
fn uninstall_removes_rotated_openssl_cas_without_local_ca_files() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    let [current, stale, foreign, symlink] =
        seed_rotated_openssl_ca(&fixture.environment.openssl_ca_directory, &fixture.paths)?;
    let foreign_pem = state::fs::read_to_string(&foreign)?;
    state::fs::remove_file(&fixture.paths.ca_certificate())?;
    state::fs::remove_file(&fixture.paths.ca_private_key())?;

    let output = run_pv(&["uninstall"], fixture.environment.as_ref())?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!state::fs::path_entry_exists(&current)?);
    assert!(!state::fs::path_entry_exists(&stale)?);
    assert_eq!(state::fs::read_to_string(&foreign)?, foreign_pem);
    assert_eq!(
        state::fs::read_link(&symlink)?,
        fixture.paths.ca_certificate()
    );
    assert_eq!(
        fixture.environment.operations().last().map(String::as_str),
        Some("remove helper")
    );
    Ok(())
}

#[test]
fn uninstall_removes_old_helper_when_ca_trust_is_absent() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    *lock(&fixture.environment.helper_status) = Some(PrivilegedHelperStatus {
        version: PRIVILEGED_HELPER_VERSION.to_string(),
        protocol_version: HELPER_PROTOCOL_VERSION - 1,
        owner_uid: 501,
    });

    let output = run_pv(&["uninstall"], fixture.environment.as_ref())?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert_eq!(
        fixture.environment.operations().last().map(String::as_str),
        Some("remove helper")
    );
    Ok(())
}

#[test]
fn uninstall_removes_stale_ca_trust_when_local_ca_files_are_missing() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let setup = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    let _daemon_requests = daemon.finish()?;
    let trusted_before = fixture.environment.certificates();
    let fingerprint = trusted_before
        .first()
        .ok_or_else(|| anyhow::anyhow!("setup did not trust a local CA"))?
        .metadata
        .fingerprint
        .clone();

    delete_optional_file(&fixture.paths.ca_certificate())?;
    delete_optional_file(&fixture.paths.ca_private_key())?;

    let uninstall = run_pv(&["uninstall"], fixture.environment.as_ref())?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(fixture.environment.certificates().is_empty());
    assert!(
        fixture
            .environment
            .operations()
            .iter()
            .any(|operation| operation == &format!("untrust {fingerprint}"))
    );

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((uninstall, fixture.environment.operations()));
    });

    Ok(())
}

#[test]
fn uninstall_holds_exclusive_admission_through_prune_and_releases_on_return() -> anyhow::Result<()>
{
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_uninstall_files(&fixture.paths)?;
    let shared = state::RuntimeLifecycleLock::acquire_shared(&fixture.paths)?;
    let helper = state::HelperLifecycleLock::acquire(&fixture.paths)?;
    let refused = run_pv(
        &["uninstall", "--prune", "--force"],
        fixture.environment.as_ref(),
    )?;
    assert_eq!(refused.exit_code, ExitCode::FAILURE);
    assert!(fixture.environment.operations().is_empty());
    assert!(state::fs::path_entry_exists(fixture.paths.root())?);
    with_normalized_tempdir(tempdir.path(), || assert_debug_snapshot!(refused));
    drop(helper);
    drop(shared);

    let mut stdout = UninstallAdmissionProbe {
        paths: fixture.paths.clone(),
        saw_deleted_root: false,
        held_after_delete: true,
    };
    let mut stderr = Vec::new();
    let exit_code = run_with_environment(
        ["pv", "uninstall", "--prune", "--force"],
        fixture.environment.as_ref(),
        &mut stdout,
        &mut stderr,
    )?;
    assert_eq!(exit_code, ExitCode::SUCCESS);
    assert!(stdout.saw_deleted_root && stdout.held_after_delete);
    assert!(!state::fs::path_entry_exists(fixture.paths.root())?);
    let _released = state::RuntimeLifecycleLock::acquire_exclusive(&fixture.paths)?;
    Ok(())
}

struct UninstallAdmissionProbe {
    paths: PvPaths,
    saw_deleted_root: bool,
    held_after_delete: bool,
}

impl Write for UninstallAdmissionProbe {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if !state::fs::path_entry_exists(self.paths.root()).map_err(io::Error::other)? {
            self.saw_deleted_root = true;
            self.held_after_delete &= matches!(
                state::RuntimeLifecycleLock::acquire_shared(&self.paths),
                Err(StateError::CoordinationLockHeld { .. }),
            );
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn uninstall_prune_requires_confirmation_without_force() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());

    state::fs::ensure_layout(&fixture.paths)?;
    write_file(&fixture.paths.logs().join("daemon.log"), "keep me\n")?;

    let output = run_pv(&["uninstall", "--prune"], fixture.environment.as_ref())?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(path_exists(fixture.paths.root()));
    assert!(read_optional_file(&fixture.paths.logs().join("daemon.log"))?.is_some());
    assert!(fixture.environment.operations().is_empty());
    assert!(!state::fs::path_entry_exists(
        &fixture.paths.runtime_lifecycle_lock()
    )?);

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!(output);
    });

    Ok(())
}

#[test]
fn uninstall_prune_force_removes_all_pv_state() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let setup = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    let _daemon_requests = daemon.finish()?;
    seed_uninstall_files(&fixture.paths)?;

    let uninstall = run_pv(
        &["uninstall", "--prune", "--force"],
        fixture.environment.as_ref(),
    )?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(!path_exists(fixture.paths.root()));
    assert!(read_optional_file(&fixture.system_resolver_path)?.is_none());
    assert!(read_optional_file(&fixture.daemon_registration_path)?.is_none());
    assert!(fixture.environment.certificates().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((uninstall, fixture.environment.operations()));
    });

    Ok(())
}

#[test]
fn setup_yes_creates_and_uninstall_removes_shell_profile_block() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new_with_shell(tempdir.path(), "/bin/zsh");
    seed_online_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;
    let profile_path = fixture.paths.home().join(".zprofile");

    write_file(&profile_path, "export EXISTING=1\n\n")?;

    let setup = run_pv(&["setup", "--yes"], fixture.environment.as_ref())?;
    let _daemon_requests = daemon.finish()?;
    let profile_after_setup = read_required_file(&profile_path)?;

    let second_daemon = DaemonFixture::start(&fixture.paths)?;
    script_setup_manifest(&fixture)?;
    let second_setup = run_pv(
        &["setup", "--yes", "--non-interactive"],
        fixture.environment.as_ref(),
    )?;
    let _second_daemon_requests = second_daemon.finish()?;
    let profile_after_second_setup = read_required_file(&profile_path)?;

    let uninstall = run_pv(&["uninstall"], fixture.environment.as_ref())?;
    let profile_after_uninstall = read_required_file(&profile_path)?;
    let backups = shell_profile_backups(&fixture.paths.home().join(".zprofile"))?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(second_setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(profile_after_setup.contains("# >>> PV ENV"));
    assert!(profile_after_setup.contains("env --shell zsh"));
    assert_eq!(profile_after_second_setup, profile_after_setup);
    assert_eq!(profile_after_uninstall, "export EXISTING=1\n\n");
    assert!(!profile_after_uninstall.contains("# >>> PV ENV"));
    assert!(!backups.is_empty());
    assert!(
        backups
            .iter()
            .any(|backup| backup == "export EXISTING=1\n\n" || backup == &profile_after_setup)
    );

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((
            setup,
            profile_after_setup,
            second_setup,
            profile_after_second_setup,
            uninstall,
            profile_after_uninstall,
            fixture.environment.operations(),
        ));
    });

    Ok(())
}

#[test]
fn setup_continues_after_declining_shell_profile_edit() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new_with_shell(tempdir.path(), "/bin/fish");
    let profile_path = fixture.paths.home().join(".config/fish/config.fish");
    let original_profile = "set -gx EXISTING 1\n";
    write_file(&profile_path, original_profile)?;
    seed_online_setup_manifest(&fixture)?;
    fixture.environment.set_helper_missing();
    fixture.environment.set_terminal_surfaces(true, true, 200);
    *lock(&fixture.environment.prompts) = Some(ScriptedPrompts::new([
        Step::Accept,
        Step::Answer(Answer::Confirmed(false)),
    ]));
    let daemon = DaemonFixture::start(&fixture.paths)?;

    let setup = run_pv(&["setup", "--no-color"], fixture.environment.as_ref())?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS, "{setup:?}");
    assert_eq!(reconciliation_request_count(&daemon.finish()?), 1);
    assert_eq!(read_required_file(&profile_path)?, original_profile);
    assert!(shell_profile_backups(&profile_path)?.is_empty());
    with_normalized_tempdir(tempdir.path(), || {
        assert_snapshot!(setup.stdout);
    });

    Ok(())
}

#[test]
fn setup_and_uninstall_on_a_terminal_render_flows() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new_with_shell(tempdir.path(), "/bin/zsh");
    seed_online_setup_manifest(&fixture)?;
    let daemon = DaemonFixture::start(&fixture.paths)?;
    write_file(
        &fixture.paths.home().join(".zprofile"),
        "export EXISTING=1\n",
    )?;
    // Wide enough that no row wraps, so wrap points never depend on how long
    // this machine's temp path is.
    *lock(&fixture.environment.terminal_width) = Some(200);

    let setup = run_pv(
        &["setup", "--yes", "--no-color"],
        fixture.environment.as_ref(),
    )?;
    let _daemon_requests = daemon.finish()?;
    let uninstall = run_pv(&["uninstall", "--no-color"], fixture.environment.as_ref())?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    with_normalized_tempdir(tempdir.path(), || {
        assert_snapshot!("setup_on_a_terminal", setup.stdout);
        assert_snapshot!("uninstall_on_a_terminal", uninstall.stdout);
        assert_snapshot!("uninstall_on_a_terminal_stderr", uninstall.stderr);
    });

    Ok(())
}

#[test]
fn setup_stops_at_a_failed_required_step_on_both_surfaces() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    write_file(&fixture.system_resolver_path, "nameserver 192.0.2.1\n")?;

    let plain = run_pv(&["setup", "--no-path"], fixture.environment.as_ref())?;
    script_setup_manifest(&fixture)?;
    *lock(&fixture.environment.terminal_width) = Some(200);
    let decorated = run_pv(
        &["setup", "--no-path", "--no-color"],
        fixture.environment.as_ref(),
    )?;

    assert_eq!(plain.exit_code, ExitCode::FAILURE);
    assert_eq!(decorated.exit_code, ExitCode::FAILURE);
    with_normalized_tempdir(tempdir.path(), || {
        assert_snapshot!("setup_stops_at_a_failed_required_step_plain", plain.stdout);
        assert_snapshot!("setup_stops_at_a_failed_required_step", decorated.stdout);
        assert_snapshot!(
            "setup_stops_at_a_failed_required_step_stderr",
            format!("plain:\n{}decorated:\n{}", plain.stderr, decorated.stderr)
        );
    });

    Ok(())
}

#[derive(Debug)]
struct Fixture {
    paths: PvPaths,
    daemon_registration_path: camino::Utf8PathBuf,
    system_resolver_path: camino::Utf8PathBuf,
    environment: Arc<TestEnvironment>,
}

impl Fixture {
    fn new(root: &Utf8Path) -> Self {
        Self::new_inner(root, None, TargetPlatform::DarwinArm64)
    }

    fn new_with_shell(root: &Utf8Path, shell: &str) -> Self {
        Self::new_inner(
            root,
            Some(OsString::from(shell)),
            TargetPlatform::DarwinArm64,
        )
    }

    fn new_inner(
        root: &Utf8Path,
        shell: Option<OsString>,
        target_platform: TargetPlatform,
    ) -> Self {
        let home = root.join("home");
        let current_dir = root.join("work");
        let current_exe = root.join("bin/pv");
        let paths = PvPaths::for_home(&home);
        let daemon_registration_path =
            root.join("Library/LaunchAgents/com.prvious.pv.daemon.plist");
        let system_resolver_path = root.join("etc/resolver/test");
        let environment = Arc::new(TestEnvironment::new(
            TestEnvironmentPaths {
                home: &home,
                current_dir: &current_dir,
                current_exe: &current_exe,
                daemon_registration_path: &daemon_registration_path,
                resolver_path: &system_resolver_path,
            },
            shell,
            target_platform,
        ));

        Self {
            paths,
            daemon_registration_path,
            system_resolver_path,
            environment,
        }
    }
}

#[derive(Debug)]
struct DaemonFixture {
    requests: Arc<Mutex<Vec<String>>>,
    thread: thread::JoinHandle<anyhow::Result<()>>,
}

impl DaemonFixture {
    fn start(paths: &PvPaths) -> anyhow::Result<Self> {
        Self::start_with_summary(paths, "stub job completed")
    }

    fn start_with_summary(paths: &PvPaths, summary: &str) -> anyhow::Result<Self> {
        Self::start_with_job(paths, summary, || Ok(()))
    }

    fn start_with_job(
        paths: &PvPaths,
        summary: &str,
        job: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        state::fs::ensure_layout(paths)?;
        delete_optional_file(&paths.daemon_socket())?;
        let listener = UnixListener::bind(paths.daemon_socket().as_std_path())?;

        listener.set_nonblocking(true)?;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let thread_requests = Arc::clone(&requests);
        let summary = summary.to_owned();
        let thread = spawn_daemon_fixture_thread(move || {
            loop {
                let (mut stream, _address) = accept_with_timeout(&listener)?;
                let mut request = String::new();
                let mut reader = BufReader::new(stream.try_clone()?);

                reader.read_line(&mut request)?;
                if request.trim().is_empty() {
                    continue;
                }

                lock(&thread_requests).push(request.trim().to_string());

                if request.contains(r#""command":"health""#) {
                    if let Err(error) = write_daemon_line(
                        &mut stream,
                        json!({
                            "type": "response",
                            "protocol_version": daemon::PROTOCOL_VERSION,
                            "status": "ok",
                            "message": "daemon healthy",
                        }),
                    ) {
                        if error.kind() == io::ErrorKind::BrokenPipe {
                            continue;
                        }

                        return Err(error.into());
                    }

                    continue;
                }

                write_daemon_line(
                    &mut stream,
                    json!({
                        "type": "response",
                        "protocol_version": daemon::PROTOCOL_VERSION,
                        "status": "accepted",
                        "message": "job accepted",
                        "job_id": "job_setup_1",
                    }),
                )?;
                write_daemon_line(
                    &mut stream,
                    json!({
                        "type": "job_started",
                        "job_id": "job_setup_1",
                        "kind": "reconcile",
                        "scope": "system",
                    }),
                )?;
                write_daemon_line(
                    &mut stream,
                    json!({
                        "type": "progress",
                        "job_id": "job_setup_1",
                        "message": "stub job completed without reconciliation work",
                    }),
                )?;
                let completed = match job() {
                    Ok(()) => json!({
                        "type": "job_completed",
                        "job_id": "job_setup_1",
                        "summary": summary,
                    }),
                    Err(error) => json!({
                        "type": "job_failed",
                        "job_id": "job_setup_1",
                        "error": error.to_string(),
                    }),
                };
                write_daemon_line(&mut stream, completed)?;

                break;
            }

            Ok(())
        });

        Ok(Self { requests, thread })
    }

    fn finish(self) -> anyhow::Result<Vec<String>> {
        self.thread
            .join()
            .map_err(|_error| anyhow::anyhow!("daemon fixture thread panicked"))??;

        Ok(lock(&self.requests).clone())
    }
}

fn reconciliation_request_count(requests: &[String]) -> usize {
    requests
        .iter()
        .filter(|request| {
            request.contains(r#""kind":"reconcile""#) && request.contains(r#""scope":"system""#)
        })
        .count()
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI setup tests run a synchronous fixture daemon on a short-lived thread"
)]
fn spawn_daemon_fixture_thread(
    operation: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> thread::JoinHandle<anyhow::Result<()>> {
    thread::spawn(operation)
}

fn seed_uninstall_files(paths: &PvPaths) -> anyhow::Result<()> {
    write_file(&paths.logs().join("daemon.log"), "log\n")?;
    write_file(&paths.composer().join("cache.txt"), "composer\n")?;
    write_file(&paths.resources().join("mysql/data.txt"), "resource data\n")?;
    write_file(&paths.bin().join("pv"), "binary\n")?;
    write_file(&paths.run().join("runtime.json"), "{}\n")?;
    write_file(&paths.config().join("generated.txt"), "generated\n")?;
    write_file(&paths.downloads().join("artifact.tar"), "download\n")?;

    Ok(())
}

fn seed_setup_manifest(fixture: &Fixture) -> anyhow::Result<()> {
    state::fs::ensure_layout(&fixture.paths)?;
    state::fs::write_sensitive_file(
        &fixture.paths.downloads().join("manifest.json"),
        &setup_manifest_json()?,
    )?;
    seed_bundled_helper_metadata(fixture)?;

    Ok(())
}

fn seed_online_setup_manifest(fixture: &Fixture) -> anyhow::Result<()> {
    seed_setup_manifest(fixture)?;
    script_setup_manifest(fixture)?;

    Ok(())
}

fn seed_bundled_helper_metadata(fixture: &Fixture) -> anyhow::Result<()> {
    let path = Utf8Path::from_path(&fixture.environment.current_exe)
        .ok_or_else(|| anyhow::anyhow!("test executable path is not UTF-8"))?
        .with_file_name("pv-helper.json");
    write_file(
        &path,
        "{\n  \"version\": \"5.0.0\",\n  \"protocol_version\": 5,\n  \"sha256\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n}\n",
    )
}

fn script_setup_manifest(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .environment
        .script_manifest_text(setup_manifest_json()?);

    Ok(())
}

fn setup_manifest_json() -> anyhow::Result<String> {
    setup_manifest_with_defaults("8.5", "18", "8.8")
}

fn setup_manifest_with_defaults(
    php_default: &str,
    postgres_default: &str,
    redis_default: &str,
) -> anyhow::Result<String> {
    setup_manifest_json_with_resources([
        setup_manifest_resource("caddy", "2"),
        setup_manifest_resource_with_tracks("frankenphp", php_default, &["8.3", "8.4", "8.5"]),
        setup_manifest_resource_with_tracks("php", php_default, &["8.3", "8.4", "8.5"]),
        setup_manifest_resource("mysql", "8.4"),
        setup_manifest_resource("postgres", postgres_default),
        setup_manifest_resource("redis", redis_default),
        setup_manifest_resource("mailpit", "1"),
        setup_manifest_resource("rustfs", "1"),
        setup_manifest_resource("composer", "2"),
    ])
}

fn setup_manifest_json_without(resource_name: &str) -> anyhow::Result<String> {
    let resources = [
        setup_manifest_resource("caddy", "2"),
        setup_manifest_resource_with_tracks("frankenphp", "8.5", &["8.3", "8.4", "8.5"]),
        setup_manifest_resource_with_tracks("php", "8.5", &["8.3", "8.4", "8.5"]),
        setup_manifest_resource("mysql", "8.4"),
        setup_manifest_resource("postgres", "18"),
        setup_manifest_resource("redis", "8.8"),
        setup_manifest_resource("mailpit", "1"),
        setup_manifest_resource("rustfs", "1"),
        setup_manifest_resource("composer", "2"),
    ]
    .into_iter()
    .filter(|resource| {
        resource.get("name").and_then(serde_json::Value::as_str) != Some(resource_name)
    });

    setup_manifest_json_with_resources(resources)
}

fn setup_manifest_json_with_resources(
    resources: impl IntoIterator<Item = serde_json::Value>,
) -> anyhow::Result<String> {
    Ok(serde_json::to_string(&json!({
        "schema_version": 1,
        "minimum_pv_version": "0.1.0",
        "resources": resources.into_iter().collect::<Vec<_>>(),
    }))?)
}

fn setup_manifest_resource(name: &str, track: &str) -> serde_json::Value {
    setup_manifest_resource_with_tracks(name, track, &[track])
}

fn setup_manifest_resource_with_tracks(
    name: &str,
    default_track: &str,
    tracks: &[&str],
) -> serde_json::Value {
    setup_manifest_resource_with_tracks_and_platforms(
        name,
        default_track,
        tracks,
        &["darwin-arm64"],
    )
}

fn setup_manifest_resource_with_tracks_and_platforms(
    name: &str,
    default_track: &str,
    tracks: &[&str],
    platforms: &[&str],
) -> serde_json::Value {
    json!({
        "name": name,
        "default_track": default_track,
        "tracks": tracks
            .iter()
            .map(|track| json!({
                "name": track,
                "artifacts": platforms
                    .iter()
                    .map(|platform| json!({
                        "artifact_version": format!("{track}.0-pv1"),
                        "upstream_version": format!("{track}.0"),
                        "pv_build_revision": "pv1",
                        "platform": platform,
                        "url": format!(
                            "https://artifacts.example.test/{name}-{track}.0-pv1-{platform}.tar.gz"
                        ),
                        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "size": 12345,
                        "published_at": "2026-05-26T14:30:00Z"
                    }))
                    .collect::<Vec<_>>()
            }))
            .collect::<Vec<_>>()
    })
}

fn expected_setup_tracks() -> Vec<(&'static str, &'static str, ManagedResourceDesiredState)> {
    vec![
        ("caddy", "2", ManagedResourceDesiredState::Installed),
        ("composer", "2", ManagedResourceDesiredState::Installed),
        ("frankenphp", "8.5", ManagedResourceDesiredState::Installed),
        ("mailpit", "1", ManagedResourceDesiredState::Installed),
        ("mysql", "8.4", ManagedResourceDesiredState::Installed),
        ("php", "8.5", ManagedResourceDesiredState::Installed),
        ("postgres", "18", ManagedResourceDesiredState::Installed),
        ("redis", "8.8", ManagedResourceDesiredState::Installed),
        ("rustfs", "1", ManagedResourceDesiredState::Installed),
    ]
}

fn expected_setup_tracks_except(
    resource_names: &[&str],
) -> Vec<(String, String, ManagedResourceDesiredState)> {
    expected_setup_tracks()
        .into_iter()
        .filter(|(resource_name, _, _)| !resource_names.contains(resource_name))
        .map(|(resource_name, track, desired_state)| {
            (resource_name.to_string(), track.to_string(), desired_state)
        })
        .collect()
}

fn observed_setup_tracks(
    paths: &PvPaths,
) -> anyhow::Result<Vec<(String, String, ManagedResourceDesiredState)>> {
    Ok(Database::open(paths)?
        .managed_resource_tracks()?
        .iter()
        .map(|track| {
            (
                track.resource_name.as_str().to_string(),
                track.track.as_str().to_string(),
                track.desired_state,
            )
        })
        .collect())
}

fn accept_with_timeout(
    listener: &UnixListener,
) -> anyhow::Result<(UnixStream, std::os::unix::net::SocketAddr)> {
    let deadline = real::now() + Duration::from_secs(5);

    loop {
        match listener.accept() {
            Ok((stream, address)) => {
                stream.set_nonblocking(false)?;

                return Ok((stream, address));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && real::now() < deadline => {
                clock::poll_blocking(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                anyhow::bail!("daemon fixture did not receive a request")
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn write_daemon_line(stream: &mut UnixStream, value: serde_json::Value) -> io::Result<()> {
    writeln!(stream, "{value}")
}

fn read_required_file(path: &Utf8Path) -> anyhow::Result<String> {
    read_optional_file(path)?
        .ok_or_else(|| anyhow::anyhow!("expected fixture file to exist: {path}"))
}

fn read_optional_file(path: &Utf8Path) -> anyhow::Result<Option<String>> {
    match state::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn write_file(path: &Utf8Path, content: &str) -> anyhow::Result<()> {
    state::fs::write_sensitive_file(path, content)?;

    Ok(())
}

fn delete_optional_file(path: &Utf8Path) -> anyhow::Result<()> {
    match state::fs::delete_file(path) {
        Ok(()) => Ok(()),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn assert_no_managed_resource_tracks(paths: &PvPaths) -> anyhow::Result<()> {
    let Some(database) = Database::open_read_only(paths)? else {
        return Ok(());
    };

    assert!(database.managed_resource_tracks()?.is_empty());

    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn path_exists(path: &Utf8Path) -> bool {
    path.exists()
}

fn shell_profile_backups(profile_path: &Utf8Path) -> anyhow::Result<Vec<String>> {
    let Some(parent) = profile_path.parent() else {
        return Ok(Vec::new());
    };
    let Some(file_name) = profile_path.file_name() else {
        return Ok(Vec::new());
    };

    let mut backups = Vec::new();
    for entry in parent.read_dir_utf8()? {
        let entry = entry?;
        let entry_file_name = entry.file_name();
        if entry_file_name.starts_with(&format!("{file_name}."))
            && entry_file_name.ends_with(".pv.bak")
        {
            backups.push(read_required_file(entry.path())?);
        }
    }
    backups.sort();

    Ok(backups)
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI setup tests inspect shim executable permissions"
)]
fn file_mode(path: &Utf8Path) -> anyhow::Result<u32> {
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'\''"#))
}

fn with_normalized_tempdir(tempdir: &Utf8Path, assertion: impl FnOnce()) {
    let mut settings = insta::Settings::clone_current();
    settings.add_filter(tempdir.as_str(), "<tempdir>");
    settings.add_filter("/private<tempdir>", "<tempdir>");
    settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
    settings.add_filter(
        r"DNS resolver port: [0-9]+",
        "DNS resolver port: <dns-port>",
    );
    settings.add_filter(r"on port [0-9]+", "on port <dns-port>");
    settings.add_filter(
        r"\.zprofile\.[0-9]+\.pv\.bak",
        ".zprofile.<timestamp>.pv.bak",
    );
    settings.bind(assertion);
}
