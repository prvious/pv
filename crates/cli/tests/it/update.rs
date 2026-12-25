#[cfg(target_os = "macos")]
mod update_tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fs::Permissions;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;

    use crate::support::daemon_fixture::{self, Exchange, health_response};
    use crate::support::{RunOutput, launch_agent_without_process_type, run_pv, trust_certificate};
    use camino::{Utf8Path, Utf8PathBuf};
    use camino_tempfile::Utf8TempDir;
    use cli::{Environment, HelperReleaseMetadata, Terminals, run_with_environment};
    use fs_err::File;
    use insta::{Settings, assert_debug_snapshot};
    use platform::{
        DAEMON_REGISTRATION_LABEL, DaemonRegistrationConfig, HELPER_PROTOCOL_VERSION,
        KeychainCertificate, LocalCa, PRIVILEGED_HELPER_VERSION, PrivilegedHelperStatus,
    };
    use protocol::{DaemonCommand, DaemonEvent, DaemonResponse, ManagedResourceUpdateCheck};
    use resources::testing::ScriptedClient;
    use resources::{ResourceHttpClient, ResourcesError};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use state::testing::{initialized_home, test_home};
    use state::{PvPaths, ReleaseChannel, app_release};

    const APP_MANIFEST_URL: &str = "https://updates.example.test/pv-app-manifest.json";
    const APP_BINARY_URL: &str = "https://downloads.example.test/pv/99.0.0/pv-darwin-arm64";
    const APP_BINARY: &[u8] = b"pv 99.0.0\n";
    const APP_BINARY_SHA256: &str =
        "8ea25dd074960f84dcf50e5432a5953d5d8d907eb0cb2edf02a9757d3e02f24b";
    const ORIGINAL_HELPER: &[u8] = b"pv helper (old)\n";
    const NEW_HELPER: &[u8] = b"pv helper (new)\n";
    const CURRENT_APP_VERSION: &str = env!("CARGO_PKG_VERSION");

    type KickstartAction = fn(&PvPaths) -> anyhow::Result<()>;

    enum HelperInstall {
        Succeed,
        Reject(&'static str),
        Warn(&'static str),
        BlockPromotion,
        UnblockPromotion,
    }

    struct TestEnvironment {
        paths: PvPaths,
        client: ScriptedClient,
        operations: RefCell<Vec<String>>,
        execs: RefCell<Vec<(PathBuf, Vec<String>)>>,
        launch_agent_unloaded: bool,
        first_kickstart: Cell<Option<KickstartAction>>,
        helper_status: RefCell<Option<PrivilegedHelperStatus>>,
        trusted_certificates: RefCell<Vec<KeychainCertificate>>,
        fail_ca_install: Cell<bool>,
        helper_protocol_mismatch: bool,
        helper_installs: RefCell<VecDeque<HelperInstall>>,
        terminal_width: Cell<Option<usize>>,
    }

    impl TestEnvironment {
        fn new(paths: &PvPaths, client: ScriptedClient) -> Self {
            Self {
                paths: paths.clone(),
                client,
                operations: RefCell::new(Vec::new()),
                execs: RefCell::new(Vec::new()),
                launch_agent_unloaded: false,
                first_kickstart: Cell::new(None),
                helper_status: RefCell::new(Some(current_helper())),
                trusted_certificates: RefCell::default(),
                fail_ca_install: Cell::default(),
                helper_protocol_mismatch: false,
                helper_installs: RefCell::default(),
                terminal_width: Cell::new(None),
            }
        }

        fn new_app(paths: &PvPaths) -> Self {
            Self::new_app_with_helper(paths, PRIVILEGED_HELPER_VERSION, HELPER_PROTOCOL_VERSION)
        }

        fn new_app_with_helper(paths: &PvPaths, helper: &str, protocol: u32) -> Self {
            let manifest = app_manifest(
                "99.0.0",
                helper,
                protocol,
                APP_BINARY_SHA256,
                APP_BINARY.len(),
            );
            Self::new(paths, app_update_client(&manifest))
        }

        fn assert_no_requests(&self) {
            assert!(self.client.text_requests().is_empty());
            assert_eq!(self.client.byte_request_count(), 0);
        }

        fn run_with_daemon(
            &self,
            args: &[&str],
            exchanges: impl IntoIterator<Item = Exchange>,
        ) -> anyhow::Result<RunOutput> {
            daemon_fixture::run(&self.paths, self, args, exchanges)
        }

        fn run_failed_activation(&self, rollback: Option<Exchange>) -> anyhow::Result<RunOutput> {
            let failure = daemon_error_response("updated daemon boot failed");
            self.run_with_daemon(&["update"], [failure].into_iter().chain(rollback))
        }

        fn run_successful_update(
            &self,
            exchange: Exchange,
            terminal: bool,
            stale_registration: bool,
        ) -> anyhow::Result<RunOutput> {
            let paths = &self.paths;
            if stale_registration {
                write_launch_agent(paths, &paths.home().join("old-pv"))?;
            }
            let mut arguments = vec!["update"];
            if terminal {
                self.terminal_width.set(Some(100));
                arguments.push("--no-color");
            }
            let output = self.run_with_daemon(&arguments, [exchange])?;
            let plist = state::fs::read_to_string(&daemon_registration_path(paths))?;
            assert_eq!(
                DaemonRegistrationConfig::parse(&plist),
                Some(DaemonRegistrationConfig::new(
                    paths.active_pv_binary(),
                    paths.logs().join("launchd.out.log"),
                    paths.logs().join("launchd.err.log"),
                ))
            );
            Ok(output)
        }

        fn operations(&self) -> Vec<String> {
            self.operations.borrow().clone()
        }

        fn execs(&self) -> Vec<(PathBuf, Vec<String>)> {
            self.execs.borrow().clone()
        }

        fn on_first_kickstart(self, action: KickstartAction) -> Self {
            self.first_kickstart.set(Some(action));
            self
        }

        fn register_helper(&self, version: &str) {
            self.helper_status.replace(Some(PrivilegedHelperStatus {
                version: version.to_string(),
                ..current_helper()
            }));
        }

        fn with_missing_helper(self) -> Self {
            self.helper_status.replace(None);
            self
        }

        fn with_installs(self, installs: impl IntoIterator<Item = HelperInstall>) -> Self {
            self.helper_installs.borrow_mut().extend(installs);
            self
        }
    }

    fn remove_previous_binary(paths: &PvPaths) -> anyhow::Result<()> {
        state::fs::remove_file_if_exists(&paths.app_release_binary(CURRENT_APP_VERSION))?;
        Ok(())
    }

    impl Environment for TestEnvironment {
        fn trusted_ca_certificates(&self) -> platform::Result<Vec<KeychainCertificate>> {
            Ok(self.trusted_certificates.borrow().clone())
        }

        fn trust_system_ca(&self, certificate_path: &Utf8Path) -> platform::Result<()> {
            if self.fail_ca_install.take() {
                return Err(platform::PlatformError::PrivilegedHelperUnavailable);
            }
            trust_certificate(
                &mut self.trusted_certificates.borrow_mut(),
                certificate_path,
            )?;
            Ok(())
        }

        fn untrust_system_ca(&self, fingerprint: &str) -> platform::Result<()> {
            self.trusted_certificates
                .borrow_mut()
                .retain(|entry| entry.metadata.fingerprint != fingerprint);
            Ok(())
        }

        fn daemon_process_for_stop(
            &self,
            _paths: &PvPaths,
        ) -> daemon::Result<Option<daemon::DaemonProcess>> {
            // The protocol fixture has no separate daemon process to unload.
            Ok(None)
        }

        fn home_dir(&self) -> Option<PathBuf> {
            Some(self.paths.home().as_std_path().to_path_buf())
        }

        fn current_dir(&self) -> io::Result<PathBuf> {
            Ok(self.paths.home().as_std_path().to_path_buf())
        }

        fn current_exe(&self) -> io::Result<PathBuf> {
            Ok(PathBuf::from("/bin/pv"))
        }

        fn terminals(&self) -> Terminals {
            let width = self.terminal_width.get();
            Terminals {
                stdout: width.is_some(),
                width,
                ..Terminals::default()
            }
        }

        fn exec(
            &self,
            program: &Path,
            args: &[String],
            env: &[(OsString, OsString)],
        ) -> io::Result<ExitCode> {
            assert!(env.is_empty());
            self.execs
                .borrow_mut()
                .push((program.to_path_buf(), args.to_vec()));
            // Release both locks before the new CLI takes over.
            let _update = state::UpdateLock::acquire(&self.paths).unwrap();
            let _jobs = state::JobsLock::acquire(&self.paths).unwrap();

            Ok(ExitCode::SUCCESS)
        }

        fn target_platform(&self) -> resources::Result<resources::TargetPlatform> {
            Ok(resources::TargetPlatform::DarwinArm64)
        }

        fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
            Some(&self.client)
        }

        fn enable_daemon_registration(&self, plist_path: &Utf8Path) -> platform::Result<()> {
            self.operations
                .borrow_mut()
                .push(format!("bootstrap {plist_path}"));

            Ok(())
        }

        fn stop_daemon_registration(&self) -> platform::Result<()> {
            self.operations
                .borrow_mut()
                .push(format!("bootout {DAEMON_REGISTRATION_LABEL}"));

            if self.launch_agent_unloaded {
                return Err(platform::PlatformError::LaunchAgent(
                    "Boot-out failed: 3: No such process".to_string(),
                ));
            }

            Ok(())
        }

        fn restart_daemon_registration(&self) -> platform::Result<()> {
            self.operations
                .borrow_mut()
                .push(format!("kickstart {DAEMON_REGISTRATION_LABEL}"));
            if let Some(action) = self.first_kickstart.take() {
                action(&self.paths)
                    .map_err(|error| platform::PlatformError::LaunchAgent(error.to_string()))?;
            }
            Ok(())
        }

        fn privileged_helper_status(&self) -> platform::Result<PrivilegedHelperStatus> {
            if self.helper_protocol_mismatch {
                return Err(platform::PlatformError::PrivilegedHelperProtocolMismatch {
                    expected: platform::HELPER_PROTOCOL_VERSION,
                    actual: platform::HELPER_PROTOCOL_VERSION + 1,
                });
            }

            self.helper_status
                .borrow()
                .clone()
                .ok_or(platform::PlatformError::PrivilegedHelperUnavailable)
        }

        fn install_privileged_helper(
            &self,
            candidate_path: &Utf8Path,
            _prepared_directory: &Utf8Path,
            release: &HelperReleaseMetadata,
        ) -> platform::Result<platform::PrivilegedHelperInstallOutcome> {
            assert_eq!(
                sha256(&fs_err::read(candidate_path).unwrap()),
                release.sha256
            );
            let install = self
                .helper_installs
                .borrow_mut()
                .pop_front()
                .unwrap_or(HelperInstall::Succeed);
            if let HelperInstall::Reject(message) = install {
                return Err(platform::PlatformError::PrivilegedHelperInstallation(
                    message.into(),
                ));
            }
            let status = PrivilegedHelperStatus {
                version: release.version.clone(),
                protocol_version: release.protocol_version,
                owner_uid: 501,
            };
            self.helper_status.replace(Some(status.clone()));
            self.operations.borrow_mut().push(format!(
                "install helper {candidate_path} sha256 {}",
                release.sha256
            ));
            let mut cleanup_warning = None;
            let metadata = self
                .paths
                .app_release_helper(CURRENT_APP_VERSION)
                .with_file_name("pv-helper.json");
            match install {
                HelperInstall::Warn(message) => cleanup_warning = Some(message.into()),
                HelperInstall::BlockPromotion => {
                    state::fs::remove_file_if_exists(&metadata).unwrap();
                    state::fs::ensure_user_dir(&metadata).unwrap();
                }
                HelperInstall::UnblockPromotion => state::fs::delete_dir_all(&metadata).unwrap(),
                _ => {}
            }
            Ok(platform::PrivilegedHelperInstallOutcome {
                status,
                cleanup_warning,
            })
        }

        fn remove_privileged_helper(&self) -> platform::Result<()> {
            self.helper_status.replace(None);
            self.operations
                .borrow_mut()
                .push("remove helper".to_string());

            Ok(())
        }
    }

    #[test]
    fn update_check_reports_app_helper_and_managed_resource_states() -> anyhow::Result<()> {
        let available_app =
            check_manifest("99.0.0", PRIVILEGED_HELPER_VERSION, HELPER_PROTOCOL_VERSION);
        let mut unavailable: Value = serde_json::from_str(&available_app)?;
        unavailable["assets"].as_array_mut().unwrap().remove(0);
        let unavailable_app = unavailable.to_string();
        let older_app = check_manifest("0.1.0", PRIVILEGED_HELPER_VERSION, HELPER_PROTOCOL_VERSION);
        let helper_protocol_change =
            check_manifest(CURRENT_APP_VERSION, "5.1.0", HELPER_PROTOCOL_VERSION + 1);
        let plain = &["update", "--check"][..];
        let terminal = &["update", "--check", "--no-color"][..];
        let (_tempdir, paths) = initialized_home()?;
        let mixed = [
            json!({
                "resource": "redis", "track": "8.8", "status": "update_available",
                "current_artifact_version": "8.8.0-pv1", "latest_artifact_version": "8.8.1-pv1"
            }),
            json!({
                "resource": "composer", "track": "2", "status": "current",
                "current_artifact_version": "2.9.0-pv1", "latest_artifact_version": "2.9.0-pv1"
            }),
            json!({
                "resource": "redis", "track": "7.2", "status": "revoked",
                "current_artifact_version": "7.2.0-pv1", "latest_artifact_version": "7.2.1-pv1",
                "current_revocation": {"artifact_version": "7.2.0-pv1", "reason": "security vulnerability"},
                "latest_revocation": {"artifact_version": "7.2.2-pv1", "reason": "broken package"}
            }),
            json!({
                "resource": "frankenphp", "track": "8.4", "status": "revoked",
                "current_artifact_version": "8.4.8-pv1", "reason": "no replacement PHP pair",
                "current_revocation": {"artifact_version": "8.4.8-pv1", "reason": "bad build"}
            }),
            json!({
                "resource": "mysql", "track": "8.4", "status": "blocked",
                "current_artifact_version": "8.4.0-pv1",
                "blocked_by": {"minimum_pv_version": "0.5.0", "current_pv_version": "0.1.0"}
            }),
            json!({
                "resource": "caddy", "track": "2", "status": "blocked",
                "current_artifact_version": "2.9.0-pv1", "reason": "no installable artifact"
            }),
            json!({
                "resource": "postgres", "track": "17", "status": "failed",
                "current_artifact_version": "17.2.0-pv1", "reason": "current pointer is missing"
            }),
            json!({
                "resource": "mailpit", "track": "1", "status": "unavailable",
                "current_artifact_version": "1.9.0-pv1", "reason": "ambiguous artifact selection"
            }),
        ].map(|mut row| {
            let path = paths.resources()
                .join(row["resource"].as_str().unwrap())
                .join(row["track"].as_str().unwrap())
                .join("releases")
                .join(row["current_artifact_version"].as_str().unwrap());
            row["current_artifact_path"] = json!(path);
            serde_json::from_value(row).unwrap()
        });
        let single = &mixed[..1];

        for (name, manifest, arguments, tracks) in [
            (
                "update_check_reports_app_and_managed_resource_updates",
                &available_app,
                plain,
                &mixed[..],
            ),
            (
                "update_check_json_reports_app_and_managed_resource_updates",
                &available_app,
                &["update", "--check", "--json"],
                single,
            ),
            (
                "update_check_on_a_terminal_renders_status_rows",
                &available_app,
                terminal,
                &mixed,
            ),
            (
                "update_check_reports_unavailable_app_version_plain",
                &unavailable_app,
                plain,
                single,
            ),
            (
                "update_check_on_a_terminal_reports_unavailable_app_version",
                &unavailable_app,
                terminal,
                single,
            ),
            (
                "update_check_on_a_terminal_reports_retained_helper_protocol",
                &older_app,
                terminal,
                single,
            ),
            (
                "update_check_marks_helper_only_protocol_change_unavailable",
                &helper_protocol_change,
                plain,
                single,
            ),
            (
                "update_check_marks_helper_only_protocol_change_unavailable_terminal",
                &helper_protocol_change,
                terminal,
                single,
            ),
        ] {
            let environment =
                TestEnvironment::new(&paths, ScriptedClient::default().with_text(manifest));
            if arguments == terminal {
                environment.terminal_width.set(Some(100));
            }
            let response = DaemonResponse::ok_update_check(
                "Managed Resource update check completed",
                ManagedResourceUpdateCheck {
                    managed_resources: tracks.to_vec(),
                },
            );
            let output = environment.run_with_daemon(
                arguments,
                [
                    health_response(),
                    (
                        DaemonCommand::ManagedResourceUpdateCheck,
                        serde_json::to_string(&response)?,
                    ),
                ],
            )?;
            assert_update_snapshot(name, output);
        }
        Ok(())
    }

    #[test]
    fn update_check_reports_missing_daemon_before_fetching_manifests() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let environment = TestEnvironment::new(&paths, ScriptedClient::default());

        let output = run_pv(&["update", "--check"], &environment)?;

        environment.assert_no_requests();
        assert_debug_snapshot!(output);

        Ok(())
    }

    #[test]
    fn update_check_reports_daemon_and_app_manifest_failures() -> anyhow::Result<()> {
        let daemon_rejected = (
            DaemonCommand::ManagedResourceUpdateCheck,
            json!(DaemonResponse::error(
                "unrecognized daemon command; if PV was updated, run `pv daemon:restart`",
            ))
            .to_string(),
        );
        let cases = [
            (
                "update_check_reports_daemon_rejected",
                vec![health_response(), daemon_rejected],
                ScriptedClient::default().with_text(&check_manifest(
                    "99.0.0",
                    PRIVILEGED_HELPER_VERSION,
                    HELPER_PROTOCOL_VERSION,
                )),
            ),
            (
                "update_check_reports_app_manifest_parse_failure",
                vec![health_response()],
                ScriptedClient::default().with_text("not json"),
            ),
            (
                "update_check_reports_app_manifest_network_failure",
                vec![health_response()],
                ScriptedClient::default().with_text_error(ResourcesError::HttpRequestFailed {
                    url: APP_MANIFEST_URL.to_string(),
                    reason: "network error".to_string(),
                }),
            ),
        ];

        for (name, daemon_responses, client) in cases {
            let (_tempdir, paths) = initialized_home()?;
            let environment = TestEnvironment::new(&paths, client.clone());

            let output = environment.run_with_daemon(&["update", "--check"], daemon_responses)?;
            assert_eq!(
                client.text_requests(),
                [resources::app_update::default_app_update_manifest_url()]
            );
            assert_debug_snapshot!(name, output);
        }

        Ok(())
    }

    #[test]
    fn switching_channel_persists_without_an_app_update() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let manifest = check_manifest(
            CURRENT_APP_VERSION,
            PRIVILEGED_HELPER_VERSION,
            HELPER_PROTOCOL_VERSION,
        );
        let mut beta: Value = serde_json::from_str(&manifest)?;
        beta["channel"] = json!("beta");
        let client = ScriptedClient::default()
            .with_text(&beta.to_string())
            .with_text(&beta.to_string())
            .with_text(&manifest);
        let environment = TestEnvironment::new(&paths, client);
        for (args, channel) in [
            (&["update", "--channel", "beta"][..], ReleaseChannel::Beta),
            (&["update"][..], ReleaseChannel::Beta),
            (
                &["update", "--channel", "stable"][..],
                ReleaseChannel::Stable,
            ),
        ] {
            let output = environment.run_with_daemon(args, [job_response("current")])?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            assert_eq!(ReleaseChannel::load(&paths)?, channel);
        }
        assert_eq!(
            environment.client.text_requests(),
            [
                "https://blob.pv.prvious.dev/channels/beta/app.json",
                "https://blob.pv.prvious.dev/channels/beta/app.json",
                "https://blob.pv.prvious.dev/channels/stable/app.json",
            ]
        );
        assert!(environment.operations().is_empty());
        assert!(environment.execs().is_empty());
        Ok(())
    }

    #[test]
    fn update_migrates_the_ca_and_reconciles_even_when_resources_are_current() -> anyhow::Result<()>
    {
        let manifest = check_manifest(
            CURRENT_APP_VERSION,
            PRIVILEGED_HELPER_VERSION,
            HELPER_PROTOCOL_VERSION,
        );
        for trusted in [true, false] {
            let (_tempdir, paths) = installed_app()?;
            let environment =
                TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest));
            let previous = pv_fake::seed_local_ca(&paths)?;
            if trusted {
                environment.trust_system_ca(&paths.ca_certificate())?;
            }
            let old_key = paths.certificates().join("ca-key.pem");
            state::fs::remove_file(&paths.ca_intermediate_certificate())?;
            state::fs::remove_file(&paths.ca_intermediate_key())?;
            pv_fake::write_fixture(&old_key, "legacy key")?;

            let output = daemon_fixture::serve(
                &paths,
                1,
                || run_pv(&["update"], &environment),
                |_| {
                    assert!(paths.pending_ca_reconciliation().exists());
                    assert!(!paths.pending_ca_trust().exists());
                    Ok(job_response(
                        "updated 0 artifact(s); reconciled: Gateway ready",
                    ))
                },
            )?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            let ca = LocalCa::read(&paths)?;
            assert_ne!(ca.metadata, previous.metadata);
            assert!(!state::fs::path_entry_exists(&old_key)?);
            let certificates = environment.trusted_certificates.take();
            assert_eq!(certificates.len(), usize::from(trusted));
            if trusted {
                assert_eq!(certificates[0].metadata, ca.metadata);
            }
        }
        Ok(())
    }

    #[test]
    fn update_retries_interrupted_ca_trust_unless_the_user_untrusted_it() -> anyhow::Result<()> {
        let manifest = check_manifest(
            CURRENT_APP_VERSION,
            PRIVILEGED_HELPER_VERSION,
            HELPER_PROTOCOL_VERSION,
        );
        for untrust in [false, true] {
            let (_tempdir, paths) = installed_app()?;
            let environment = TestEnvironment::new(
                &paths,
                ScriptedClient::default()
                    .with_text(&manifest)
                    .with_text(&manifest),
            );
            let previous = pv_fake::seed_local_ca(&paths)?;
            environment.trust_system_ca(&paths.ca_certificate())?;
            state::fs::remove_file(&paths.ca_intermediate_key())?;
            environment.fail_ca_install.set(true);
            let failed = run_pv(&["update"], &environment)?;
            assert_eq!(failed.exit_code, ExitCode::FAILURE, "{failed:?}");
            let replacement = LocalCa::read(&paths)?.metadata;
            assert_ne!(replacement, previous.metadata);
            assert!(environment.trusted_certificates.borrow().is_empty());
            assert_eq!(
                state::fs::read_to_string(&paths.pending_ca_trust())?,
                replacement.fingerprint
            );
            assert!(paths.pending_ca_reconciliation().exists());

            if untrust {
                let output = run_pv(&["ca:untrust"], &environment)?;
                assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
            }
            let retry = environment.run_with_daemon(&["update"], [job_response("current")])?;
            assert_eq!(retry.exit_code, ExitCode::SUCCESS, "{retry:?}");
            assert_eq!(LocalCa::read(&paths)?.metadata, replacement);
            let trusted = environment.trusted_certificates.take();
            assert_eq!(trusted.len(), usize::from(!untrust));
            if !untrust {
                assert_eq!(trusted[0].metadata, replacement);
            }
            assert!(!paths.pending_ca_trust().exists());
        }
        Ok(())
    }

    // Finish startup when the continuation reports that it's waiting for the jobs lock.
    struct StartupJob(Option<state::JobsLock>);

    impl io::Write for StartupJob {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.take();
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn update_continuation_waits_for_startup_before_migrating_the_ca() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment = TestEnvironment::new(&paths, ScriptedClient::default());
        let previous = pv_fake::seed_local_ca(&paths)?;
        state::fs::remove_file(&paths.ca_intermediate_key())?;
        let mut startup = StartupJob(Some(state::JobsLock::acquire(&paths)?));
        let code = daemon_fixture::serve(
            &paths,
            1,
            || {
                run_with_environment(
                    ["pv", "internal:update-managed-resources"],
                    &environment,
                    &mut Vec::new(),
                    &mut startup,
                )
            },
            |_| Ok(job_response("current")),
        )?;
        assert_eq!(code, ExitCode::SUCCESS);
        assert_ne!(LocalCa::read(&paths)?.metadata, previous.metadata);
        Ok(())
    }

    #[test]
    fn update_reports_current_app_without_restarting_daemon() -> anyhow::Result<()> {
        let manifest = check_manifest(
            CURRENT_APP_VERSION,
            PRIVILEGED_HELPER_VERSION,
            HELPER_PROTOCOL_VERSION,
        );
        for (name, summary, terminal, stale_registration) in [
            (
                "update_reports_current_app_without_restarting_daemon",
                "current",
                false,
                false,
            ),
            (
                "update_on_a_terminal_renders_a_flow",
                "updated 2 artifact(s); reconciled: system ok",
                true,
                true,
            ),
        ] {
            let (_tempdir, paths) = installed_app()?;
            let environment =
                TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest));
            let output = environment.run_successful_update(
                job_response(summary),
                terminal,
                stale_registration,
            )?;
            assert_active_version(&paths, CURRENT_APP_VERSION)?;
            assert!(environment.operations().is_empty(), "{name}");
            assert!(environment.execs().is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_repairs_missing_helper_or_upgrades_it_from_an_older_app_manifest()
    -> anyhow::Result<()> {
        for version in [CURRENT_APP_VERSION, "0.1.0"] {
            let (_tempdir, paths) = installed_app()?;
            let manifest = check_manifest(version, "5.1.0", HELPER_PROTOCOL_VERSION);
            let mut environment = TestEnvironment::new(&paths, helper_update_client(&manifest));
            if version == CURRENT_APP_VERSION {
                environment = environment.with_missing_helper();
            }
            let output = environment.run_with_daemon(&["update"], [job_response("current")])?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS);
            assert_active_version(&paths, CURRENT_APP_VERSION)?;
            assert_release_helper(
                &paths,
                CURRENT_APP_VERSION,
                "5.1.0",
                HELPER_PROTOCOL_VERSION,
                NEW_HELPER,
            )?;
            let operations = environment.operations();
            assert_eq!(operations.len(), 1);
            assert!(operations[0].contains("downloads/pv-helper-5.1.0-"));
            assert!(operations[0].ends_with(&format!("sha256 {}", sha256(NEW_HELPER))));
            assert!(
                output
                    .stdout
                    .contains("Privileged helper: updated to 5.1.0 (protocol 5)")
            );
            assert_eq!(
                output.stdout.contains("app manifest 0.1.0 is older"),
                version == "0.1.0"
            );
        }
        Ok(())
    }

    #[test]
    fn update_cannot_downgrade_a_newer_helper_across_protocols() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let manifest = check_manifest("99.0.0", "4.0.0", HELPER_PROTOCOL_VERSION - 1);
        let environment =
            TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest));
        let output = run_pv(&["update"], &environment)?;
        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(environment.client.byte_request_count(), 0);
        assert!(environment.operations().is_empty());
        assert_active_version(&paths, CURRENT_APP_VERSION)?;
        Ok(())
    }

    #[test]
    fn update_rejects_helper_only_protocol_change_before_download() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let manifest = check_manifest(CURRENT_APP_VERSION, "5.1.0", HELPER_PROTOCOL_VERSION + 1);
        let environment =
            TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest));

        let output = run_pv(&["update"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(
            output
                .stderr
                .contains("requires a matching PV application update")
        );
        assert_active_version(&paths, CURRENT_APP_VERSION)?;
        assert!(environment.operations().is_empty());

        Ok(())
    }

    #[test]
    fn update_rejects_a_helper_it_could_not_roll_back_to() -> anyhow::Result<()> {
        type Prepare = fn(&mut TestEnvironment) -> anyhow::Result<()>;
        let cases: [(&str, Prepare); 3] = [
            (
                "update_rejects_protocol_mismatched_helper_that_cannot_be_rolled_back",
                |environment| {
                    environment.helper_protocol_mismatch = true;
                    Ok(())
                },
            ),
            (
                "update_rejects_registered_helper_identity_that_cannot_be_rolled_back",
                |environment| {
                    environment.register_helper("0.9.0");
                    Ok(())
                },
            ),
            (
                "update_rejects_corrupt_release_helper_without_leaving_a_rollback_candidate",
                |environment| {
                    fs_err::write(
                        environment.paths.app_release_helper(CURRENT_APP_VERSION),
                        b"corrupt helper\n",
                    )?;
                    Ok(())
                },
            ),
        ];
        for (name, prepare) in cases {
            let (_tempdir, paths) = installed_app()?;
            let mut environment = TestEnvironment::new(
                &paths,
                ScriptedClient::default().with_text(&helper_only_update_manifest()),
            );
            prepare(&mut environment)?;
            let output = run_pv(&["update"], &environment)?;

            assert!(environment.operations().is_empty(), "{name}");
            assert!(update_temporary_files(&paths)?.is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn failed_helper_only_update_preserves_registered_and_release_helpers() -> anyhow::Result<()> {
        for installs in [
            vec![HelperInstall::Reject("authentication cancelled")],
            vec![
                HelperInstall::BlockPromotion,
                HelperInstall::UnblockPromotion,
            ],
        ] {
            let (_tempdir, paths) = installed_app()?;
            let attempts = installs.len();
            let environment =
                TestEnvironment::new(&paths, helper_update_client(&helper_only_update_manifest()))
                    .with_installs(installs);

            let output = run_pv(&["update"], &environment)?;

            assert_eq!(output.exit_code, ExitCode::FAILURE);
            assert_eq!(environment.operations().len(), attempts, "{output:?}");
            assert_eq!(environment.privileged_helper_status()?, current_helper());
            assert_release_helper(
                &paths,
                CURRENT_APP_VERSION,
                PRIVILEGED_HELPER_VERSION,
                HELPER_PROTOCOL_VERSION,
                ORIGINAL_HELPER,
            )?;
            assert!(update_temporary_files(&paths)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn update_ignores_helper_identity_from_an_older_app_manifest() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let manifest = check_manifest("0.1.0", "5.0.0", HELPER_PROTOCOL_VERSION + 1);
        let environment =
            TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest));

        environment.register_helper("5.0.0");
        let output = environment.run_with_daemon(&["update"], [job_response("current")])?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(
            output
                .stdout
                .contains("Privileged helper: retained 5.0.0 (protocol 5)")
        );
        assert!(output.stdout.contains("app manifest 0.1.0 is older"));
        assert!(environment.operations().is_empty());

        Ok(())
    }

    #[test]
    fn update_does_not_activate_app_when_required_helper_update_fails() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment = TestEnvironment::new_app(&paths)
            .with_missing_helper()
            .with_installs([HelperInstall::Reject("authentication cancelled")]);

        let output = run_pv(&["update"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_original_app(&paths)?;
        assert_eq!(environment.operations(), ["remove helper"]);
        assert!(output.stderr.contains("authentication cancelled"));

        Ok(())
    }

    #[test]
    fn update_downloads_and_activates_new_app_then_reexecs_managed_resource_continuation()
    -> anyhow::Result<()> {
        let current = daemon::PROTOCOL_VERSION;
        for (terminal, stale_registration, unloaded, version) in [
            (false, false, false, current),
            (true, true, false, current),
            // Bootstrap even when bootout reports no such process.
            (false, false, true, current),
            // After activation the old CLI may be talking to a newer daemon.
            (false, false, false, current + 1),
        ] {
            let (_tempdir, paths) = installed_app()?;
            for file in ["env.sh", "env.fish"] {
                state::fs::write_sensitive_file(&paths.bin().join(file), "old release")?;
            }
            // Activation prunes the older release and retains the one it replaced.
            install_binary(&paths, "0.0.9", b"pv 0.0.9\n")?;
            let mut environment = TestEnvironment::new_app(&paths).on_first_kickstart(|paths| {
                // The new binary is active before its continuation has run.
                for file in ["env.sh", "env.fish"] {
                    assert!(!paths.bin().join(file).exists());
                }
                assert!(matches!(
                    state::UpdateLock::acquire(paths),
                    Err(state::StateError::CoordinationLockHeld { .. })
                ));
                assert!(matches!(
                    state::JobsLock::acquire(paths),
                    Err(state::StateError::CoordinationLockHeld { .. })
                ));
                Ok(())
            });
            environment.launch_agent_unloaded = unloaded;
            let mut continuation = vec!["internal:update-managed-resources".to_string()];
            let name = if terminal {
                continuation.push("--no-color".to_string());
                "update_on_a_terminal_forwards_no_color_to_the_continuation"
            } else {
                "update_downloads_and_activates_new_app_then_reexecs_managed_resource_continuation"
            };
            let output = environment.run_successful_update(
                health_reply(version, DaemonResponse::ok("daemon healthy")),
                terminal,
                stale_registration,
            )?;
            let mut releases = state::fs::read_dir_paths(&paths.app_releases_dir())?
                .into_iter()
                .map(|path| path.file_name().unwrap_or("").to_string())
                .collect::<Vec<_>>();
            releases.sort();
            assert_eq!(releases, [CURRENT_APP_VERSION, "99.0.0"]);

            assert_active_version(&paths, "99.0.0")?;
            assert_release_helper(
                &paths,
                "99.0.0",
                PRIVILEGED_HELPER_VERSION,
                HELPER_PROTOCOL_VERSION,
                ORIGINAL_HELPER,
            )?;
            assert_eq!(
                state::fs::read_to_string(&paths.app_release_binary("99.0.0"))?,
                "pv 99.0.0\n"
            );
            assert_eq!(environment.operations(), restart_operations(&paths));
            assert_eq!(
                environment.execs(),
                vec![(
                    paths.active_pv_binary().as_std_path().to_path_buf(),
                    continuation
                )]
            );
            let _update = state::UpdateLock::acquire(&paths)?;
            let _jobs = state::JobsLock::acquire(&paths)?;
            assert_update_snapshot(name, (output, releases));
        }

        Ok(())
    }

    #[test]
    fn update_installs_combined_helper_before_committing_new_app_release() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment =
            TestEnvironment::new_app_with_helper(&paths, "5.1.0", HELPER_PROTOCOL_VERSION + 1);

        let output = environment.run_with_daemon(&["update"], [health_response()])?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_active_version(&paths, "99.0.0")?;
        assert_release_helper(
            &paths,
            "99.0.0",
            "5.1.0",
            HELPER_PROTOCOL_VERSION + 1,
            NEW_HELPER,
        )?;
        let mut expected = vec![format!(
            "install helper {} sha256 {}",
            paths.app_release_helper("99.0.0"),
            sha256(NEW_HELPER)
        )];
        expected.extend(restart_operations(&paths));
        assert_eq!(environment.operations(), expected);
        assert!(output.stdout.contains(&format!(
            "Privileged helper: updated to 5.1.0 (protocol {})",
            HELPER_PROTOCOL_VERSION + 1
        )));

        Ok(())
    }

    #[test]
    fn internal_managed_resource_continuation_skips_app_phase_and_submits_update_job()
    -> anyhow::Result<()> {
        for (name, terminal, stale_registration) in [
            (
                "internal_managed_resource_continuation_skips_app_phase_and_submits_update_job",
                false,
                false,
            ),
            (
                "internal_managed_resource_continuation_on_a_terminal_resumes_the_flow",
                true,
                false,
            ),
            // The previous release restarted the daemon from its own LaunchAgent.
            (
                "internal_managed_resource_continuation_skips_app_phase_and_submits_update_job",
                false,
                true,
            ),
        ] {
            let (_tempdir, paths) = installed_app()?;
            let registration = daemon_registration_path(&paths);
            let current = state::fs::read_to_string(&registration)?;
            if stale_registration {
                state::fs::write_sensitive_file(
                    &registration,
                    &launch_agent_without_process_type(&paths)?,
                )?;
            }
            let environment = TestEnvironment::new(&paths, ScriptedClient::default());
            let mut arguments = vec!["internal:update-managed-resources"];
            if terminal {
                environment.terminal_width.set(Some(100));
                arguments.push("--no-color");
            }

            let output = environment.run_with_daemon(
                &arguments,
                stale_registration
                    .then(health_response)
                    .into_iter()
                    .chain([job_response(
                        "updated 2 artifact(s); reconciled: Gateway runtime skipped",
                    )]),
            )?;

            assert_shell_files(&paths)?;
            if stale_registration {
                assert_eq!(environment.operations(), restart_operations(&paths));
            } else {
                assert!(environment.operations().is_empty(), "{name}");
            }
            assert_eq!(state::fs::read_to_string(&registration)?, current);
            environment.assert_no_requests();
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_commands_reject_held_locks_before_any_work() -> anyhow::Result<()> {
        let (_tempdir, paths) = initialized_home()?;
        let environment = TestEnvironment::new(&paths, ScriptedClient::default());

        let update_lock = state::UpdateLock::acquire(&paths)?;
        let blocked = "update_lock_blocks_check_and_continuation";
        for (name, arguments) in [
            (
                "update_rejects_concurrent_update_lock_before_fetching_manifest",
                &["update"][..],
            ),
            (blocked, &["update", "--check"][..]),
            (blocked, &["internal:update-managed-resources"][..]),
        ] {
            let output = run_pv(arguments, &environment)?;

            assert!(
                output.stderr.contains(paths.update_lock().as_str()),
                "{name}"
            );
            assert_update_snapshot(name, output);
        }
        environment.terminal_width.set(Some(100));
        let terminal = run_pv(&["update", "--no-color"], &environment)?;
        environment.terminal_width.set(None);
        drop(update_lock);

        assert_eq!(terminal.exit_code, ExitCode::FAILURE);
        assert_eq!(
            terminal.stdout,
            "[pv] update\n\n┌  PV update\n│\n└  ✗ PV update stopped\n"
        );

        let jobs_lock = state::JobsLock::acquire(&paths)?;
        let output = run_pv(&["update"], &environment)?;
        // The refused update released its own update lock.
        drop(state::UpdateLock::acquire(&paths)?);
        drop(jobs_lock);

        assert!(output.stderr.contains(paths.jobs_lock().as_str()));
        environment.assert_no_requests();
        assert_update_snapshot(
            "update_rejects_concurrent_jobs_lock_before_fetching_manifest",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_download_failures_leave_active_release_untouched() -> anyhow::Result<()> {
        let size = APP_BINARY.len();
        let with_newer_helper =
            |sha256: &str| app_manifest("99.0.0", "5.1.0", HELPER_PROTOCOL_VERSION, sha256, size);
        let cases = [
            (
                "update_checksum_mismatch_leaves_active_release_untouched",
                app_update_client(&with_newer_helper(&"a".repeat(64))),
            ),
            (
                "update_download_failure_removes_temporary_download",
                ScriptedClient::default()
                    .with_text(&with_newer_helper(APP_BINARY_SHA256))
                    .with_download_error(ResourcesError::HttpRequestFailed {
                        url: APP_BINARY_URL.to_string(),
                        reason: "connection reset".to_string(),
                    }),
            ),
            (
                "update_size_mismatch_leaves_active_release_untouched",
                app_update_client(&app_manifest(
                    "99.0.0",
                    PRIVILEGED_HELPER_VERSION,
                    HELPER_PROTOCOL_VERSION,
                    APP_BINARY_SHA256,
                    999,
                )),
            ),
        ];

        for (name, client) in cases {
            let (_tempdir, paths) = installed_app()?;
            let environment = TestEnvironment::new(&paths, client);

            let output = run_pv(&["update"], &environment)?;
            assert_original_app(&paths)?;
            assert!(update_temporary_files(&paths)?.is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_rolls_back_when_daemon_health_fails_after_activation() -> anyhow::Result<()> {
        let current = daemon::PROTOCOL_VERSION;
        let generic = "update_rolls_back_when_daemon_health_fails_after_activation";
        let migration = "update_reports_migration_failure_marker_after_health_failure";
        let fresh: KickstartAction = |paths| {
            state::fs::write_sensitive_file(
                &paths.daemon_startup_error(),
                r#"{"kind":"migration_failed","message":"migration 7 (resource_port_roles) failed"}"#,
            )?;
            Ok(())
        };
        let malformed: KickstartAction = |paths| {
            state::fs::write_sensitive_file(
                &paths.daemon_startup_error(),
                r#"{"kind":{"migration_failed":null},"message":"invalid marker"}"#,
            )?;
            Ok(())
        };
        for (version, stale, action, name) in [
            (current, false, None, generic),
            (current + 1, false, None, generic),
            (current, true, None, generic),
            (current, false, Some(malformed), generic),
            (current, false, Some(fresh), migration),
        ] {
            let (_tempdir, paths) = installed_app()?;
            let mut environment = TestEnvironment::new_app(&paths);
            if stale {
                state::fs::write_sensitive_file(
                    &paths.daemon_startup_error(),
                    r#"{"kind":"migration_failed","message":"stale migration failure"}"#,
                )?;
            }
            if let Some(action) = action {
                environment = environment.on_first_kickstart(action);
            }
            let output = environment.run_with_daemon(
                &["update"],
                [
                    health_reply(version, DaemonResponse::error("daemon boot failed")),
                    health_response(),
                ],
            )?;

            assert_shell_files(&paths)?;
            assert_original_app(&paths)?;
            assert_eq!(
                environment.operations(),
                [restart_operations(&paths), restart_operations(&paths)].concat()
            );
            assert!(!output.stderr.contains("stale migration failure"), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_restores_previous_helper_when_updated_app_rolls_back() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment = TestEnvironment::new_app_with_helper(&paths, "5.1.0", HELPER_PROTOCOL_VERSION)
            .with_installs([
                HelperInstall::Succeed,
                HelperInstall::Warn("installed privileged helper but could not remove lifecycle transaction files: retained rollback metadata"),
            ]);

        let output = environment.run_failed_activation(Some(health_response()))?;

        assert_active_version(&paths, CURRENT_APP_VERSION)?;
        assert_eq!(environment.privileged_helper_status()?, current_helper());
        let operations = environment.operations();
        assert!(operations.iter().any(|operation| {
            operation.contains("install helper") && operation.contains("helper-rollback")
        }));
        assert_update_snapshot(
            "update_restores_previous_helper_and_reports_cleanup_warning",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_completes_rollback_after_release_activation_sync_fails() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let bin_directory = File::open(paths.bin())?;
        let environment =
            TestEnvironment::new_app_with_helper(&paths, "5.1.0", HELPER_PROTOCOL_VERSION)
                .on_first_kickstart(|paths| {
                    fs_err::set_permissions(paths.bin(), Permissions::from_mode(0o300))?;
                    Ok(())
                });

        let result = environment.run_failed_activation(Some(health_response()));
        bin_directory.set_permissions(Permissions::from_mode(0o700))?;
        let output = result?;

        assert_active_version(&paths, CURRENT_APP_VERSION)?;
        assert_eq!(environment.privileged_helper_status()?, current_helper());
        assert!(state::fs::path_entry_exists(
            &paths.app_release_binary("99.0.0")
        )?);
        assert_rollback_helper_retained(&paths)?;
        assert_update_snapshot(
            "update_completes_rollback_after_release_activation_sync_fails",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_keeps_updated_helper_when_previous_app_cannot_be_restored() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment =
            TestEnvironment::new_app_with_helper(&paths, "5.1.0", HELPER_PROTOCOL_VERSION + 1)
                .on_first_kickstart(remove_previous_binary);

        let output = environment.run_failed_activation(None)?;

        assert_active_version(&paths, "99.0.0")?;
        assert_eq!(
            environment.privileged_helper_status()?,
            PrivilegedHelperStatus {
                version: "5.1.0".to_string(),
                protocol_version: HELPER_PROTOCOL_VERSION + 1,
                owner_uid: 501,
            }
        );
        let operations = environment.operations();
        let helper_installations = operations
            .iter()
            .filter(|operation| operation.contains("install helper"))
            .collect::<Vec<_>>();
        assert_eq!(helper_installations.len(), 1);
        assert!(!helper_installations[0].contains("helper-rollback"));
        assert_rollback_helper_retained(&paths)?;
        assert_update_snapshot(
            "update_keeps_updated_helper_when_previous_app_cannot_be_restored",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_retains_helper_candidate_when_restoring_helper_during_app_rollback_fails()
    -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment =
            TestEnvironment::new_app_with_helper(&paths, "5.1.0", HELPER_PROTOCOL_VERSION)
                .with_installs([
                    HelperInstall::Succeed,
                    HelperInstall::Reject("restoring the registered helper failed"),
                ]);

        let output = environment.run_failed_activation(None)?;

        assert_active_version(&paths, CURRENT_APP_VERSION)?;
        assert_rollback_helper_retained(&paths)?;
        assert_update_snapshot(
            "update_retains_helper_candidate_when_restoring_helper_during_app_rollback_fails",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_reports_rollback_symlink_restore_failure() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment =
            TestEnvironment::new_app(&paths).on_first_kickstart(remove_previous_binary);

        let output = environment
            .run_with_daemon(&["update"], [daemon_error_response("daemon boot failed")])?;

        assert_active_version(&paths, "99.0.0")?;
        assert_update_snapshot("update_reports_rollback_symlink_restore_failure", output);

        Ok(())
    }

    #[test]
    fn update_reports_rollback_daemon_restart_failure_after_restore() -> anyhow::Result<()> {
        let (_tempdir, paths) = installed_app()?;
        let environment = TestEnvironment::new_app(&paths);

        let output = environment
            .run_failed_activation(Some(daemon_error_response("rollback daemon boot failed")))?;

        assert_original_app(&paths)?;
        assert_update_snapshot(
            "update_reports_rollback_daemon_restart_failure_after_restore",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_preflight_failures_leave_active_release_untouched() -> anyhow::Result<()> {
        type Prepare = fn(&PvPaths) -> anyhow::Result<()>;
        let cases: [(&'static str, &str, Prepare); 3] = [
            (
                "update_fails_before_activation_when_launch_agent_is_missing",
                CURRENT_APP_VERSION,
                install_current_release,
            ),
            (
                "update_fails_before_activation_when_launch_agent_is_not_pv_owned",
                CURRENT_APP_VERSION,
                |paths| {
                    install_current_release(paths)?;
                    write_conflicting_launch_agent(paths)
                },
            ),
            (
                "update_fails_before_network_when_active_release_version_differs",
                "99.0.0",
                |paths| {
                    install_binary(paths, "99.0.0", APP_BINARY)?;
                    app_release::activate(paths, "99.0.0")?;
                    write_launch_agent(paths, &paths.active_pv_binary())
                },
            ),
        ];

        for (name, active_version, prepare) in cases {
            let (_tempdir, paths) = initialized_home()?;
            prepare(&paths)?;
            let environment = TestEnvironment::new(&paths, ScriptedClient::default());

            let output = run_pv(&["update"], &environment)?;

            assert_active_version(&paths, active_version)?;
            environment.assert_no_requests();
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    fn daemon_error_response(message: &str) -> Exchange {
        health_reply(daemon::PROTOCOL_VERSION, DaemonResponse::error(message))
    }

    fn health_reply(protocol_version: u16, mut response: DaemonResponse) -> Exchange {
        response.protocol_version = protocol_version;
        (DaemonCommand::Health, json!(response).to_string())
    }

    fn job_response(summary: &str) -> Exchange {
        let job_id = "job_1";
        let accepted = json!(DaemonResponse::accepted("job accepted", job_id));
        let completed = json!(DaemonEvent::JobCompleted { job_id, summary });
        (
            DaemonCommand::RunJob {
                kind: "update".to_string(),
                scope: "system".to_string(),
            },
            format!("{accepted}\n{completed}"),
        )
    }

    fn assert_update_snapshot(name: &'static str, snapshot: impl std::fmt::Debug) {
        let mut settings = Settings::clone_current();
        settings.add_filter(r#"/[^ \n"]+/home/\.pv"#, "<pv-home>");
        settings.add_filter(
            r#"/[^ \n"]+/home/Library/LaunchAgents/com\.prvious\.pv\.daemon\.plist"#,
            "<launch-agent>",
        );
        settings.add_filter(r"/private<tempdir>", "<tempdir>");
        settings.add_filter(r"[a-f0-9]{64}", "<sha256>");
        settings.add_filter(&CURRENT_APP_VERSION.replace('.', r"\."), "<version>");
        settings.add_filter(
            r"pv-helper-rollback-[0-9]+-[0-9]+\.tmp",
            "pv-helper-rollback-<id>.tmp",
        );
        settings.bind(|| {
            assert_debug_snapshot!(name, snapshot);
        });
    }

    fn install_binary(paths: &PvPaths, version: &str, content: &[u8]) -> anyhow::Result<()> {
        let source = paths.downloads().join(format!("pv-{version}"));
        fs_err::write(&source, content)?;
        app_release::install_binary(paths, version, &source)?;
        Ok(())
    }

    fn assert_shell_files(paths: &PvPaths) -> anyhow::Result<()> {
        for file in ["env.sh", "env.fish"] {
            let path = paths.bin().join(file);
            assert_eq!(pv_fs::file_mode(&path)?, 0o600);
            assert!(pv_fs::metadata(&path)?.len() > 0);
        }
        Ok(())
    }

    fn installed_app() -> anyhow::Result<(Utf8TempDir, PvPaths)> {
        let (directory, paths) = initialized_home()?;
        install_current_release(&paths)?;
        write_launch_agent(&paths, &paths.active_pv_binary())?;
        Ok((directory, paths))
    }

    fn install_current_release(paths: &PvPaths) -> anyhow::Result<()> {
        let content = format!("pv {CURRENT_APP_VERSION}\n");
        install_binary(paths, CURRENT_APP_VERSION, content.as_bytes())?;
        app_release::activate(paths, CURRENT_APP_VERSION)?;
        let helper_source = paths.downloads().join("current-pv-helper");
        fs_err::write(&helper_source, ORIGINAL_HELPER)?;
        let helper_path = app_release::install_helper(paths, CURRENT_APP_VERSION, &helper_source)?;
        let metadata = json!({
            "version": PRIVILEGED_HELPER_VERSION,
            "protocol_version": HELPER_PROTOCOL_VERSION,
            "sha256": sha256(ORIGINAL_HELPER),
        });
        state::fs::write_sensitive_file(
            &helper_path.with_file_name("pv-helper.json"),
            &metadata.to_string(),
        )?;
        Ok(())
    }

    fn write_launch_agent(paths: &PvPaths, program_path: &Utf8Path) -> anyhow::Result<()> {
        let config = DaemonRegistrationConfig::new(
            program_path.to_path_buf(),
            paths.logs().join("launchd.out.log"),
            paths.logs().join("launchd.err.log"),
        );
        state::fs::write_sensitive_file(&daemon_registration_path(paths), &config.render()?)?;

        Ok(())
    }

    fn write_conflicting_launch_agent(paths: &PvPaths) -> anyhow::Result<()> {
        let config = DaemonRegistrationConfig::for_paths(paths);
        let content = config.render()?.replace("<!-- Managed by PV -->\n", "");
        state::fs::write_sensitive_file(&daemon_registration_path(paths), &content)?;

        Ok(())
    }

    fn daemon_registration_path(paths: &PvPaths) -> camino::Utf8PathBuf {
        paths
            .home()
            .join("Library/LaunchAgents/com.prvious.pv.daemon.plist")
    }

    fn restart_operations(paths: &PvPaths) -> [String; 3] {
        [
            format!("bootout {DAEMON_REGISTRATION_LABEL}"),
            format!("bootstrap {}", daemon_registration_path(paths)),
            format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
        ]
    }

    #[track_caller]
    fn assert_active_version(paths: &PvPaths, expected: &str) -> anyhow::Result<()> {
        assert_eq!(
            app_release::active_version(paths)?.as_deref(),
            Some(expected)
        );
        Ok(())
    }

    fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[track_caller]
    fn assert_release_helper(
        paths: &PvPaths,
        app: &str,
        helper: &str,
        protocol: u32,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        let path = paths.app_release_helper(app);
        assert_eq!(fs_err::read(&path)?, bytes);
        let metadata = state::fs::read_to_string(&path.with_file_name("pv-helper.json"))?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&metadata)?,
            json!({
                "version": helper,
                "protocol_version": protocol,
                "sha256": sha256(bytes),
            })
        );
        Ok(())
    }

    fn assert_original_app(paths: &PvPaths) -> anyhow::Result<()> {
        assert_active_version(paths, CURRENT_APP_VERSION)?;
        assert!(!state::fs::path_entry_exists(
            &paths.app_release_binary("99.0.0")
        )?);
        Ok(())
    }

    fn current_helper() -> PrivilegedHelperStatus {
        PrivilegedHelperStatus {
            version: PRIVILEGED_HELPER_VERSION.to_string(),
            protocol_version: HELPER_PROTOCOL_VERSION,
            owner_uid: 501,
        }
    }

    fn assert_rollback_helper_retained(paths: &PvPaths) -> anyhow::Result<()> {
        let rollback_candidates = state::fs::read_dir_paths(paths.downloads())?
            .into_iter()
            .filter(|path| path.file_name().unwrap_or("").contains("helper-rollback"))
            .collect::<Vec<_>>();
        assert_eq!(rollback_candidates.len(), 1);
        assert_eq!(
            state::fs::read_to_string(&rollback_candidates[0])?.as_bytes(),
            ORIGINAL_HELPER
        );
        Ok(())
    }

    fn update_temporary_files(paths: &PvPaths) -> anyhow::Result<Vec<Utf8PathBuf>> {
        Ok(state::fs::read_dir_paths(paths.downloads())?
            .into_iter()
            .filter(|path| path.extension() == Some("tmp"))
            .collect())
    }

    fn app_update_client(manifest: &str) -> ScriptedClient {
        ScriptedClient::default()
            .with_text(manifest)
            .with_bytes(APP_BINARY)
            .with_bytes(NEW_HELPER)
    }

    fn helper_update_client(manifest: &str) -> ScriptedClient {
        ScriptedClient::default()
            .with_text(manifest)
            .with_bytes(NEW_HELPER)
    }

    fn helper_only_update_manifest() -> String {
        check_manifest(CURRENT_APP_VERSION, "5.1.0", HELPER_PROTOCOL_VERSION)
    }

    fn check_manifest(version: &str, helper: &str, protocol: u32) -> String {
        app_manifest(version, helper, protocol, &"a".repeat(64), 12_345_678)
    }

    fn app_manifest(
        version: &str,
        helper: &str,
        protocol: u32,
        app_sha256: &str,
        size: usize,
    ) -> String {
        let asset = |platform: &str, url: &str, digest: &str, helper_digest: &str| {
            json!({
                "platform": platform,
                "url": url,
                "sha256": digest,
                "size": size,
                "helper": {
                    "version": helper,
                    "protocol_version": protocol,
                    "url": format!("https://downloads.example.test/pv/{version}/pv-helper-{helper}-{platform}"),
                    "sha256": helper_digest,
                    "size": NEW_HELPER.len(),
                }
            })
        };
        json!({
            "schema_version": 2,
            "channel": "stable",
            "version": version,
            "minimum_pv_version": "0.1.0",
            "published_at": "2026-06-11T12:00:00Z",
            "assets": [
                asset("darwin-arm64", APP_BINARY_URL, app_sha256, &sha256(NEW_HELPER)),
                asset("darwin-amd64", &format!("https://downloads.example.test/pv/{version}/pv-darwin-amd64"), &"b".repeat(64), &"c".repeat(64)),
            ],
        }).to_string()
    }
}
