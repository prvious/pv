#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::Permissions;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::support::daemon_fixture;
use crate::support::prompts::{ScriptedPrompts, Step};
use crate::support::resource_cli::resource_records;
use crate::support::{
    RunOutput, check_rotated_ca_cleanup, launch_agent_without_process_type, run_pv,
    tempdir_settings, trust_certificate,
};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use cli::{Answer, Environment, HelperReleaseMetadata, Prompt, Terminals, run_with_environment};
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::{
    DAEMON_REGISTRATION_LABEL, DaemonRegistrationConfig, HELPER_PROTOCOL_VERSION,
    KeychainCertificate, KeychainTrustResult, LowPortInspection, LowPortState,
    PRIVILEGED_HELPER_VERSION, PrivilegedHelperStatus, ResolverConfig, ResolverFileState,
};
use protocol::{DaemonEvent, DaemonResponse};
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
    Database, ManagedResourceDesiredState, ManagedResourceTrackRecord, MonitorReservation, PvPaths,
    ReleaseChannel, ResourceTrack, StateError, app_release,
};

use crate::support::runtime::{RuntimeFixture, gateway_spec, write_foreign_gateway_record};

#[test]
fn uninstall_stops_live_runtime_before_removing_files() -> anyhow::Result<()> {
    for arguments in [&["uninstall"][..], &["uninstall", "--prune", "--force"][..]] {
        let fixture = Fixture::new()?;
        seed_uninstall_files(&fixture.paths)?;
        let runtime = RuntimeFixture::start(&fixture.paths, gateway_spec(&fixture.paths))?;
        let output = run_pv(arguments, &fixture)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(!platform::process_group_has_live_members(runtime.pid)?);
        assert!(platform::inspect_process_start_identity(runtime.descendant_pid)?.is_none());
        assert!(!runtime.records_exist()?);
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
        let fixture = Fixture::new()?;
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
        let fixture = Fixture::new()?;
        seed_uninstall_files(&fixture.paths)?;
        let runtime = RuntimeFixture::start(&fixture.paths, gateway_spec(&fixture.paths))?;
        write_foreign_gateway_record(&fixture.paths)?;
        let output = run_pv(arguments, &fixture)?;
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(runtime.records_exist()?);
        assert!(platform::process_group_has_live_members(runtime.pid)?);
        assert!(state::fs::path_entry_exists(
            &fixture.paths.bin().join("pv")
        )?);
        assert!(state::fs::path_entry_exists(
            &gateway_spec(&fixture.paths).command
        )?);
        runtime.cleanup()?;
    }
    Ok(())
}

#[derive(Debug)]
struct Fixture {
    tempdir: Utf8TempDir,
    paths: PvPaths,
    current_exe: Utf8PathBuf,
    daemon_registration_path: Utf8PathBuf,
    system_resolver_path: Utf8PathBuf,
    openssl_ca_directory: Utf8PathBuf,
    shell: Option<OsString>,
    certificates: RefCell<Vec<KeychainCertificate>>,
    operations: RefCell<Vec<String>>,
    client: ScriptedClient,
    helper_status: RefCell<Option<PrivilegedHelperStatus>>,
    low_ports_available: bool,
    terminals: (bool, bool),
    prompts: Option<ScriptedPrompts>,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let tempdir = tempdir()?;
        let root = tempdir.path();
        Ok(Self {
            paths: PvPaths::for_home(root.join("home")),
            current_exe: root.join("bin/pv"),
            daemon_registration_path: root.join("Library/LaunchAgents/com.prvious.pv.daemon.plist"),
            system_resolver_path: root.join("etc/resolver/test"),
            openssl_ca_directory: root.join("home/etc/ssl/certs"),
            shell: None,
            certificates: RefCell::new(Vec::new()),
            operations: RefCell::new(Vec::new()),
            client: ScriptedClient::default(),
            helper_status: RefCell::new(Some(PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: HELPER_PROTOCOL_VERSION,
                owner_uid: 501,
            })),
            low_ports_available: true,
            terminals: (false, false),
            prompts: None,
            tempdir,
        })
    }

    fn online() -> anyhow::Result<Self> {
        let fixture = Self::new()?;
        seed_setup_manifest(&fixture)?;
        script_setup_manifest(&fixture);
        Ok(fixture)
    }

    fn snapshot(&self, assertion: impl FnOnce()) {
        let mut settings = tempdir_settings(self.tempdir.path());
        settings.add_filter(r"[a-f0-9]{64}", "<fingerprint>");
        settings.add_filter(r"(?s)# >>> PV ENV.*?# <<< PV ENV", "<shell integration>");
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

    fn record(&self, operation: impl Into<String>) {
        self.operations.borrow_mut().push(operation.into());
    }

    fn operations(&self) -> Vec<String> {
        self.operations.borrow().clone()
    }

    fn certificates(&self) -> Vec<KeychainCertificate> {
        self.certificates.borrow().clone()
    }
}

impl Environment for Fixture {
    fn daemon_process_for_stop(
        &self,
        _paths: &PvPaths,
    ) -> daemon::Result<Option<daemon::DaemonProcess>> {
        // The protocol fixture has no separate daemon process to unload.
        Ok(None)
    }

    fn var_os(&self, key: &str) -> Option<OsString> {
        match key {
            "SHELL" => self.shell.clone(),
            _ => None,
        }
    }

    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.paths.home().as_std_path().to_owned())
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.tempdir.path().join("work").into_std_path_buf())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(self.current_exe.clone().into_std_path_buf())
    }

    fn terminals(&self) -> Terminals {
        let (stdout, stderr) = self.terminals;
        Terminals {
            stdin: self.prompts.is_some(),
            stdout,
            stderr,
            // Keep the length of the temporary directory from affecting line wrapping.
            width: stdout.then_some(200),
        }
    }

    fn prompt(&self, prompt: &Prompt<'_>) -> io::Result<Answer> {
        self.prompts
            .as_ref()
            .ok_or_else(|| io::Error::other("prompts are not scripted"))?
            .ask(prompt)
    }

    fn exec(
        &self,
        program: &Path,
        args: &[String],
        _env: &[(OsString, OsString)],
    ) -> io::Result<ExitCode> {
        self.record(format!("exec {} {}", program.display(), args.join(" ")));
        Ok(ExitCode::SUCCESS)
    }

    fn daemon_registration_path(&self) -> PathBuf {
        self.daemon_registration_path.clone().into_std_path_buf()
    }

    fn enable_daemon_registration(&self, plist_path: &Utf8Path) -> platform::Result<()> {
        self.record(format!("bootstrap {plist_path}"));

        Ok(())
    }

    fn stop_daemon_registration(&self) -> platform::Result<()> {
        self.record(format!("bootout {DAEMON_REGISTRATION_LABEL}"));

        Ok(())
    }

    fn restart_daemon_registration(&self) -> platform::Result<()> {
        self.record(format!("kickstart {DAEMON_REGISTRATION_LABEL}"));

        Ok(())
    }

    fn inspect_system_resolver(&self, expected: Option<&ResolverConfig>) -> ResolverFileState {
        platform::inspect_resolver_file(&self.system_resolver_path, expected)
    }

    fn apply_system_resolver(&self, port: u16) -> platform::Result<()> {
        write_fixture(
            &self.system_resolver_path,
            &ResolverConfig::new(port).render(),
        )
        .map_err(|error| platform::PlatformError::SystemIntegration(error.to_string()))?;
        self.record("apply resolver");
        Ok(())
    }

    fn remove_system_resolver(&self) -> platform::Result<()> {
        state::fs::remove_file_if_exists(&self.system_resolver_path)
            .map_err(|error| platform::PlatformError::SystemIntegration(error.to_string()))?;
        self.record("remove resolver");
        Ok(())
    }

    fn inspect_low_ports(&self) -> platform::Result<LowPortInspection> {
        Ok(LowPortInspection {
            ports: vec![
                LowPortState::new(80, self.low_ports_available),
                LowPortState::new(443, self.low_ports_available),
            ],
        })
    }

    fn trusted_ca_certificates(&self) -> platform::Result<Vec<KeychainCertificate>> {
        Ok(self.certificates.borrow().clone())
    }

    fn trust_system_ca(&self, certificate_path: &Utf8Path) -> platform::Result<()> {
        let operation = trust_certificate(&mut self.certificates.borrow_mut(), certificate_path)?;
        self.record(operation);
        Ok(())
    }

    fn openssl_ca_directory(&self) -> Option<&Utf8Path> {
        self.openssl_ca_directory
            .exists()
            .then_some(&self.openssl_ca_directory)
    }

    fn remove_openssl_ca(&self) -> platform::Result<()> {
        let actual = self.privileged_helper_status()?.protocol_version;
        if actual != HELPER_PROTOCOL_VERSION {
            return Err(platform::PlatformError::PrivilegedHelperProtocolMismatch {
                expected: HELPER_PROTOCOL_VERSION,
                actual,
            });
        }
        platform::remove_openssl_ca_files(&self.openssl_ca_directory)
    }

    fn untrust_system_ca(&self, fingerprint: &str) -> platform::Result<()> {
        self.remove_openssl_ca()?;
        self.certificates
            .borrow_mut()
            .retain(|certificate| certificate.metadata.fingerprint != fingerprint);
        self.record(format!("untrust {fingerprint}"));

        Ok(())
    }

    fn privileged_helper_status(&self) -> platform::Result<PrivilegedHelperStatus> {
        self.helper_status
            .borrow()
            .clone()
            .ok_or(platform::PlatformError::PrivilegedHelperUnavailable)
    }

    fn install_privileged_helper(
        &self,
        candidate_path: &Utf8Path,
        prepared_directory: &Utf8Path,
        release: &HelperReleaseMetadata,
    ) -> platform::Result<platform::PrivilegedHelperInstallOutcome> {
        let status = PrivilegedHelperStatus {
            version: release.version.clone(),
            protocol_version: release.protocol_version,
            owner_uid: 501,
        };
        *self.helper_status.borrow_mut() = Some(status.clone());
        self.record(format!(
            "install helper {candidate_path} prepared {prepared_directory} version {} protocol {} sha256 {}",release.version,release.protocol_version,release.sha256
        ));

        Ok(platform::PrivilegedHelperInstallOutcome {
            status,
            cleanup_warning: None,
        })
    }

    fn remove_privileged_helper(&self) -> platform::Result<()> {
        *self.helper_status.borrow_mut() = None;
        self.record("remove helper");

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
fn setup_records_beta_before_reconciliation() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    seed_bundled_helper_metadata(&fixture)?;
    let mut manifest: serde_json::Value = serde_json::from_str(&setup_manifest_json())?;
    manifest["channel"] = "beta".into();
    fixture.client.queue_text(Ok(manifest.to_string()));

    let output = fixture.setup(&["setup", "--no-path", "--channel", "beta"])?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    assert_eq!(ReleaseChannel::load(&fixture.paths)?, ReleaseChannel::Beta);
    assert_eq!(
        fixture.client.text_requests(),
        ["https://blob.pv.prvious.dev/channels/beta/resources.json"]
    );
    assert_setup_tracks(&fixture.paths, &DEFAULT_TRACKS)?;
    Ok(())
}

#[test]
fn setup_no_path_configures_system_integrations_and_waits_for_reconciliation() -> anyhow::Result<()>
{
    let fixture = Fixture::new()?;
    seed_bundled_helper_metadata(&fixture)?;
    script_setup_manifest(&fixture);
    // An unavailable shell cache must not prevent independent system setup.
    fs_err::create_dir_all(fixture.paths.bin().join("env.sh"))?;

    let output = fixture.setup(&["setup", "--no-path"])?;
    assert_setup_tracks(&fixture.paths, &DEFAULT_TRACKS)?;
    let system_resolver = state::fs::read_to_string(&fixture.system_resolver_path)?;
    let dns_port = Database::open(&fixture.paths)?.dns_port()?.unwrap();
    let launch_agent = state::fs::read_to_string(&fixture.daemon_registration_path)?;
    let parsed_resolver = ResolverConfig::parse(&system_resolver);
    let parsed_launch_agent = DaemonRegistrationConfig::parse(&launch_agent);

    assert_eq!(parsed_resolver.unwrap().port, dns_port);
    assert_eq!(fixture.certificates().len(), 1);
    // The manifest is fetched and the default tracks are recorded before reconciliation.
    assert_eq!(fixture.client.text_request_count(), 1);
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.downloads().join("manifest.json"))?
            .is_some()
    );
    let executable = &fixture.paths.active_pv_binary();
    fs_err::write(executable, "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 37\n")?;
    fs_err::set_permissions(executable, Permissions::from_mode(0o700))?;
    for shim in ["php", "composer"] {
        let path = fixture.paths.bin().join(shim);
        assert_eq!(fs_err::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        let result = Command::new(path)
            .args(["--version", "a b", "", "$HOME", "*"])
            .output()?;
        assert_eq!(result.status.code(), Some(37), "{result:?}");
        assert_eq!(
            String::from_utf8(result.stdout)?,
            format!("shim:{shim}\n--version\na b\n\n$HOME\n*\n")
        );
    }

    fixture.snapshot(|| {
        assert_debug_snapshot!((output, parsed_launch_agent, fixture.operations(),));
    });

    Ok(())
}

#[test]
fn setup_preserves_default_resource_uninstall_intent() -> anyhow::Result<()> {
    for (existing, selected, expected_php) in [
        (false, None, "8.5"),
        (true, None, "8.4"),
        (true, Some("8.3"), "8.3"),
    ] {
        let fixture = Fixture::new()?;
        seed_bundled_helper_metadata(&fixture)?;
        let paths = &fixture.paths;
        let setup = |manifest| -> anyhow::Result<()> {
            fixture.client.queue_text(Ok(manifest));
            let output = fixture.setup(&["setup", "--no-path"])?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            Ok(())
        };

        if existing {
            let mut tracks = DEFAULT_TRACKS.to_vec();
            tracks.retain(|(name, _)| !matches!(*name, "php" | "frankenphp"));
            for name in ["php", "frankenphp"] {
                tracks.extend([(name, "8.3"), (name, "8.4")]);
            }
            tracks.sort_unstable();
            let mut database = Database::open(paths)?;
            for &(name, track) in &tracks {
                let release = record_install(&mut database, paths, name, track)?;
                match name {
                    "php" => write_fixture(&release.join("bin/php"), "fixture executable\n")?,
                    "composer" => {
                        write_fixture(&release.join("composer.phar"), "fixture executable\n")?
                    }
                    _ => {}
                }
            }
            if let Some(track) = selected {
                database.record_global_php_default_track(track)?;
            }
            drop(database);
            setup(setup_manifest_json())?;
            assert_setup_tracks(paths, &tracks)?;
            let executable = paths.resources().join(format!(
                "php/{expected_php}/releases/{expected_php}.0-pv1/bin/php"
            ));
            let phar = paths
                .resources()
                .join("composer/2/releases/2.0-pv1/composer.phar");
            for (shim, args) in [
                ("shim:php", "--version".to_owned()),
                ("shim:composer", format!("{phar} --version")),
            ] {
                let before = fixture.operations.borrow().len();
                let output = run_pv(&[shim, "--version"], &fixture)?;
                assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
                assert_eq!(
                    fixture.operations.borrow()[before..],
                    [format!("exec {executable} {args}")]
                );
            }
        } else {
            setup_installing_php(&fixture, expected_php)?;
            assert_setup_tracks(paths, &DEFAULT_TRACKS)?;
        }

        let default_php = || Database::open(paths)?.global_php_default_track();
        assert_eq!(default_php()?.as_deref(), Some(expected_php));
        record_install(&mut Database::open(paths)?, paths, "redis", "8.8")?;
        let output = run_pv(&["redis:uninstall", "8.8", "--force", "--prune"], &fixture)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);

        let records = || resource_records(&Database::open(paths)?, paths.home());
        let previous_tracks = records()?;
        let redis = ManagedResourceTrackRecord::find(&previous_tracks, "redis", "8.8").unwrap();
        assert_eq!(redis.desired_state, ManagedResourceDesiredState::Removed);
        assert!(redis.removal_force && redis.removal_prune);

        // Reinstall with unchanged defaults, then with different PHP, Postgres and Redis defaults.
        for manifest in [
            setup_manifest_json(),
            manifest_with_resources(&setup_resources("8.4", "17", "7.2")),
        ] {
            setup(manifest)?;
            assert_eq!(records()?, previous_tracks);
            assert_eq!(default_php()?.as_deref(), Some(expected_php));
        }
    }
    Ok(())
}

fn record_install(
    database: &mut Database,
    paths: &PvPaths,
    name: &str,
    track: &str,
) -> anyhow::Result<Utf8PathBuf> {
    let version = format!("{track}.0-pv1");
    let release = paths
        .resources()
        .join(format!("{name}/{track}/releases/{version}"));
    database.record_managed_resource_track_installed(name, track, &version, &release)?;
    Ok(release)
}

#[test]
fn setup_saves_the_older_php_track_only_after_its_pair_is_installed() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    seed_bundled_helper_metadata(&fixture)?;
    let mut database = Database::open(&fixture.paths)?;
    for resource in ["php", "frankenphp"] {
        database.request_managed_resource_install(resource, "8.4")?;
    }
    record_install(&mut database, &fixture.paths, "php", "8.4")?;
    drop(database);
    script_setup_manifest(&fixture);
    let failed = fixture.setup_with_job(&["setup", "--no-path"], "php install", || {
        anyhow::bail!("fixture could not install the FrankenPHP artifact");
    })?;
    assert_eq!(failed.exit_code, ExitCode::FAILURE, "{failed:?}");
    assert_eq!(
        Database::open(&fixture.paths)?.global_php_default_track()?,
        None
    );

    setup_installing_php(&fixture, "8.4")?;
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

fn setup_installing_php(fixture: &Fixture, track: &str) -> anyhow::Result<()> {
    script_setup_manifest(fixture);
    let paths = fixture.paths.clone();
    for resource in ["php", "frankenphp"] {
        let executable = paths.resources().join(format!(
            "{resource}/{track}/releases/{track}.0-pv1/bin/{resource}"
        ));
        write_fixture(&executable, "fixture executable\n")?;
    }
    let selector = TrackSelector::parse(track)?;
    let platform = fixture.target_platform()?;
    let client = &fixture.client;
    let output = fixture.setup_with_job(&["setup", "--no-path"], "php installed", || {
        anyhow::ensure!(
            Database::open(&paths)?
                .global_php_default_track()?
                .is_none(),
            "setup saved PHP before the pair was installed"
        );
        ManagedResourceCommands::new(paths, resources::default_artifact_manifest_url(), platform)
            .install_php_pair(selector, client, &NoDownloadProgress)?;
        Ok(())
    })?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    Ok(())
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
        let fixture = Fixture::new()?;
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
            let output = fixture.setup(args)?;
            assert_setup_tracks(&fixture.paths, &DEFAULT_TRACKS)?;
            output
        } else {
            let output = run_pv(args, &fixture)?;
            assert!(fixture.operations().is_empty());
            assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_none());
            assert!(fixture.certificates().is_empty());
            assert_no_managed_resource_tracks(&fixture.paths)?;
            output
        };
        assert_eq!(fixture.client.text_requests(), [url]);
        output.stderr = output.stderr.replace(url, "<artifact-manifest>");
        fixture.snapshot(|| {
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
        let mut fixture = Fixture::new()?;
        seed_bundled_helper_metadata(&fixture)?;
        let mut resources = setup_resources("8.5", "18", "8.8");
        resources.retain(|resource| resource["name"] != missing);
        fixture
            .client
            .queue_text(Ok(manifest_with_resources(&resources)));
        fixture.terminals = (terminal, false);

        let output = fixture.setup(&["setup", "--no-path", "--no-color"])?;

        assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
        assert_eq!(fixture.client.text_request_count(), 1, "{name}");
        assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_some());
        assert_eq!(fixture.certificates().len(), 1, "{name}");
        let mut expected = DEFAULT_TRACKS.to_vec();
        expected
            .retain(|&(name, _)| name != missing && !(missing == "php" && name == "frankenphp"));
        assert_setup_tracks(&fixture.paths, &expected)?;
        fixture.snapshot(|| {
            assert_snapshot!(name, output.stdout);
        });
    }

    Ok(())
}

#[test]
fn setup_non_interactive_fails_before_privileged_system_changes() -> anyhow::Result<()> {
    let fixture = Fixture::online()?;
    fixture.helper_status.take();

    let output = run_pv(&["setup", "--no-path", "--non-interactive"], &fixture)?;

    // Without --non-interactive, a missing helper still needs confirmation first.
    script_setup_manifest(&fixture);
    let unconfirmed = run_pv(&["setup", "--no-path"], &fixture)?;

    assert_eq!(unconfirmed.exit_code, ExitCode::FAILURE);
    assert!(unconfirmed.stderr.contains("requires confirmation"));
    assert!(fixture.operations().is_empty());
    assert!(state::fs::read_optional_to_string(&fixture.system_resolver_path)?.is_none());
    assert!(fixture.certificates().is_empty());

    fixture.snapshot(|| {
        assert_debug_snapshot!((output, fixture.operations()));
    });

    Ok(())
}

#[test]
fn setup_installs_missing_helper_before_system_integrations() -> anyhow::Result<()> {
    let fixture = Fixture::online()?;
    fixture.helper_status.take();

    let output = fixture.setup(&["setup", "--no-path", "--yes"])?;
    let operations = fixture.operations();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.contains("Installed privileged helper 5.0.1"));
    assert!(operations.first().is_some_and(|operation| {
        operation == &format!(
            "install helper {}/bin/pv-helper prepared {}/home/.pv/config/helper version 5.0.1 protocol 5 sha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            fixture.tempdir.path(),
            fixture.tempdir.path()
        )
    }));

    Ok(())
}

#[test]
fn setup_requires_bundled_helper_release_metadata() -> anyhow::Result<()> {
    let fixture = Fixture::online()?;
    let metadata_path = fixture.current_exe.with_file_name("pv-helper.json");
    state::fs::remove_file(&metadata_path)?;
    fixture.helper_status.take();

    let output = run_pv(&["setup", "--no-path", "--yes"], &fixture)?;

    assert!(fixture.operations().is_empty());
    fixture.snapshot(|| {
        assert_debug_snapshot!(output);
    });

    Ok(())
}

#[test]
fn setup_repairs_from_active_release_helper_metadata() -> anyhow::Result<()> {
    let fixture = Fixture::online()?;
    fixture.helper_status.take();
    let helper_bytes = b"pv helper 5.1.0\n";
    let helper_sha256 = format!("{:x}", Sha256::digest(helper_bytes));
    let release_version = env!("CARGO_PKG_VERSION");
    let app_source = fixture.tempdir.path().join("release-pv");
    state::fs::write_sensitive_file(&app_source, "pv\n")?;
    app_release::install_binary(&fixture.paths, release_version, &app_source)?;
    let release_helper = fixture.paths.app_release_helper(release_version);
    state::fs::write_sensitive_file(&release_helper, std::str::from_utf8(helper_bytes)?)?;
    state::fs::write_sensitive_file(
        &release_helper.with_file_name("pv-helper.json"),
        &format!(
            "{{\n  \"version\": \"5.1.0\",\n  \"protocol_version\": 5,\n  \"sha256\": \"{helper_sha256}\"\n}}\n"
        ),
    )?;
    app_release::activate(&fixture.paths, release_version)?;

    let output = fixture.setup(&["setup", "--no-path", "--yes"])?;
    let operations = fixture.operations();

    assert_eq!(
        operations.first(),
        Some(&format!(
            "install helper {release_helper} prepared {}/config/helper version 5.1.0 protocol 5 sha256 {helper_sha256}",
            fixture.paths.root()
        ))
    );
    fixture.snapshot(|| {
        assert_debug_snapshot!((output, operations));
    });

    Ok(())
}

#[test]
fn setup_non_interactive_fails_before_shell_profile_mutation() -> anyhow::Result<()> {
    let mut fixture = Fixture::online()?;
    fixture.shell = Some("/bin/zsh".into());
    let profile_path = fixture.paths.home().join(".zprofile");
    let resolver_config = ResolverConfig::new(35353).render();

    write_fixture(&fixture.system_resolver_path, &resolver_config)?;
    let generated = seed_local_ca(&fixture.paths)?;
    write_fixture(&profile_path, "export EXISTING=1\n")?;
    fixture.certificates.borrow_mut().push(KeychainCertificate {
        metadata: generated.metadata,
        trust: KeychainTrustResult::TrustRoot,
    });

    let output = run_pv(&["setup", "--non-interactive"], &fixture)?;
    let profile_after_setup = state::fs::read_to_string(&profile_path)?;

    fixture.snapshot(|| {
        assert_debug_snapshot!((output, profile_after_setup, fixture.operations()));
    });

    Ok(())
}

#[test]
fn uninstall_prunes_user_data_only_when_requested() -> anyhow::Result<()> {
    for (name, prune) in [
        ("uninstall_preserves_user_data_by_default", false),
        ("uninstall_prune_force_removes_all_pv_state", true),
    ] {
        let fixture = Fixture::online()?;

        let setup = fixture.setup(&["setup", "--no-path"])?;
        seed_uninstall_files(&fixture.paths)?;
        let project_path = fixture.tempdir.path().join("project-outside-pv");
        let project_env_path = project_path.join(".env");
        write_fixture(
            &project_env_path,
            "APP_NAME=user-project\n# >>> PV MANAGED\nAPP_URL=https://project.test\n# <<< PV MANAGED\n",
        )?;
        assert_eq!(setup.exit_code, ExitCode::SUCCESS);
        assert!(Database::open(&fixture.paths)?.dns_port()?.is_some());

        let args = if prune {
            &["uninstall", "--prune", "--force"][..]
        } else {
            &["uninstall"][..]
        };
        let uninstall = run_pv(args, &fixture)?;
        assert!(fixture.certificates().is_empty());
        assert_eq!(fixture.paths.root().exists(), !prune);
        assert_eq!(fixture.paths.db().exists(), !prune);
        if !prune {
            assert!(Database::open(&fixture.paths)?.dns_port()?.is_none());
        }
        for path in [
            fixture.paths.logs().join("daemon.log"),
            fixture.paths.ca_certificate(),
            fixture.paths.composer().join("cache.txt"),
            fixture.paths.resources().join("mysql/data.txt"),
        ] {
            assert_eq!(
                state::fs::read_optional_to_string(&path)?.is_some(),
                !prune,
                "{path}"
            );
        }
        for path in [
            fixture.system_resolver_path.clone(),
            fixture.daemon_registration_path.clone(),
            fixture.paths.bin().join("pv"),
            fixture.paths.run().join("runtime.json"),
            fixture.paths.config().join("generated.txt"),
            fixture.paths.downloads().join("artifact.tar"),
        ] {
            assert!(
                state::fs::read_optional_to_string(&path)?.is_none(),
                "{path}"
            );
        }
        assert_eq!(
            state::fs::read_to_string(&project_env_path)?,
            "APP_NAME=user-project\n# >>> PV MANAGED\nAPP_URL=https://project.test\n# <<< PV MANAGED\n"
        );

        fixture.snapshot(|| assert_debug_snapshot!(name, (uninstall, fixture.operations())));
    }
    Ok(())
}

#[test]
fn uninstall_deletes_binaries_and_setup_brings_back_the_same_tracks() -> anyhow::Result<()> {
    let fixture = Fixture::online()?;
    let paths = &fixture.paths;
    let mut database = Database::open(paths)?;
    let tracks = [("mailpit", "1"), ("redis", "7"), ("rustfs", "1")];
    for (name, track) in tracks {
        let release = record_install(&mut database, paths, name, track)?;
        write_fixture(&release.join("bin").join(name), "binary\n")?;
        let track_dir = paths.resource_track_dir(name, track);
        state::fs::symlink_file(&release, &track_dir.join("current"))?;
        for file in [".installing-1/partial", "data/saved", "etc/settings.conf"] {
            write_fixture(&track_dir.join(file), "\n")?;
        }
    }
    database.record_managed_resource_track_env_context(
        "rustfs",
        "1",
        &[("secret_key".to_owned(), "generated".to_owned())].into(),
    )?;
    let mailpit = ResourceTrack::new("mailpit", "1");
    database.record_managed_resource_tracks_removal_intent(&[mailpit], false, false)?;
    // A first install was interrupted before PV recorded it.
    let unrecorded = ("postgres", "18");
    write_fixture(
        &paths
            .resource_track_dir(unrecorded.0, unrecorded.1)
            .join("releases/18.0-pv1/bin/postgres"),
        "binary\n",
    )?;
    let track_files = || -> anyhow::Result<Vec<String>> {
        let mut files = Vec::new();
        for (name, track) in tracks.into_iter().chain([unrecorded]) {
            for path in state::fs::read_dir_paths(&paths.resource_track_dir(name, track))? {
                files.push(path.strip_prefix(paths.resources())?.to_string());
            }
        }
        files.sort();
        Ok(files)
    };

    // The second run finds nothing left to delete.
    for _ in 0..2 {
        let output = run_pv(&["uninstall"], &fixture)?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
        assert_debug_snapshot!(
            "uninstall_deletes_binaries_and_keeps_data_and_intent",
            (track_files()?, resource_records(&database, paths.root())?)
        );
    }

    let uninstalled = resource_records(&database, paths.root())?;
    let output = fixture.setup(&["setup", "--no-path", "--yes"])?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
    let mut records = resource_records(&database, paths.root())?;
    // The daemon installs every wanted track without a path, as after a failed download.
    assert!(records.iter().all(|record| !record.is_installed()));
    records.retain(|record| tracks.contains(&record.key()));
    assert_eq!(records, uninstalled);
    Ok(())
}

#[test]
fn uninstall_removes_rotated_openssl_cas_without_local_ca_files() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    check_rotated_ca_cleanup(&fixture.openssl_ca_directory, &fixture.paths, || {
        state::fs::remove_file(&fixture.paths.ca_certificate())?;
        state::fs::remove_file(&fixture.paths.ca_intermediate_key())?;
        state::fs::remove_file(&fixture.paths.ca_intermediate_certificate())?;
        run_pv(&["uninstall"], &fixture)
    })?;
    assert_eq!(
        fixture.operations().last().map(String::as_str),
        Some("remove helper")
    );
    Ok(())
}

#[test]
fn uninstall_removes_old_helper_when_ca_trust_is_absent() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    *fixture.helper_status.borrow_mut() = Some(PrivilegedHelperStatus {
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
    let fixture = Fixture::online()?;

    let setup = fixture.setup(&["setup", "--no-path"])?;
    let trusted_before = fixture.certificates();
    let fingerprint = trusted_before
        .first()
        .ok_or_else(|| anyhow::anyhow!("setup did not trust a local CA"))?
        .metadata
        .fingerprint
        .clone();

    state::fs::remove_file_if_exists(&fixture.paths.ca_certificate())?;
    state::fs::remove_file_if_exists(&fixture.paths.ca_intermediate_key())?;
    state::fs::remove_file_if_exists(&fixture.paths.ca_intermediate_certificate())?;

    let uninstall = run_pv(&["uninstall"], &fixture)?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert!(fixture.certificates().is_empty());
    assert!(
        fixture
            .operations()
            .iter()
            .any(|operation| operation == &format!("untrust {fingerprint}"))
    );

    fixture.snapshot(|| {
        assert_debug_snapshot!((uninstall, fixture.operations()));
    });

    Ok(())
}

#[test]
fn uninstall_holds_exclusive_admission_through_prune_and_releases_on_return() -> anyhow::Result<()>
{
    let fixture = Fixture::new()?;
    seed_uninstall_files(&fixture.paths)?;
    let shared = state::RuntimeLifecycleLock::acquire_shared(&fixture.paths)?;
    let helper = state::HelperLifecycleLock::acquire(&fixture.paths)?;
    let refused = run_pv(&["uninstall", "--prune", "--force"], &fixture)?;
    assert!(fixture.operations().is_empty());
    assert!(state::fs::path_entry_exists(fixture.paths.root())?);
    fixture.snapshot(|| assert_debug_snapshot!(refused));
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
    let fixture = Fixture::new()?;

    state::fs::ensure_layout(&fixture.paths)?;
    write_fixture(&fixture.paths.logs().join("daemon.log"), "keep me\n")?;

    let output = run_pv(&["uninstall", "--prune"], &fixture)?;

    assert!(fixture.paths.root().exists());
    assert!(
        state::fs::read_optional_to_string(&fixture.paths.logs().join("daemon.log"))?.is_some()
    );
    assert!(fixture.operations().is_empty());
    assert!(!state::fs::path_entry_exists(
        &fixture.paths.runtime_lifecycle_lock()
    )?);

    fixture.snapshot(|| {
        assert_debug_snapshot!(output);
    });

    Ok(())
}

#[test]
fn setup_yes_creates_and_uninstall_removes_shell_profile_block() -> anyhow::Result<()> {
    let mut fixture = Fixture::online()?;
    fixture.shell = Some("/bin/zsh".into());
    let profile_path = fixture.paths.home().join(".zprofile");

    write_fixture(&profile_path, "export EXISTING=1\n\n")?;

    let setup = fixture.setup(&["setup", "--yes"])?;
    let profile_after_setup = state::fs::read_to_string(&profile_path)?;

    script_setup_manifest(&fixture);
    let second_setup = fixture.setup(&["setup", "--yes", "--non-interactive"])?;
    let profile_after_second_setup = state::fs::read_to_string(&profile_path)?;

    assert_eq!(profile_after_second_setup, profile_after_setup);

    // The executable records any fallback. The intact profile needs no subprocess,
    // even when it is sourced twice. A missing file must use the profile's shell.
    let paths = &fixture.paths;
    let binary = paths.active_pv_binary();
    fs_err::write(
        &binary,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$HOME/calls\"\n",
    )?;
    fs_err::set_permissions(&binary, Permissions::from_mode(0o700))?;
    let open_shell = |command: &str| {
        Command::new("/bin/zsh")
            .env_clear()
            .env("HOME", paths.home())
            // zsh always reads /etc/zshenv, which replaces PATH on some machines.
            .args(["-fc", &format!("export PATH=/bin\n{command}")])
            .output()
    };
    let terminal = open_shell(
        r#"
        source "$HOME/.zprofile"
        source "$HOME/.zprofile"
        [[ "$EXISTING" = 1 && "$COMPOSER_HOME" = "$HOME/.pv/composer" &&
           "$COMPOSER_CACHE_DIR" = "$HOME/.pv/composer/cache" &&
           "$PATH" = "$HOME/.pv/bin:$HOME/.pv/composer/vendor/bin:/bin" ]]
    "#,
    )?;
    assert!(terminal.status.success(), "{terminal:?}");
    let calls = paths.home().join("calls");
    assert!(!calls.exists());
    pv_fs::remove_file(&paths.bin().join("env.sh"))?;
    assert!(open_shell(r#"source "$HOME/.zprofile""#)?.status.success());
    assert_eq!(state::fs::read_to_string(&calls)?, "env\n--shell\nzsh\n");
    pv_fs::remove_file(&binary)?;

    let uninstall = run_pv(&["uninstall"], &fixture)?;
    let profile_after_uninstall = state::fs::read_to_string(&profile_path)?;
    let backups = shell_profile_backups(&profile_path)?;

    assert!(
        backups
            .iter()
            .any(|backup| backup == "export EXISTING=1\n\n" || backup == &profile_after_setup)
    );

    fixture.snapshot(|| {
        assert_debug_snapshot!((
            setup,
            second_setup,
            uninstall,
            profile_after_uninstall,
            fixture.operations(),
        ));
    });

    Ok(())
}

#[test]
fn setup_continues_after_declining_shell_profile_edit() -> anyhow::Result<()> {
    let mut fixture = Fixture::online()?;
    fixture.shell = Some("/bin/fish".into());
    let profile_path = fixture.paths.home().join(".config/fish/config.fish");
    let original_profile = "set -gx EXISTING 1\n";
    write_fixture(&profile_path, original_profile)?;
    fixture.helper_status.take();
    fixture.terminals = (true, true);
    fixture.prompts = Some(ScriptedPrompts::new([
        Step::Accept,
        Step::Answer(Answer::Confirmed(false)),
    ]));

    let setup = fixture.setup(&["setup", "--no-color"])?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS, "{setup:?}");
    assert_eq!(state::fs::read_to_string(&profile_path)?, original_profile);
    assert!(shell_profile_backups(&profile_path)?.is_empty());
    fixture.snapshot(|| {
        assert_snapshot!(setup.stdout);
    });

    Ok(())
}

#[test]
fn setup_and_uninstall_on_a_terminal_render_flows() -> anyhow::Result<()> {
    let mut fixture = Fixture::online()?;
    fixture.shell = Some("/bin/zsh".into());
    write_fixture(
        &fixture.paths.home().join(".zprofile"),
        "export EXISTING=1\n",
    )?;
    fixture.terminals = (true, true);

    let setup = fixture.setup(&["setup", "--yes", "--no-color"])?;
    let uninstall = run_pv(&["uninstall", "--no-color"], &fixture)?;

    assert_eq!(setup.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    fixture.snapshot(|| {
        assert_snapshot!("setup_on_a_terminal", setup.stdout);
        assert_snapshot!("uninstall_on_a_terminal", uninstall.stdout);
        assert_snapshot!("uninstall_on_a_terminal_stderr", uninstall.stderr);
    });

    Ok(())
}

#[test]
fn setup_stops_at_a_failed_required_step_on_both_surfaces() -> anyhow::Result<()> {
    let mut fixture = Fixture::online()?;
    write_fixture(&fixture.system_resolver_path, "nameserver 192.0.2.1\n")?;

    let plain = run_pv(&["setup", "--no-path"], &fixture)?;
    script_setup_manifest(&fixture);
    fixture.terminals = (true, true);
    let decorated = run_pv(&["setup", "--no-path", "--no-color"], &fixture)?;

    assert_eq!(plain.exit_code, ExitCode::FAILURE);
    assert_eq!(decorated.exit_code, ExitCode::FAILURE);
    fixture.snapshot(|| {
        assert_snapshot!("setup_stops_at_a_failed_required_step_plain", plain.stdout);
        assert_snapshot!("setup_stops_at_a_failed_required_step", decorated.stdout);
        assert_snapshot!(
            "setup_stops_at_a_failed_required_step_stderr",
            format!("plain:\n{}decorated:\n{}", plain.stderr, decorated.stderr)
        );
    });

    Ok(())
}

/// launchd holds ports 80 and 443 for any loaded LaunchAgent that declares them, so setup may only
/// blame another program when the registered one doesn't.
#[test]
fn setup_replaces_a_stale_launch_agent_that_holds_the_low_ports() -> anyhow::Result<()> {
    let mut fixture = Fixture::online()?;
    fixture.low_ports_available = false;
    let registration = fixture.daemon_registration_path.clone();
    let previous = launch_agent_without_process_type(&fixture.paths)?;
    let (before_sockets, _) = previous.split_once("\t<key>Sockets</key>").unwrap();
    write_fixture(&registration, &format!("{before_sockets}</dict>\n</plist>"))?;

    let without_sockets = run_pv(&["setup", "--no-path"], &fixture)?;

    assert_eq!(without_sockets.exit_code, ExitCode::FAILURE);
    write_fixture(&registration, &previous)?;
    fixture.operations.borrow_mut().clear();
    script_setup_manifest(&fixture);

    let with_sockets = fixture.setup(&["setup", "--no-path"])?;

    assert_eq!(with_sockets.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        DaemonRegistrationConfig::parse(&state::fs::read_to_string(&registration)?),
        Some(DaemonRegistrationConfig::for_paths(&fixture.paths))
    );
    fixture.snapshot(|| {
        assert_debug_snapshot!((without_sockets, with_sockets, fixture.operations()));
    });

    Ok(())
}

impl Fixture {
    fn setup(&self, args: &[&str]) -> anyhow::Result<RunOutput> {
        self.setup_with_job(args, "stub job completed", || Ok(()))
    }

    fn setup_with_job(
        &self,
        args: &[&str],
        summary: &str,
        job: impl FnOnce() -> anyhow::Result<()> + Send,
    ) -> anyhow::Result<RunOutput> {
        state::fs::ensure_layout(&self.paths)?;
        let mut job = Some(job);
        daemon_fixture::serve(
            &self.paths,
            2,
            || run_pv(args, self),
            |number| {
                if number == 1 {
                    return Ok(daemon_fixture::health_response());
                }
                let job_id = "job_setup_1";
                let run = job.take().expect("only one reconciliation");
                let terminal = match run() {
                    Ok(()) => {
                        serde_json::to_string(&DaemonEvent::JobCompleted { job_id, summary })?
                    }
                    Err(error) => serde_json::to_string(&DaemonEvent::JobFailed {
                        job_id,
                        error: &error.to_string(),
                    })?,
                };
                let reply = [
                    serde_json::to_string(&DaemonResponse::accepted("job accepted", job_id))?,
                    serde_json::to_string(&DaemonEvent::JobStarted {
                        job_id,
                        kind: "reconcile",
                        scope: "system",
                    })?,
                    serde_json::to_string(&DaemonEvent::Progress {
                        job_id,
                        message: "stub job completed without reconciliation work",
                    })?,
                    terminal,
                ]
                .join("\n");
                Ok(daemon_fixture::reconcile(reply))
            },
        )
    }
}

fn seed_uninstall_files(paths: &PvPaths) -> anyhow::Result<()> {
    write_fixture(&paths.logs().join("daemon.log"), "log\n")?;
    write_fixture(&paths.composer().join("cache.txt"), "composer\n")?;
    write_fixture(&paths.resources().join("mysql/data.txt"), "resource data\n")?;
    write_fixture(&paths.bin().join("pv"), "binary\n")?;
    write_fixture(&paths.run().join("runtime.json"), "{}\n")?;
    write_fixture(&paths.config().join("generated.txt"), "generated\n")?;
    write_fixture(&paths.downloads().join("artifact.tar"), "download\n")
}

fn seed_setup_manifest(fixture: &Fixture) -> anyhow::Result<()> {
    state::fs::ensure_layout(&fixture.paths)?;
    state::fs::write_sensitive_file(
        &fixture.paths.downloads().join("manifest.json"),
        &setup_manifest_json(),
    )?;
    seed_bundled_helper_metadata(fixture)
}

fn seed_bundled_helper_metadata(fixture: &Fixture) -> anyhow::Result<()> {
    let path = fixture.current_exe.with_file_name("pv-helper.json");
    write_fixture(
        &path,
        "{\n  \"version\": \"5.0.1\",\n  \"protocol_version\": 5,\n  \"sha256\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n}\n",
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
                let artifact = FixtureArtifact::new(name, &version, "darwin-arm64");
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

const DEFAULT_TRACKS: [(&str, &str); 9] = [
    ("caddy", "2"),
    ("composer", "2"),
    ("frankenphp", "8.5"),
    ("mailpit", "1"),
    ("mysql", "8.4"),
    ("php", "8.5"),
    ("postgres", "18"),
    ("redis", "8.8"),
    ("rustfs", "1"),
];

fn assert_setup_tracks(paths: &PvPaths, expected: &[(&str, &str)]) -> anyhow::Result<()> {
    let records = Database::open(paths)?.managed_resource_tracks()?;
    let tracks = records
        .iter()
        .map(|record| {
            assert_eq!(
                record.desired_state,
                ManagedResourceDesiredState::Installed,
                "{record:?}"
            );
            record.key()
        })
        .collect::<Vec<_>>();
    assert_eq!(tracks, expected);
    Ok(())
}

fn assert_no_managed_resource_tracks(paths: &PvPaths) -> anyhow::Result<()> {
    let Some(database) = Database::open_read_only(paths)? else {
        return Ok(());
    };

    assert!(database.managed_resource_tracks()?.is_empty());

    Ok(())
}

fn shell_profile_backups(profile_path: &Utf8Path) -> anyhow::Result<Vec<String>> {
    let parent = profile_path.parent().unwrap();
    let prefix = format!("{}.", profile_path.file_name().unwrap());

    let mut backups = Vec::new();
    for entry in parent.read_dir_utf8()? {
        let entry = entry?;
        let entry_file_name = entry.file_name();
        if entry_file_name.starts_with(&prefix) && entry_file_name.ends_with(".pv.bak") {
            backups.push(state::fs::read_to_string(entry.path())?);
        }
    }
    backups.sort();

    Ok(backups)
}
