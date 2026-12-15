#![cfg(target_os = "macos")]

use std::ffi::OsString;
use std::fs::Permissions;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Mutex, MutexGuard};

use crate::support::daemon_fixture::run_with_daemon_fixture;
use crate::support::prompts::{ScriptedPrompts, Step};
use crate::support::{RunOutput, TestCommand, run_pv, seed_rotated_openssl_ca, tempdir_settings};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use cli::{Answer, Environment, Prompt, run_with_environment};
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::{
    DAEMON_REGISTRATION_LABEL, DaemonRegistrationConfig, HELPER_PROTOCOL_VERSION,
    KeychainCertificate, KeychainTrustResult, LocalCaMetadata, LowPortInspection, LowPortState,
    PRIVILEGED_HELPER_VERSION, PrivilegedHelperStatus, ResolverConfig, ResolverFileState,
};
use protocol::{DaemonCommand, DaemonEvent, DaemonRequest, DaemonResponse};
use pv_fake::{seed_local_ca, write_fixture};
use resources::testing::{
    FixtureArtifact, ScriptedClient, manifest_resource, manifest_track, manifest_with_resources,
};
use resources::{
    ManagedResourceCommands, NoDownloadProgress, ResourceHttpClient, ResourcesError,
    TargetPlatform, TrackSelector,
};
use sha2::{Digest, Sha256};
use state::{
    Database, ManagedResourceDesiredState, MonitorReservation, PortOwner, PvPaths, StateError,
};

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
        let output = run_pv(arguments, &fixture)?;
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
        write_fixture(&database_file, "18\n")?;

        let (lock_contents, reservation) = if has_postmaster_lock {
            let contents = format!(
                "{}\n{data}\n{}\n",
                std::process::id(),
                platform::current_boot_time_secs()?
            );
            write_fixture(&lock, &contents)?;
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
            let output = run_pv(arguments, &fixture)?;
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
                let output = run_pv(arguments, &fixture)?;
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
        let output = run_pv(arguments, &fixture)?;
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
struct Fixture {
    paths: PvPaths,
    current_dir: Utf8PathBuf,
    current_exe: Utf8PathBuf,
    daemon_registration_path: Utf8PathBuf,
    system_resolver_path: Utf8PathBuf,
    openssl_ca_directory: Utf8PathBuf,
    shell: Option<OsString>,
    certificates: Mutex<Vec<KeychainCertificate>>,
    operations: Mutex<Vec<String>>,
    client: ScriptedClient,
    helper_status: Mutex<Option<PrivilegedHelperStatus>>,
    helper_cleanup_warning: Mutex<Option<String>>,
    terminal_width: Mutex<Option<usize>>,
    terminal_surfaces: Mutex<Option<(bool, bool)>>,
    prompts: Mutex<Option<ScriptedPrompts>>,
}

impl Fixture {
    fn new(root: &Utf8Path) -> Self {
        Self {
            paths: PvPaths::for_home(root.join("home")),
            current_dir: root.join("work"),
            current_exe: root.join("bin/pv"),
            daemon_registration_path: root.join("Library/LaunchAgents/com.prvious.pv.daemon.plist"),
            system_resolver_path: root.join("etc/resolver/test"),
            openssl_ca_directory: root.join("home/etc/ssl/certs"),
            shell: None,
            certificates: Mutex::new(Vec::new()),
            operations: Mutex::new(Vec::new()),
            client: ScriptedClient::default(),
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

    fn new_with_shell(root: &Utf8Path, shell: &str) -> Self {
        Self {
            shell: Some(shell.into()),
            ..Self::new(root)
        }
    }

    fn operations(&self) -> Vec<String> {
        lock(&self.operations).clone()
    }

    fn certificates(&self) -> Vec<KeychainCertificate> {
        lock(&self.certificates).clone()
    }

    fn set_helper_missing(&self) {
        *lock(&self.helper_status) = None;
    }

    fn set_terminal_surfaces(&self, stdout: bool, stderr: bool, width: usize) {
        *lock(&self.terminal_surfaces) = Some((stdout, stderr));
        *lock(&self.terminal_width) = Some(width);
    }
}

impl Environment for Fixture {
    fn var_os(&self, key: &str) -> Option<OsString> {
        if key == "SHELL" {
            self.shell.clone()
        } else {
            None
        }
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.paths.home().as_std_path().to_owned())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.current_dir.clone().into_std_path_buf())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(self.current_exe.clone().into_std_path_buf())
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

    fn exec(
        &self,
        program: &Path,
        _args: &[String],
        _env: &[(OsString, OsString)],
    ) -> io::Result<ExitCode> {
        lock(&self.operations).push(format!("exec {}", program.display()));
        Ok(ExitCode::SUCCESS)
    }

    fn daemon_registration_path(&self) -> PathBuf {
        self.daemon_registration_path.clone().into_std_path_buf()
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

    fn inspect_system_resolver(&self, expected: Option<&ResolverConfig>) -> ResolverFileState {
        platform::inspect_resolver_file(&self.system_resolver_path, expected)
    }

    fn apply_system_resolver(&self, port: u16) -> Result<(), platform::PlatformError> {
        write_fixture(
            &self.system_resolver_path,
            &ResolverConfig::new(port).render(),
        )
        .map_err(|error| platform::PlatformError::SystemIntegration(error.to_string()))?;
        lock(&self.operations).push("apply resolver".to_owned());
        Ok(())
    }

    fn remove_system_resolver(&self) -> Result<(), platform::PlatformError> {
        state::fs::remove_file_if_exists(&self.system_resolver_path)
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

    fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
        Some(&self.client)
    }

    fn target_platform(&self) -> resources::Result<TargetPlatform> {
        Ok(TargetPlatform::DarwinArm64)
    }
}

#[test]
fn setup_no_path_configures_system_integrations_and_waits_for_reconciliation() -> anyhow::Result<()>
{
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_bundled_helper_metadata(&fixture)?;
    script_setup_manifest(&fixture);

    let (output, daemon_requests) = fixture.setup(&["setup", "--no-path"])?;
    let observed_tracks = observed_setup_tracks(&fixture.paths)?;
    let system_resolver = state::fs::read_to_string(&fixture.system_resolver_path)?;
    let dns_port = Database::open(&fixture.paths)?
        .assigned_ports()?
        .into_iter()
        .find(|assignment| assignment.owner == PortOwner::Dns)
        .map(|assignment| assignment.port);
    let launch_agent = state::fs::read_to_string(&fixture.daemon_registration_path)?;
    let parsed_resolver = ResolverConfig::parse(&system_resolver);
    let parsed_launch_agent = DaemonRegistrationConfig::parse(&launch_agent);

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_eq!(parsed_resolver.map(|config| config.port), dns_port);
    assert_eq!(fixture.certificates().len(), 1);
    assert!(output.stdout.contains("PV setup complete"));
    // The manifest is fetched and the default tracks are recorded before reconciliation.
    assert_eq!(fixture.client.text_request_count(), 1);
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.downloads().join("manifest.json"))?
            .is_some()
    );
    assert_eq!(observed_tracks, expected_setup_tracks_except(&[]));
    let executable = &fixture.current_exe;
    fs_err::write(executable, "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 37\n")?;
    fs_err::set_permissions(executable, Permissions::from_mode(0o700))?;
    for shim in ["php", "composer"] {
        let path = fixture.paths.bin().join(shim);
        assert_eq!(fs_err::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        let result = TestCommand::new(path)
            .args(["--version", "a b", "", "$HOME", "*"])
            .output()?;
        assert_eq!(result.status.code(), Some(37), "{result:?}");
        assert_eq!(
            String::from_utf8(result.stdout)?,
            format!("shim:{shim}\n--version\na b\n\n$HOME\n*\n")
        );
    }

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            parsed_launch_agent,
            fixture.operations(),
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
        fixture.client.queue_text(Ok(manifest));
        let (output, _) = fixture.setup(&["setup", "--no-path"])?;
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
                "php" => write_fixture(&release.join("bin/php"), "fixture executable\n")?,
                "composer" => {
                    write_fixture(&release.join("composer.phar"), "fixture executable\n")?
                }
                _ => {}
            }
        }
        if let Some(track) = selected_php {
            database.record_global_php_default_track(track)?;
        }
    }

    if installed_php_tracks.is_empty() {
        script_setup_manifest(&fixture);
        let output = setup_installing_php(&fixture, expected_php)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    } else {
        setup(setup_manifest_json())?;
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
            let output = run_pv(&[shim, "--version"], &fixture)?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            assert_eq!(
                fixture.operations().last(),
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
    let output = run_pv(&["redis:uninstall", "8.8", "--force", "--prune"], &fixture)?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);

    let previous_tracks = observed_setup_tracks(&fixture.paths)?;
    for (php_default, postgres_default, redis_default) in
        [("8.5", "18", "8.8"), ("8.4", "17", "7.2")]
    {
        setup(manifest_with_resources(&setup_resources(
            php_default,
            postgres_default,
            redis_default,
        )))?;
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
    script_setup_manifest(&fixture);
    let (failed, _) = fixture.setup_with_job(&["setup", "--no-path"], "php install", || {
        anyhow::bail!("fixture could not install the FrankenPHP artifact");
    })?;
    assert_eq!(failed.exit_code, ExitCode::FAILURE, "{failed:?}");
    assert_eq!(
        Database::open(&fixture.paths)?.global_php_default_track()?,
        None
    );

    script_setup_manifest(&fixture);
    let setup = setup_installing_php(&fixture, "8.4")?;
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

fn setup_installing_php(fixture: &Fixture, track: &str) -> anyhow::Result<RunOutput> {
    let paths = fixture.paths.clone();
    for (resource, executable) in [("php", "php"), ("frankenphp", "frankenphp")] {
        let executable = paths.resources().join(format!(
            "{resource}/{track}/releases/{track}.0-pv1/bin/{executable}"
        ));
        write_fixture(&executable, "fixture executable\n")?;
    }
    let selector = TrackSelector::parse(track)?;
    let (output, _) = fixture.setup_with_job(&["setup", "--no-path"], "php installed", || {
        anyhow::ensure!(
            Database::open(&paths)?
                .global_php_default_track()?
                .is_none(),
            "setup saved PHP before the pair was installed"
        );
        ManagedResourceCommands::new(
            paths,
            resources::default_artifact_manifest_url(),
            fixture.target_platform()?,
        )
        .install_php_pair(selector, &fixture.client, &NoDownloadProgress)?;
        Ok(())
    })?;
    Ok(output)
}

#[test]
fn setup_offline_requires_a_cached_manifest_before_changing_the_system() -> anyhow::Result<()> {
    for (name, cached) in [
        (
            "setup_uses_cached_manifest_with_warning_when_refresh_fails",
            true,
        ),
        (
            "setup_manifest_fetch_failure_without_cache_stops_before_system_mutation",
            false,
        ),
    ] {
        let tempdir = tempdir()?;
        let fixture = Fixture::new(tempdir.path());
        let url = resources::default_artifact_manifest_url();
        fixture
            .client
            .queue_text(Err(ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "offline".to_string(),
            }));
        let args = &["setup", "--no-path"];
        let mut output = if cached {
            seed_setup_manifest(&fixture)?;
            let (output, _) = fixture.setup(args)?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS);
            assert_eq!(
                observed_setup_tracks(&fixture.paths)?,
                expected_setup_tracks_except(&[])
            );
            output
        } else {
            let output = run_pv(args, &fixture)?;
            assert_eq!(output.exit_code, ExitCode::FAILURE);
            assert!(fixture.operations().is_empty());
            assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_none());
            assert!(fixture.certificates().is_empty());
            assert_no_managed_resource_tracks(&fixture.paths)?;
            output
        };
        assert_eq!(fixture.client.text_requests(), [url]);
        output.stderr = output.stderr.replace(url, "<artifact-manifest>");
        with_normalized_tempdir(tempdir.path(), || {
            assert_debug_snapshot!(name, (output, fixture.operations()));
        });
    }
    Ok(())
}

#[test]
fn setup_manifest_missing_default_continues_core_setup_and_records_remaining_defaults()
-> anyhow::Result<()> {
    for (name, terminal, missing) in [
        ("setup_manifest_missing_default_plain", false, "mysql"),
        ("setup_manifest_missing_default_terminal", true, "mysql"),
        ("setup_manifest_missing_php_pair", false, "php"),
    ] {
        let tempdir = tempdir()?;
        let fixture = Fixture::new(tempdir.path());
        seed_bundled_helper_metadata(&fixture)?;
        let mut resources = setup_resources("8.5", "18", "8.8");
        resources.retain(|resource| resource["name"] != missing);
        fixture
            .client
            .queue_text(Ok(manifest_with_resources(&resources)));
        if terminal {
            fixture.set_terminal_surfaces(true, false, 200);
        }

        let (output, _) = fixture.setup(&["setup", "--no-path", "--no-color"])?;
        let observed = observed_setup_tracks(&fixture.paths)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
        assert_eq!(fixture.client.text_request_count(), 1, "{name}");
        assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_some());
        assert_eq!(fixture.certificates().len(), 1, "{name}");
        let excluded = if missing == "php" {
            &["php", "frankenphp"][..]
        } else {
            &["mysql"][..]
        };
        assert_eq!(observed, expected_setup_tracks_except(excluded), "{name}");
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
    fixture.set_helper_missing();

    let output = run_pv(&["setup", "--no-path", "--non-interactive"], &fixture)?;

    // Without --non-interactive, a missing helper still needs confirmation first.
    script_setup_manifest(&fixture);
    let unconfirmed = run_pv(&["setup", "--no-path"], &fixture)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stderr.contains("requires macOS authentication"));
    assert_eq!(unconfirmed.exit_code, ExitCode::FAILURE);
    assert!(unconfirmed.stderr.contains("requires confirmation"));
    assert!(fixture.operations().is_empty());
    assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_none());
    assert!(fixture.certificates().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((output, fixture.operations()));
    });

    Ok(())
}

#[test]
fn setup_installs_missing_helper_before_system_integrations() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;
    fixture.set_helper_missing();

    let (output, _) = fixture.setup(&["setup", "--no-path", "--yes"])?;
    let operations = fixture.operations();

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
    let metadata_path = fixture.current_exe.with_file_name("pv-helper.json");
    state::fs::remove_file(&metadata_path)?;
    fixture.set_helper_missing();

    let output = run_pv(&["setup", "--no-path", "--yes"], &fixture)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(fixture.operations().is_empty());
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
    fixture.set_helper_missing();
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

    let (output, _) = fixture.setup(&["setup", "--no-path", "--yes"])?;
    let operations = fixture.operations();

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

    seed_online_setup_manifest(&fixture)?;
    write_fixture(&fixture.system_resolver_path, &resolver_config)?;
    let generated = seed_local_ca(&fixture.paths)?;
    write_fixture(&profile_path, "export EXISTING=1\n")?;
    lock(&fixture.certificates).push(KeychainCertificate {
        metadata: generated.metadata,
        trust: KeychainTrustResult::TrustRoot,
    });

    let output = run_pv(&["setup", "--non-interactive"], &fixture)?;
    let profile_after_setup = state::fs::read_to_string(&profile_path)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(
        output
            .stderr
            .contains("Shell profile integration requires update")
    );
    assert_eq!(profile_after_setup, "export EXISTING=1\n");
    assert!(fixture.operations().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((output, profile_after_setup, fixture.operations()));
    });

    Ok(())
}

#[test]
fn uninstall_preserves_user_data_by_default() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;

    let (setup, _) = fixture.setup(&["setup", "--no-path"])?;
    seed_uninstall_files(&fixture.paths)?;
    let project_path = tempdir.path().join("project-outside-pv");
    let project_env_path = project_path.join(".env");
    write_fixture(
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

    let uninstall = run_pv(&["uninstall"], &fixture)?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(dns_port_assigned_after_setup);
    assert!(!dns_port_assigned(&fixture.paths)?);
    assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_none());
    assert!(state::fs::read_optional_to_string(&fixture.daemon_registration_path)?.is_none());
    assert!(fixture.certificates().is_empty());
    assert!(fixture.paths.root().exists());
    assert!(fixture.paths.db().exists());
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.logs().join("daemon.log"))?.is_some()
    );
    assert!(state::fs::read_optional_to_string(&fixture.paths.ca_certificate())?.is_some());
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.composer().join("cache.txt"))?.is_some()
    );
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.resources().join("mysql/data.txt"))?
            .is_some()
    );
    assert!(state::fs::read_optional_to_string(&fixture.paths.bin().join("pv"))?.is_none());
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.run().join("runtime.json"))?.is_none()
    );
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.config().join("generated.txt"))?
            .is_none()
    );
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.downloads().join("artifact.tar"))?
            .is_none()
    );
    assert_eq!(
        state::fs::read_to_string(&project_env_path)?,
        "APP_NAME=user-project\n# >>> PV MANAGED\nAPP_URL=https://project.test\n# <<< PV MANAGED\n"
    );

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((uninstall, fixture.operations()));
    });

    Ok(())
}

#[test]
fn uninstall_removes_rotated_openssl_cas_without_local_ca_files() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    let [current, stale, foreign, symlink] =
        seed_rotated_openssl_ca(&fixture.openssl_ca_directory, &fixture.paths)?;
    let foreign_pem = state::fs::read_to_string(&foreign)?;
    state::fs::remove_file(&fixture.paths.ca_certificate())?;
    state::fs::remove_file(&fixture.paths.ca_private_key())?;

    let output = run_pv(&["uninstall"], &fixture)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!state::fs::path_entry_exists(&current)?);
    assert!(!state::fs::path_entry_exists(&stale)?);
    assert_eq!(state::fs::read_to_string(&foreign)?, foreign_pem);
    assert_eq!(
        state::fs::read_link(&symlink)?,
        fixture.paths.ca_certificate()
    );
    assert_eq!(
        fixture.operations().last().map(String::as_str),
        Some("remove helper")
    );
    Ok(())
}

#[test]
fn uninstall_removes_old_helper_when_ca_trust_is_absent() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    *lock(&fixture.helper_status) = Some(PrivilegedHelperStatus {
        version: PRIVILEGED_HELPER_VERSION.to_string(),
        protocol_version: HELPER_PROTOCOL_VERSION - 1,
        owner_uid: 501,
    });

    let output = run_pv(&["uninstall"], &fixture)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert_eq!(
        fixture.operations().last().map(String::as_str),
        Some("remove helper")
    );
    Ok(())
}

#[test]
fn uninstall_removes_stale_ca_trust_when_local_ca_files_are_missing() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new(tempdir.path());
    seed_online_setup_manifest(&fixture)?;

    let (setup, _) = fixture.setup(&["setup", "--no-path"])?;
    let trusted_before = fixture.certificates();
    let fingerprint = trusted_before
        .first()
        .ok_or_else(|| anyhow::anyhow!("setup did not trust a local CA"))?
        .metadata
        .fingerprint
        .clone();

    state::fs::remove_file_if_exists(&fixture.paths.ca_certificate())?;
    state::fs::remove_file_if_exists(&fixture.paths.ca_private_key())?;

    let uninstall = run_pv(&["uninstall"], &fixture)?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(fixture.certificates().is_empty());
    assert!(
        fixture
            .operations()
            .iter()
            .any(|operation| operation == &format!("untrust {fingerprint}"))
    );

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((uninstall, fixture.operations()));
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
    let refused = run_pv(&["uninstall", "--prune", "--force"], &fixture)?;
    assert_eq!(refused.exit_code, ExitCode::FAILURE);
    assert!(fixture.operations().is_empty());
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
        &fixture,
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
    write_fixture(&fixture.paths.logs().join("daemon.log"), "keep me\n")?;

    let output = run_pv(&["uninstall", "--prune"], &fixture)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(fixture.paths.root().exists());
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.logs().join("daemon.log"))?.is_some()
    );
    assert!(fixture.operations().is_empty());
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

    let (setup, _) = fixture.setup(&["setup", "--no-path"])?;
    seed_uninstall_files(&fixture.paths)?;

    let uninstall = run_pv(&["uninstall", "--prune", "--force"], &fixture)?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(!fixture.paths.root().exists());
    assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_none());
    assert!(state::fs::read_optional_to_string(&fixture.daemon_registration_path)?.is_none());
    assert!(fixture.certificates().is_empty());

    with_normalized_tempdir(tempdir.path(), || {
        assert_debug_snapshot!((uninstall, fixture.operations()));
    });

    Ok(())
}

#[test]
fn setup_yes_creates_and_uninstall_removes_shell_profile_block() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let fixture = Fixture::new_with_shell(tempdir.path(), "/bin/zsh");
    seed_online_setup_manifest(&fixture)?;
    let profile_path = fixture.paths.home().join(".zprofile");

    write_fixture(&profile_path, "export EXISTING=1\n\n")?;

    let (setup, _) = fixture.setup(&["setup", "--yes"])?;
    let profile_after_setup = state::fs::read_to_string(&profile_path)?;

    script_setup_manifest(&fixture);
    let (second_setup, _) = fixture.setup(&["setup", "--yes", "--non-interactive"])?;
    let profile_after_second_setup = state::fs::read_to_string(&profile_path)?;

    let uninstall = run_pv(&["uninstall"], &fixture)?;
    let profile_after_uninstall = state::fs::read_to_string(&profile_path)?;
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
            fixture.operations(),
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
    write_fixture(&profile_path, original_profile)?;
    seed_online_setup_manifest(&fixture)?;
    fixture.set_helper_missing();
    fixture.set_terminal_surfaces(true, true, 200);
    *lock(&fixture.prompts) = Some(ScriptedPrompts::new([
        Step::Accept,
        Step::Answer(Answer::Confirmed(false)),
    ]));

    let (setup, _) = fixture.setup(&["setup", "--no-color"])?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS, "{setup:?}");
    assert_eq!(state::fs::read_to_string(&profile_path)?, original_profile);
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
    write_fixture(
        &fixture.paths.home().join(".zprofile"),
        "export EXISTING=1\n",
    )?;
    // Wide enough that no row wraps, so wrap points never depend on how long
    // this machine's temp path is.
    *lock(&fixture.terminal_width) = Some(200);

    let (setup, _) = fixture.setup(&["setup", "--yes", "--no-color"])?;
    let uninstall = run_pv(&["uninstall", "--no-color"], &fixture)?;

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
    write_fixture(&fixture.system_resolver_path, "nameserver 192.0.2.1\n")?;

    let plain = run_pv(&["setup", "--no-path"], &fixture)?;
    script_setup_manifest(&fixture);
    *lock(&fixture.terminal_width) = Some(200);
    let decorated = run_pv(&["setup", "--no-path", "--no-color"], &fixture)?;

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

impl Fixture {
    fn setup(&self, args: &[&str]) -> anyhow::Result<(RunOutput, Vec<String>)> {
        self.setup_with_job(args, "stub job completed", || Ok(()))
    }

    fn setup_with_job(
        &self,
        args: &[&str],
        summary: &str,
        job: impl FnOnce() -> anyhow::Result<()> + Send,
    ) -> anyhow::Result<(RunOutput, Vec<String>)> {
        state::fs::ensure_layout(&self.paths)?;
        state::fs::remove_file_if_exists(&self.paths.daemon_socket())?;
        let listener = UnixListener::bind(self.paths.daemon_socket())?;
        let mut job = Some(job);
        let result = run_with_daemon_fixture(
            listener,
            2,
            || run_pv(args, self),
            |line| {
                let request: DaemonRequest = serde_json::from_str(line)?;
                assert_eq!(request.protocol_version, protocol::PROTOCOL_VERSION);
                let reply = match request.command {
                    DaemonCommand::Health => {
                        serde_json::to_string(&DaemonResponse::ok("daemon healthy"))?
                    }
                    DaemonCommand::RunJob { kind, scope } => {
                        assert_eq!(kind, "reconcile");
                        assert_eq!(scope, "system");
                        let job_id = "job_setup_1";
                        let run = job.take().expect("only one reconciliation");
                        let terminal = match run() {
                            Ok(()) => serde_json::to_string(&DaemonEvent::JobCompleted {
                                job_id,
                                summary,
                            })?,
                            Err(error) => serde_json::to_string(&DaemonEvent::JobFailed {
                                job_id,
                                error: &error.to_string(),
                            })?,
                        };
                        [
                            serde_json::to_string(&DaemonResponse::accepted(
                                "job accepted",
                                job_id,
                            ))?,
                            serde_json::to_string(&DaemonEvent::JobStarted {
                                job_id,
                                kind: &kind,
                                scope: &scope,
                            })?,
                            serde_json::to_string(&DaemonEvent::Progress {
                                job_id,
                                message: "stub job completed without reconciliation work",
                            })?,
                            terminal,
                        ]
                        .join("\n")
                    }
                    other => anyhow::bail!("unexpected setup request {other:?}"),
                };
                Ok((line.to_owned(), reply))
            },
        )?;
        assert!(job.is_none(), "setup must request a reconciliation");
        Ok(result)
    }
}

fn seed_uninstall_files(paths: &PvPaths) -> anyhow::Result<()> {
    write_fixture(&paths.logs().join("daemon.log"), "log\n")?;
    write_fixture(&paths.composer().join("cache.txt"), "composer\n")?;
    write_fixture(&paths.resources().join("mysql/data.txt"), "resource data\n")?;
    write_fixture(&paths.bin().join("pv"), "binary\n")?;
    write_fixture(&paths.run().join("runtime.json"), "{}\n")?;
    write_fixture(&paths.config().join("generated.txt"), "generated\n")?;
    write_fixture(&paths.downloads().join("artifact.tar"), "download\n")?;

    Ok(())
}

fn seed_setup_manifest(fixture: &Fixture) -> anyhow::Result<()> {
    state::fs::ensure_layout(&fixture.paths)?;
    state::fs::write_sensitive_file(
        &fixture.paths.downloads().join("manifest.json"),
        &setup_manifest_json(),
    )?;
    seed_bundled_helper_metadata(fixture)?;

    Ok(())
}

fn seed_online_setup_manifest(fixture: &Fixture) -> anyhow::Result<()> {
    seed_setup_manifest(fixture)?;
    script_setup_manifest(fixture);

    Ok(())
}

fn seed_bundled_helper_metadata(fixture: &Fixture) -> anyhow::Result<()> {
    let path = fixture.current_exe.with_file_name("pv-helper.json");
    write_fixture(
        &path,
        "{\n  \"version\": \"5.0.0\",\n  \"protocol_version\": 5,\n  \"sha256\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n}\n",
    )
}

fn script_setup_manifest(fixture: &Fixture) {
    fixture.client.queue_text(Ok(setup_manifest_json()));
}

fn setup_manifest_json() -> String {
    manifest_with_resources(&setup_resources("8.5", "18", "8.8"))
}

fn setup_resources(php: &str, postgres: &str, redis: &str) -> Vec<serde_json::Value> {
    // FrankenPHP must follow PHP even when its own default differs. Caddy and Composer stay on 2.
    let resource = |name: &str, default: &str, tracks: &[&str]| {
        let tracks = tracks
            .iter()
            .map(|track| {
                let version = format!("{track}.0-pv1");
                let artifact = FixtureArtifact::new(name, &version, "darwin-arm64", name);
                manifest_track(track, &[&artifact])
            })
            .collect();
        manifest_resource(name, default, tracks)
    };
    let php_tracks = &["8.3", "8.4", "8.5"];
    vec![
        resource("caddy", "3", &["2", "3"]),
        resource("frankenphp", "8.3", php_tracks),
        resource("php", php, php_tracks),
        resource("mysql", "8.4", &["8.4"]),
        resource("postgres", postgres, &[postgres]),
        resource("redis", redis, &[redis]),
        resource("mailpit", "1", &["1"]),
        resource("rustfs", "1", &["1"]),
        resource("composer", "3", &["2", "3"]),
    ]
}

fn expected_setup_tracks_except(
    excluded: &[&str],
) -> Vec<(String, String, ManagedResourceDesiredState)> {
    [
        ("caddy", "2"),
        ("composer", "2"),
        ("frankenphp", "8.5"),
        ("mailpit", "1"),
        ("mysql", "8.4"),
        ("php", "8.5"),
        ("postgres", "18"),
        ("redis", "8.8"),
        ("rustfs", "1"),
    ]
    .into_iter()
    .filter(|(name, _)| !excluded.contains(name))
    .map(|(name, track)| {
        (
            name.to_owned(),
            track.to_owned(),
            ManagedResourceDesiredState::Installed,
        )
    })
    .collect()
}

fn observed_setup_tracks(
    paths: &PvPaths,
) -> anyhow::Result<Vec<(String, String, ManagedResourceDesiredState)>> {
    Ok(Database::open(paths)?
        .managed_resource_tracks()?
        .into_iter()
        .map(|track| (track.resource_name, track.track, track.desired_state))
        .collect())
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
            backups.push(state::fs::read_to_string(entry.path())?);
        }
    }
    backups.sort();

    Ok(backups)
}

fn with_normalized_tempdir(tempdir: &Utf8Path, assertion: impl FnOnce()) {
    let mut settings = tempdir_settings(tempdir);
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
