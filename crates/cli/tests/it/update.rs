#[cfg(target_os = "macos")]
mod update_tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fs::Permissions;
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::time::Duration;

    use crate::support::daemon_fixture::run_with_daemon_fixture;
    use crate::support::{RunOutput, run_pv, test_host};
    use anyhow::Context;
    use camino::{Utf8Path, Utf8PathBuf};
    use camino_tempfile::{Utf8TempDir, tempdir};
    use cli::Environment;
    use fs_err::File;
    use insta::{Settings, assert_debug_snapshot};
    use platform::{
        DAEMON_REGISTRATION_LABEL, DaemonRegistrationConfig, HELPER_PROTOCOL_VERSION,
        PRIVILEGED_HELPER_VERSION, PrivilegedHelperStatus,
    };
    use protocol::{DaemonCommand, DaemonEvent, DaemonRequest, DaemonResponse};
    use resources::testing::ScriptedClient;
    use resources::{ResourceHttpClient, ResourcesError};
    use serde_json::json;
    use state::testing::test_home;
    use state::{AppReleaseLayout, JobsLock, PvPaths};

    const APP_MANIFEST_URL: &str = "https://updates.example.test/pv-app-manifest.json";
    const APP_BINARY_URL: &str = "https://downloads.example.test/pv/99.0.0/pv-darwin-arm64";
    const APP_BINARY: &[u8] = b"pv 99.0.0\n";
    const APP_BINARY_SHA256: &str =
        "8ea25dd074960f84dcf50e5432a5953d5d8d907eb0cb2edf02a9757d3e02f24b";
    const HELPER_BINARY: &[u8] = b"pv helper 1.0.0\n";
    const HELPER_BINARY_SHA256: &str =
        "f15b9ec9f06fc9e7e92af6e7cdfe82ae574bdc11f09bf796e44280989b1378d2";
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
        client: Box<dyn ResourceHttpClient>,
        operations: RefCell<Vec<String>>,
        execs: RefCell<Vec<(PathBuf, Vec<String>)>>,
        launch_agent_unloaded: bool,
        first_kickstart: Cell<Option<KickstartAction>>,
        probe_locks: bool,
        helper_status: RefCell<Option<PrivilegedHelperStatus>>,
        helper_protocol_mismatch: bool,
        helper_installs: RefCell<VecDeque<HelperInstall>>,
        terminal_width: Cell<Option<usize>>,
    }

    impl TestEnvironment {
        fn new(paths: &PvPaths, client: impl ResourceHttpClient + 'static) -> Self {
            Self {
                paths: paths.clone(),
                client: Box::new(client),
                operations: RefCell::new(Vec::new()),
                execs: RefCell::new(Vec::new()),
                launch_agent_unloaded: false,
                first_kickstart: Cell::new(None),
                probe_locks: false,
                helper_status: RefCell::new(Some(PrivilegedHelperStatus {
                    version: PRIVILEGED_HELPER_VERSION.to_string(),
                    protocol_version: platform::HELPER_PROTOCOL_VERSION,
                    owner_uid: 501,
                })),
                helper_protocol_mismatch: false,
                helper_installs: RefCell::default(),
                terminal_width: Cell::new(None),
            }
        }

        fn run_with_daemon(
            &self,
            args: &[&str],
            exchanges: impl IntoIterator<Item = Exchange>,
        ) -> anyhow::Result<RunOutput> {
            let mut exchanges = exchanges.into_iter().collect::<VecDeque<_>>();
            let (output, _) = run_with_daemon_fixture(
                UnixListener::bind(self.paths.daemon_socket())?,
                exchanges.len(),
                || run_pv(args, self),
                |line| {
                    let (command, response) = exchanges
                        .pop_front()
                        .context("unexpected request to update daemon fixture")?;
                    let request: serde_json::Value = serde_json::from_str(line)?;
                    assert_eq!(
                        request,
                        json!(DaemonRequest {
                            protocol_version: daemon::PROTOCOL_VERSION,
                            command
                        })
                    );
                    Ok(((), response))
                },
            )?;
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

        fn record_lock_probe(&self, phase: &str) {
            if !self.probe_locks {
                return;
            }
            let update_lock = lock_probe_state(state::UpdateLock::acquire(&self.paths));
            let jobs_lock = lock_probe_state(state::JobsLock::acquire(&self.paths));
            self.operations
                .borrow_mut()
                .push(format!("{phase} update lock {update_lock}"));
            self.operations
                .borrow_mut()
                .push(format!("{phase} jobs lock {jobs_lock}"));
        }

        fn with_missing_helper(self) -> Self {
            self.helper_status.replace(None);
            self
        }

        fn with_installs(self, installs: impl IntoIterator<Item = HelperInstall>) -> Self {
            self.helper_installs.borrow_mut().extend(installs);
            self
        }

        fn with_helper_protocol_mismatch(mut self) -> Self {
            self.helper_protocol_mismatch = true;
            self
        }

        fn with_helper_status(self, version: &str, protocol_version: u32) -> Self {
            self.helper_status.replace(Some(PrivilegedHelperStatus {
                version: version.to_string(),
                protocol_version,
                owner_uid: 501,
            }));
            self
        }
    }

    fn remove_previous_binary(paths: &PvPaths) -> anyhow::Result<()> {
        state::fs::remove_file_if_exists(&paths.app_release_binary(CURRENT_APP_VERSION))?;
        Ok(())
    }

    fn lock_probe_state<Guard>(result: Result<Guard, state::StateError>) -> String {
        match result {
            Ok(_guard) => "free".to_string(),
            Err(state::StateError::CoordinationLockHeld { .. }) => "held".to_string(),
            Err(error) => format!("failed: {error}"),
        }
    }

    impl Environment for TestEnvironment {
        fn daemon_process_for_stop(
            &self,
            _paths: &PvPaths,
        ) -> Result<Option<daemon::DaemonProcess>, daemon::DaemonError> {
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

        fn stdout_is_terminal(&self) -> bool {
            self.terminal_width.get().is_some()
        }

        fn terminal_width(&self) -> Option<usize> {
            self.terminal_width.get()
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
            self.record_lock_probe("exec");

            Ok(ExitCode::SUCCESS)
        }

        fn target_platform(&self) -> resources::Result<resources::TargetPlatform> {
            Ok(resources::TargetPlatform::DarwinArm64)
        }

        fn resource_http_client(&self) -> Option<&dyn ResourceHttpClient> {
            Some(self.client.as_ref())
        }

        fn enable_daemon_registration(
            &self,
            plist_path: &Utf8Path,
        ) -> Result<(), platform::PlatformError> {
            self.operations
                .borrow_mut()
                .push(format!("bootstrap {plist_path}"));

            Ok(())
        }

        fn stop_daemon_registration(&self) -> Result<(), platform::PlatformError> {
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

        fn restart_daemon_registration(&self) -> Result<(), platform::PlatformError> {
            self.operations
                .borrow_mut()
                .push(format!("kickstart {DAEMON_REGISTRATION_LABEL}"));
            self.record_lock_probe("kickstart");
            if let Some(action) = self.first_kickstart.take() {
                action(&self.paths)
                    .map_err(|error| platform::PlatformError::LaunchAgent(error.to_string()))?;
            }
            Ok(())
        }

        fn privileged_helper_status(
            &self,
        ) -> Result<PrivilegedHelperStatus, platform::PlatformError> {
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
            expected_sha256: &str,
            helper_version: &str,
            protocol_version: u32,
        ) -> Result<platform::PrivilegedHelperInstallOutcome, platform::PlatformError> {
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
                version: helper_version.to_string(),
                protocol_version,
                owner_uid: 501,
            };
            self.helper_status.replace(Some(status.clone()));
            self.operations.borrow_mut().push(format!(
                "install helper {candidate_path} sha256 {}",
                expected_sha256
            ));
            let outcome = platform::PrivilegedHelperInstallOutcome::successful(status);
            let metadata = self
                .paths
                .app_release_helper(CURRENT_APP_VERSION)
                .with_file_name("pv-helper.json");
            match install {
                HelperInstall::Warn(message) => return Ok(outcome.with_cleanup_warning(message)),
                HelperInstall::BlockPromotion => {
                    state::fs::remove_file_if_exists(&metadata).unwrap();
                    state::fs::ensure_user_dir(&metadata).unwrap();
                }
                HelperInstall::UnblockPromotion => state::fs::delete_dir_all(&metadata).unwrap(),
                _ => {}
            }
            Ok(outcome)
        }

        fn remove_privileged_helper(&self) -> Result<(), platform::PlatformError> {
            self.helper_status.replace(None);
            self.operations
                .borrow_mut()
                .push("remove helper".to_string());

            Ok(())
        }
    }

    #[test]
    fn update_check_reports_app_helper_and_managed_resource_states() -> anyhow::Result<()> {
        let available_app = check_manifest("99.0.0", "5.0.0", HELPER_PROTOCOL_VERSION);
        let mut unavailable_app: serde_json::Value = serde_json::from_str(&available_app)?;
        if let Some(assets) = unavailable_app["assets"].as_array_mut() {
            assets.remove(0);
        }
        let unavailable_app = serde_json::to_string(&unavailable_app)?;
        let older_app = check_manifest("0.1.0", "5.0.0", HELPER_PROTOCOL_VERSION);
        let helper_protocol_change =
            check_manifest(CURRENT_APP_VERSION, "5.1.0", HELPER_PROTOCOL_VERSION + 1);
        let update_available = || {
            (
                "update_available",
                json!({"latest_artifact_version": "8.8.1-pv1"}),
            )
        };
        // (snapshot, app manifest, redis status from the daemon, terminal)
        let cases = [
            (
                "update_check_reports_app_and_managed_resource_updates",
                available_app.as_str(),
                update_available(),
                false,
            ),
            (
                "update_check_on_a_terminal_renders_status_rows",
                available_app.as_str(),
                update_available(),
                true,
            ),
            (
                "update_check_reports_unavailable_app_version_plain",
                unavailable_app.as_str(),
                update_available(),
                false,
            ),
            (
                "update_check_on_a_terminal_reports_unavailable_app_version",
                unavailable_app.as_str(),
                update_available(),
                true,
            ),
            (
                "update_check_on_a_terminal_reports_retained_helper_protocol",
                older_app.as_str(),
                update_available(),
                true,
            ),
            (
                "update_check_marks_helper_only_protocol_change_unavailable",
                helper_protocol_change.as_str(),
                update_available(),
                false,
            ),
            (
                "update_check_marks_helper_only_protocol_change_unavailable_terminal",
                helper_protocol_change.as_str(),
                update_available(),
                true,
            ),
            (
                "update_check_reports_current_managed_resource",
                available_app.as_str(),
                ("current", json!({"latest_artifact_version": "8.8.0-pv1"})),
                false,
            ),
            (
                "update_check_reports_revoked_managed_resource",
                available_app.as_str(),
                (
                    "revoked",
                    json!({
                        "current_revocation": {
                            "artifact_version": "8.8.0-pv1",
                            "reason": "security vulnerability"
                        },
                        "latest_artifact_version": "8.8.1-pv1"
                    }),
                ),
                false,
            ),
            (
                "update_check_reports_revoked_without_replacement",
                available_app.as_str(),
                (
                    "revoked",
                    json!({
                        "resource": "frankenphp",
                        "track": "8.4",
                        "current_artifact_version": "8.4.8-pv1",
                        "current_revocation": {
                            "artifact_version": "8.4.8-pv1",
                            "reason": "bad build"
                        },
                        "reason": "no replacement PHP pair"
                    }),
                ),
                false,
            ),
            (
                "update_check_reports_blocked_managed_resource",
                available_app.as_str(),
                (
                    "blocked",
                    json!({
                        "blocked_by": {
                            "minimum_pv_version": "0.5.0",
                            "current_pv_version": "0.1.0"
                        }
                    }),
                ),
                false,
            ),
            (
                "update_check_reports_metadata_blocked_managed_resource",
                available_app.as_str(),
                ("blocked", json!({"reason": "no installable artifact"})),
                false,
            ),
            (
                "update_check_reports_failed_managed_resource",
                available_app.as_str(),
                ("failed", json!({"reason": "current pointer is missing"})),
                false,
            ),
            (
                "update_check_reports_unavailable_managed_resource",
                available_app.as_str(),
                (
                    "unavailable",
                    json!({"reason": "ambiguous artifact selection"}),
                ),
                false,
            ),
        ];

        for (name, manifest, (status, extra), terminal) in cases {
            let tempdir = tempdir()?;
            let paths = test_paths(tempdir.path())?;
            let environment =
                TestEnvironment::new(&paths, ScriptedClient::default().with_text(manifest));
            let mut arguments = vec!["update", "--check"];
            if terminal {
                environment.terminal_width.set(Some(100));
                arguments.push("--no-color");
            }

            let output = environment.run_with_daemon(
                &arguments,
                [
                    health_response(),
                    managed_resource_status_response(
                        status,
                        paths.resources().join("redis/8.8/releases/8.8.0-pv1"),
                        extra,
                    ),
                ],
            )?;
            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{name}");
            assert!(output.stderr.is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_check_json_reports_app_and_managed_resource_updates() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = test_paths(tempdir.path())?;
        let environment = TestEnvironment::new(
            &paths,
            ScriptedClient::default().with_text(&check_manifest(
                "99.0.0",
                "5.0.0",
                HELPER_PROTOCOL_VERSION,
            )),
        );

        let output = environment.run_with_daemon(
            &["update", "--check", "--json"],
            [
                health_response(),
                managed_resource_update_check_response(
                    paths.resources().join("redis/8.8/releases/8.8.0-pv1"),
                ),
            ],
        )?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(output.stderr.is_empty());
        assert_update_snapshot(
            "update_check_json_reports_app_and_managed_resource_updates",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_check_reports_missing_daemon_before_fetching_manifests() -> anyhow::Result<()> {
        let (_tempdir, paths) = test_home()?;
        let environment = TestEnvironment::new(&paths, PanickingClient);

        let output = run_pv(&["update", "--check"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(output.stdout.is_empty());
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
                    "5.0.0",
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
            let tempdir = tempdir()?;
            let paths = test_paths(tempdir.path())?;
            let environment = TestEnvironment::new(&paths, client.clone());

            let output = environment.run_with_daemon(&["update", "--check"], daemon_responses)?;
            assert_eq!(
                client.text_requests(),
                [resources::app_update::default_app_update_manifest_url()]
            );
            assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
            assert!(output.stdout.is_empty(), "{name}");
            assert_debug_snapshot!(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_reports_current_app_without_restarting_daemon() -> anyhow::Result<()> {
        for (name, terminal, job_summary) in [
            (
                "update_reports_current_app_without_restarting_daemon",
                false,
                "current",
            ),
            (
                "update_on_a_terminal_renders_a_flow",
                true,
                "updated 2 artifact(s); reconciled: system ok",
            ),
        ] {
            let (_tempdir, paths, layout) = installed_app()?;
            let environment = TestEnvironment::new(
                &paths,
                ScriptedClient::default().with_text(&check_manifest(
                    CURRENT_APP_VERSION,
                    "5.0.0",
                    HELPER_PROTOCOL_VERSION,
                )),
            );
            let mut arguments = vec!["update"];
            if terminal {
                environment.terminal_width.set(Some(100));
                arguments.push("--no-color");
            }

            let output = environment.run_with_daemon(&arguments, [job_response(job_summary)])?;

            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{name}");
            assert!(!output.stderr.contains("error:"), "{name}");
            assert_eq!(
                layout.active_release()?,
                Some(CURRENT_APP_VERSION.to_string())
            );
            assert!(environment.operations().is_empty(), "{name}");
            assert!(environment.execs().is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_installs_changed_helper_without_reactivating_current_app() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let manifest = helper_only_update_manifest();
        let environment =
            TestEnvironment::new(&paths, helper_update_client(&manifest)).with_missing_helper();

        let output = environment.run_with_daemon(&["update"], [job_response("current")])?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert!(state::fs::path_is_file(
            &paths.app_release_helper(CURRENT_APP_VERSION)
        )?);
        assert!(
            output
                .stdout
                .contains("Privileged helper: updated to 5.1.0 (protocol 5)")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&state::fs::read_to_string(
                &paths
                    .app_release_helper(CURRENT_APP_VERSION)
                    .with_file_name("pv-helper.json"),
            )?)?,
            json!({
                "version": "5.1.0",
                "protocol_version": HELPER_PROTOCOL_VERSION,
                "sha256": HELPER_BINARY_SHA256,
            })
        );
        assert_eq!(environment.operations().len(), 1);

        Ok(())
    }

    #[test]
    fn update_rejects_helper_only_protocol_change_before_download() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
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
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert!(environment.operations().is_empty());

        Ok(())
    }

    #[test]
    fn update_rejects_a_helper_it_could_not_roll_back_to() -> anyhow::Result<()> {
        type Prepare = fn(&PvPaths, TestEnvironment) -> anyhow::Result<TestEnvironment>;
        let cases: [(&'static str, Prepare); 3] = [
            (
                "update_rejects_protocol_mismatched_helper_that_cannot_be_rolled_back",
                |_paths, environment| Ok(environment.with_helper_protocol_mismatch()),
            ),
            (
                "update_rejects_registered_helper_identity_that_cannot_be_rolled_back",
                |_paths, environment| {
                    Ok(environment.with_helper_status("0.9.0", platform::HELPER_PROTOCOL_VERSION))
                },
            ),
            (
                "update_rejects_corrupt_release_helper_without_leaving_a_rollback_candidate",
                |paths, environment| {
                    write_bytes(
                        &paths.app_release_helper(CURRENT_APP_VERSION),
                        b"corrupt helper\n",
                    )?;
                    Ok(environment)
                },
            ),
        ];

        for (name, prepare) in cases {
            let (_tempdir, paths, _) = installed_app()?;
            let manifest = helper_only_update_manifest();
            let environment = prepare(
                &paths,
                TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest)),
            )?;

            let output = run_pv(&["update"], &environment)?;

            assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
            assert!(environment.operations().is_empty(), "{name}");
            assert!(update_temporary_files(&paths)?.is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn failed_helper_only_update_preserves_current_release_candidate() -> anyhow::Result<()> {
        let (_tempdir, paths, _) = installed_app()?;
        let manifest = helper_only_update_manifest();
        let environment = TestEnvironment::new(&paths, helper_update_client(&manifest))
            .with_installs([HelperInstall::Reject("authentication cancelled")]);

        let output = run_pv(&["update"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(
            state::fs::read_to_string(&paths.app_release_helper(CURRENT_APP_VERSION))?,
            String::from_utf8(HELPER_BINARY.to_vec())?
        );
        let metadata = state::fs::read_to_string(
            &paths
                .app_release_helper(CURRENT_APP_VERSION)
                .with_file_name("pv-helper.json"),
        )?;
        assert!(metadata.contains("\"version\": \"5.0.0\""));
        assert_eq!(environment.operations().len(), 1);

        Ok(())
    }

    #[test]
    fn helper_only_promotion_failure_restores_registered_and_release_helpers() -> anyhow::Result<()>
    {
        let (_tempdir, paths, _) = installed_app()?;
        let manifest = helper_only_update_manifest();
        let release_helper = paths.app_release_helper(CURRENT_APP_VERSION);
        let environment = TestEnvironment::new(&paths, helper_update_client(&manifest))
            .with_installs([
                HelperInstall::BlockPromotion,
                HelperInstall::UnblockPromotion,
            ]);

        let output = run_pv(&["update"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        let operations = environment.operations();
        assert_eq!(
            environment.helper_status.borrow().as_ref(),
            Some(&PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: platform::HELPER_PROTOCOL_VERSION,
                owner_uid: 501,
            }),
            "output: {output:?}; operations: {operations:?}"
        );
        assert_eq!(
            state::fs::read_to_string(&release_helper)?,
            String::from_utf8(HELPER_BINARY.to_vec())?
        );
        let metadata_path = release_helper.with_file_name("pv-helper.json");
        assert!(
            state::fs::path_is_file(&metadata_path)?,
            "output: {output:?}; operations: {operations:?}"
        );
        assert!(state::fs::read_to_string(&metadata_path)?.contains("\"version\": \"5.0.0\""));
        assert_eq!(operations.len(), 2);
        assert!(
            state::fs::read_dir_paths(paths.downloads())?
                .iter()
                .all(|path| !path.file_name().unwrap_or("").contains("helper-rollback"))
        );

        Ok(())
    }

    #[test]
    fn update_ignores_helper_identity_from_an_older_app_manifest() -> anyhow::Result<()> {
        let (_tempdir, paths, _) = installed_app()?;
        let manifest = check_manifest("0.1.0", "5.0.0", HELPER_PROTOCOL_VERSION + 1);
        let environment =
            TestEnvironment::new(&paths, ScriptedClient::default().with_text(&manifest))
                .with_helper_status("5.0.0", HELPER_PROTOCOL_VERSION);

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
    fn update_accepts_newer_same_protocol_helper_from_older_app_manifest() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let manifest = check_manifest("0.1.0", "5.1.0", HELPER_PROTOCOL_VERSION);
        let environment = TestEnvironment::new(&paths, helper_update_client(&manifest));

        let output = environment.run_with_daemon(&["update"], [job_response("current")])?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        let operations = environment.operations();
        assert_eq!(operations.len(), 1);
        assert!(operations[0].contains("downloads/pv-helper-5.1.0-"));
        assert!(operations[0].ends_with(&format!("sha256 {HELPER_BINARY_SHA256}")));
        assert!(
            state::fs::read_to_string(
                &paths
                    .app_release_helper(CURRENT_APP_VERSION)
                    .with_file_name("pv-helper.json")
            )?
            .contains("\"version\": \"5.1.0\"")
        );
        assert!(output.stdout.contains("app manifest 0.1.0 is older"));

        Ok(())
    }

    #[test]
    fn update_does_not_activate_app_when_required_helper_update_fails() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(&paths, new_app_client())
            .with_missing_helper()
            .with_installs([HelperInstall::Reject("authentication cancelled")]);

        let output = run_pv(&["update"], &environment)?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert!(!state::fs::path_entry_exists(
            &paths.app_release_binary("99.0.0")
        )?);
        assert_eq!(environment.operations(), ["remove helper"]);
        assert!(output.stderr.contains("authentication cancelled"));

        Ok(())
    }

    #[test]
    fn update_downloads_and_activates_new_app_then_reexecs_managed_resource_continuation()
    -> anyhow::Result<()> {
        // (snapshot, terminal, LaunchAgent still names an old binary)
        for (name, terminal, stale_launch_agent) in [
            (
                "update_downloads_and_activates_new_app_then_reexecs_managed_resource_continuation",
                false,
                false,
            ),
            (
                "update_on_a_terminal_forwards_no_color_to_the_continuation",
                true,
                false,
            ),
            (
                "update_reloads_stale_launch_agent_before_restarting_updated_app",
                false,
                true,
            ),
        ] {
            let tempdir = tempdir()?;
            let paths = test_paths(tempdir.path())?;
            let layout = install_current_release(&paths)?;
            let launch_agent_program = if stale_launch_agent {
                tempdir.path().join("old-pv")
            } else {
                paths.active_pv_binary()
            };
            write_launch_agent(&paths, &launch_agent_program)?;
            let environment = TestEnvironment::new(&paths, new_app_client());
            let mut arguments = vec!["update"];
            let mut continuation = vec!["internal:update-managed-resources".to_string()];
            if terminal {
                environment.terminal_width.set(Some(100));
                arguments.push("--no-color");
                continuation.push("--no-color".to_string());
            }

            let output = environment.run_with_daemon(&arguments, [health_response()])?;
            let mut releases = state::fs::read_dir_paths(&paths.app_releases_dir())?
                .into_iter()
                .map(|path| path.file_name().unwrap_or("").to_string())
                .collect::<Vec<_>>();
            releases.sort();

            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{name}");
            assert!(output.stderr.is_empty(), "{name}");
            assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
            assert_eq!(
                state::fs::read_to_string(&paths.app_release_binary("99.0.0"))?,
                "pv 99.0.0\n"
            );
            assert_eq!(
                environment.operations(),
                vec![
                    format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                    format!("bootstrap {}", daemon_registration_path(&paths)),
                    format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
                ]
            );
            assert_eq!(
                environment.execs(),
                vec![(
                    paths.active_pv_binary().as_std_path().to_path_buf(),
                    continuation
                )]
            );
            assert_update_snapshot(name, (output, releases));
        }

        Ok(())
    }

    #[test]
    fn update_installs_combined_helper_before_committing_new_app_release() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(
            &paths,
            app_and_helper_client("5.1.0", HELPER_PROTOCOL_VERSION + 1),
        );

        let output = environment.run_with_daemon(&["update"], [health_response()])?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_eq!(
            state::fs::read_to_string(&paths.app_release_helper("99.0.0"))?,
            String::from_utf8(HELPER_BINARY.to_vec())?
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&state::fs::read_to_string(
                &paths
                    .app_release_helper("99.0.0")
                    .with_file_name("pv-helper.json")
            )?)?,
            json!({
                "version": "5.1.0",
                "protocol_version": HELPER_PROTOCOL_VERSION + 1,
                "sha256": HELPER_BINARY_SHA256,
            })
        );
        assert_eq!(
            environment.operations(),
            vec![
                format!(
                    "install helper {} sha256 {HELPER_BINARY_SHA256}",
                    paths.app_release_helper("99.0.0")
                ),
                format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                format!("bootstrap {}", daemon_registration_path(&paths)),
                format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
            ]
        );
        assert!(output.stdout.contains(&format!(
            "Privileged helper: updated to 5.1.0 (protocol {})",
            HELPER_PROTOCOL_VERSION + 1
        )));

        Ok(())
    }

    #[test]
    fn internal_managed_resource_continuation_skips_app_phase_and_submits_update_job()
    -> anyhow::Result<()> {
        for (name, terminal) in [
            (
                "internal_managed_resource_continuation_skips_app_phase_and_submits_update_job",
                false,
            ),
            (
                "internal_managed_resource_continuation_on_a_terminal_resumes_the_flow",
                true,
            ),
        ] {
            let (_tempdir, paths, _) = installed_app()?;
            let environment = TestEnvironment::new(&paths, PanickingClient);
            let mut arguments = vec!["internal:update-managed-resources"];
            if terminal {
                environment.terminal_width.set(Some(100));
                arguments.push("--no-color");
            }

            let output = environment.run_with_daemon(
                &arguments,
                [job_response(
                    "updated 2 artifact(s); reconciled: Gateway runtime skipped",
                )],
            )?;

            assert_eq!(output.exit_code, ExitCode::SUCCESS, "{name}");
            assert!(!output.stderr.contains("error:"), "{name}");
            assert!(environment.operations().is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_bootstraps_launch_agent_when_bootout_reports_no_such_process() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let mut environment = TestEnvironment::new(&paths, new_app_client());
        environment.launch_agent_unloaded = true;

        let output = environment.run_with_daemon(&["update"], [health_response()])?;

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_eq!(
            environment.operations(),
            vec![
                format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                format!("bootstrap {}", daemon_registration_path(&paths)),
                format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
            ]
        );

        Ok(())
    }

    #[test]
    fn update_holds_locks_through_daemon_transition_and_releases_before_reexec()
    -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let mut environment = TestEnvironment::new(&paths, new_app_client());
        environment.probe_locks = true;

        let output = environment.run_with_daemon(&["update"], [health_response()])?;
        let update_lock = state::UpdateLock::acquire(&paths);
        let jobs_lock = state::JobsLock::acquire(&paths);

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_eq!(
            environment.operations(),
            vec![
                format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                format!("bootstrap {}", daemon_registration_path(&paths)),
                format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
                "kickstart update lock held".to_string(),
                "kickstart jobs lock held".to_string(),
                "exec update lock free".to_string(),
                "exec jobs lock free".to_string(),
            ]
        );
        assert!(update_lock.is_ok());
        assert!(jobs_lock.is_ok());

        Ok(())
    }

    #[test]
    fn update_normalizes_stale_launch_agent_without_restarting_when_current() -> anyhow::Result<()>
    {
        let tempdir = tempdir()?;
        let paths = test_paths(tempdir.path())?;
        let layout = install_current_release(&paths)?;
        write_launch_agent(&paths, &tempdir.path().join("old-pv"))?;
        let environment = TestEnvironment::new(
            &paths,
            ScriptedClient::default().with_text(&check_manifest(
                CURRENT_APP_VERSION,
                "5.0.0",
                HELPER_PROTOCOL_VERSION,
            )),
        );

        let output = environment.run_with_daemon(&["update"], [job_response("current")])?;
        let plist = state::fs::read_to_string(&daemon_registration_path(&paths))?;
        let parsed = DaemonRegistrationConfig::parse(&plist);

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert!(!output.stderr.contains("error:"));
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert!(environment.operations().is_empty());
        assert_eq!(
            parsed,
            Some(DaemonRegistrationConfig::new(
                paths.active_pv_binary(),
                paths.logs().join("launchd.out.log"),
                paths.logs().join("launchd.err.log"),
            ))
        );
        assert_update_snapshot(
            "update_normalizes_stale_launch_agent_without_restarting_when_current",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_commands_reject_held_locks_before_any_work() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = test_paths(tempdir.path())?;
        let environment = TestEnvironment::new(&paths, PanickingClient);

        let update_lock = state::UpdateLock::acquire(&paths)?;
        for (name, arguments) in [
            (
                "update_rejects_concurrent_update_lock_before_fetching_manifest",
                &["update"][..],
            ),
            (
                "update_check_rejects_update_lock_before_daemon_or_manifest",
                &["update", "--check"][..],
            ),
            (
                "internal_managed_resource_continuation_rejects_update_lock_before_daemon",
                &["internal:update-managed-resources"][..],
            ),
        ] {
            let output = run_pv(arguments, &environment)?;

            assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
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

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert!(output.stderr.contains(paths.jobs_lock().as_str()));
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
                    "5.0.0",
                    HELPER_PROTOCOL_VERSION,
                    APP_BINARY_SHA256,
                    999,
                )),
            ),
        ];

        for (name, client) in cases {
            let (_tempdir, paths, layout) = installed_app()?;
            let environment = TestEnvironment::new(&paths, client);

            let output = run_pv(&["update"], &environment)?;
            let temporary_downloads = update_temporary_files(&paths)?;

            assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
            assert_eq!(output.stdout, "PV update\n", "{name}");
            assert_eq!(
                layout.active_release()?,
                Some(CURRENT_APP_VERSION.to_string())
            );
            assert!(!state::fs::path_entry_exists(
                &paths.app_release_binary("99.0.0")
            )?);
            assert!(temporary_downloads.is_empty(), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_rolls_back_when_daemon_health_fails_after_activation() -> anyhow::Result<()> {
        for (name, version) in [
            (
                "update_rolls_back_when_daemon_health_fails_after_activation",
                daemon::PROTOCOL_VERSION,
            ),
            (
                "update_rolls_back_protocol_mismatch_health_error_after_activation",
                daemon::PROTOCOL_VERSION + 1,
            ),
        ] {
            let (_tempdir, paths, layout) = installed_app()?;
            let environment = TestEnvironment::new(&paths, new_app_client());

            let output = environment.run_with_daemon(
                &["update"],
                [
                    daemon_error_response_with_protocol(version, "daemon boot failed"),
                    health_response(),
                ],
            )?;

            assert_eq!(output.exit_code, ExitCode::FAILURE);
            assert_eq!(
                layout.active_release()?,
                Some(CURRENT_APP_VERSION.to_string())
            );
            assert!(!state::fs::path_entry_exists(
                &paths.app_release_binary("99.0.0")
            )?);
            assert_eq!(
                environment.operations(),
                vec![
                    format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                    format!("bootstrap {}", daemon_registration_path(&paths)),
                    format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
                    format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                    format!("bootstrap {}", daemon_registration_path(&paths)),
                    format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
                ]
            );
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[tokio::test]
    async fn update_accepts_protocol_mismatch_health_after_activation() -> anyhow::Result<()> {
        let (tempdir, paths, layout) = installed_app()?;
        let daemon_paths = PvPaths::for_home(tempdir.path().join("updated-daemon"));
        let _jobs_lock = JobsLock::acquire(&daemon_paths)?;
        pv_fake::seed_dns_port(&daemon_paths)?;
        let daemon = daemon::RunningDaemon::start_without_managed_resource_adapters(
            daemon_paths.clone(),
            test_host()?,
        )
        .await?;
        let listener = UnixListener::bind(paths.daemon_socket())?;
        let cli_paths = paths.clone();
        let update = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let environment = TestEnvironment::new(&cli_paths, new_app_client());

            let (output, daemon_requests) = run_with_daemon_fixture(
                listener,
                1,
                || run_pv(&["update"], &environment),
                |line| {
                    let mut request: serde_json::Value = serde_json::from_str(line)?;
                    // The running test CLI uses the current protocol. Forward its probe as 0.3.1.
                    request["protocol_version"] = json!(3);
                    let mut upstream = UnixStream::connect(daemon_paths.daemon_socket())?;
                    upstream.set_read_timeout(Some(Duration::from_secs(5)))?;
                    writeln!(upstream, "{request}")?;
                    let mut response = String::new();
                    BufReader::new(upstream).read_line(&mut response)?;
                    let response: serde_json::Value = serde_json::from_str(&response)?;
                    assert_eq!(response["protocol_version"], daemon::PROTOCOL_VERSION);
                    Ok((request, response.to_string()))
                },
            )?;
            Ok((output, daemon_requests, environment.operations()))
        })
        .await;
        daemon.shutdown().await?;
        let (output, daemon_requests, operations) = update??;

        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{output:?}");
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_eq!(
            operations,
            vec![
                format!("bootout {DAEMON_REGISTRATION_LABEL}"),
                format!("bootstrap {}", daemon_registration_path(&paths)),
                format!("kickstart {DAEMON_REGISTRATION_LABEL}"),
            ]
        );
        assert_eq!(
            daemon_requests,
            vec![json!({
                "protocol_version": 3,
                "command": "health"
            })]
        );
        assert_update_snapshot(
            "update_accepts_protocol_mismatch_health_after_activation",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_restores_previous_helper_when_updated_app_rolls_back() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(&paths, app_and_helper_client("5.1.0", HELPER_PROTOCOL_VERSION))
        .with_installs([HelperInstall::Succeed,HelperInstall::Warn("installed privileged helper but could not remove lifecycle transaction files: retained rollback metadata")]);

        let output = environment.run_with_daemon(
            &["update"],
            [
                daemon_error_response("updated daemon boot failed"),
                health_response(),
            ],
        )?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert_eq!(
            environment.helper_status.borrow().as_ref(),
            Some(&PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: platform::HELPER_PROTOCOL_VERSION,
                owner_uid: 501,
            })
        );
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
        let (_tempdir, paths, layout) = installed_app()?;
        let bin_directory = File::open(paths.bin())
            .map_err(|error| anyhow::anyhow!("failed to open bin directory: {error}"))?;
        let environment = TestEnvironment::new(
            &paths,
            app_and_helper_client("5.1.0", HELPER_PROTOCOL_VERSION),
        )
        .on_first_kickstart(|paths| {
            fs_err::set_permissions(paths.bin(), Permissions::from_mode(0o300))?;
            Ok(())
        });

        let result = environment.run_with_daemon(
            &["update"],
            [
                daemon_error_response("updated daemon boot failed"),
                health_response(),
            ],
        );
        bin_directory
            .set_permissions(Permissions::from_mode(0o700))
            .map_err(|error| anyhow::anyhow!("failed to restore bin permissions: {error}"))?;
        let output = result?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert_eq!(
            environment.helper_status.borrow().as_ref(),
            Some(&PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: platform::HELPER_PROTOCOL_VERSION,
                owner_uid: 501,
            })
        );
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
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(
            &paths,
            app_and_helper_client("5.1.0", HELPER_PROTOCOL_VERSION + 1),
        )
        .on_first_kickstart(remove_previous_binary);

        let output = environment.run_with_daemon(
            &["update"],
            [daemon_error_response("updated daemon boot failed")],
        )?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_eq!(
            environment.helper_status.borrow().as_ref(),
            Some(&PrivilegedHelperStatus {
                version: "5.1.0".to_string(),
                protocol_version: HELPER_PROTOCOL_VERSION + 1,
                owner_uid: 501,
            })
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
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(
            &paths,
            app_and_helper_client("5.1.0", HELPER_PROTOCOL_VERSION),
        )
        .with_installs([
            HelperInstall::Succeed,
            HelperInstall::Reject("restoring the registered helper failed"),
        ]);

        let output = environment.run_with_daemon(
            &["update"],
            [daemon_error_response("updated daemon boot failed")],
        )?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert_rollback_helper_retained(&paths)?;
        assert_update_snapshot(
            "update_retains_helper_candidate_when_restoring_helper_during_app_rollback_fails",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_reports_rollback_symlink_restore_failure() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(&paths, new_app_client())
            .on_first_kickstart(remove_previous_binary);

        let output = environment
            .run_with_daemon(&["update"], [daemon_error_response("daemon boot failed")])?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_update_snapshot("update_reports_rollback_symlink_restore_failure", output);

        Ok(())
    }

    #[test]
    fn update_reports_rollback_daemon_restart_failure_after_restore() -> anyhow::Result<()> {
        let (_tempdir, paths, layout) = installed_app()?;
        let environment = TestEnvironment::new(&paths, new_app_client());

        let output = environment.run_with_daemon(
            &["update"],
            [
                daemon_error_response("updated daemon boot failed"),
                daemon_error_response("rollback daemon boot failed"),
            ],
        )?;

        assert_eq!(output.exit_code, ExitCode::FAILURE);
        assert_eq!(
            layout.active_release()?,
            Some(CURRENT_APP_VERSION.to_string())
        );
        assert!(!state::fs::path_entry_exists(
            &paths.app_release_binary("99.0.0")
        )?);
        assert_update_snapshot(
            "update_reports_rollback_daemon_restart_failure_after_restore",
            output,
        );

        Ok(())
    }

    #[test]
    fn update_reports_only_a_fresh_startup_failure_marker_after_health_failure()
    -> anyhow::Result<()> {
        for (name, stale_marker) in [
            (
                "update_reports_migration_failure_marker_after_health_failure",
                false,
            ),
            (
                "update_ignores_stale_startup_failure_marker_after_health_failure",
                true,
            ),
        ] {
            let (_tempdir, paths, layout) = installed_app()?;
            if stale_marker {
                state::fs::write_sensitive_file(
                    &paths.daemon_startup_error(),
                    r#"{"kind":"migration_failed","message":"stale migration failure"}"#,
                )?;
            }
            let mut environment = TestEnvironment::new(&paths, new_app_client());
            if !stale_marker {
                environment = environment.on_first_kickstart(|paths|{state::fs::write_sensitive_file(&paths.daemon_startup_error(),r#"{"kind":"migration_failed","message":"migration 7 (resource_port_roles) failed"}"#)?; Ok(())});
            }

            let output = environment.run_with_daemon(
                &["update"],
                [
                    daemon_error_response("daemon boot failed"),
                    health_response(),
                ],
            )?;

            assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
            assert_eq!(
                layout.active_release()?,
                Some(CURRENT_APP_VERSION.to_string())
            );
            assert!(!state::fs::path_entry_exists(
                &paths.app_release_binary("99.0.0")
            )?);
            assert!(!output.stderr.contains("stale migration failure"), "{name}");
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_preflight_failures_leave_active_release_untouched() -> anyhow::Result<()> {
        type Prepare = fn(&PvPaths) -> anyhow::Result<AppReleaseLayout>;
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
                    let layout = install_current_release(paths)?;
                    write_conflicting_launch_agent(paths)?;
                    Ok(layout)
                },
            ),
            (
                "update_fails_before_network_when_active_release_version_differs",
                "99.0.0",
                |paths| {
                    let layout = install_active_release(paths, "99.0.0", b"pv 99.0.0\n")?;
                    write_launch_agent(paths, &paths.active_pv_binary())?;
                    Ok(layout)
                },
            ),
        ];

        for (name, active_version, prepare) in cases {
            let tempdir = tempdir()?;
            let paths = test_paths(tempdir.path())?;
            let layout = prepare(&paths)?;
            let environment = TestEnvironment::new(&paths, PanickingClient);

            let output = run_pv(&["update"], &environment)?;

            assert_eq!(output.exit_code, ExitCode::FAILURE, "{name}");
            assert_eq!(
                layout.active_release()?,
                Some(active_version.to_string()),
                "{name}"
            );
            assert_update_snapshot(name, output);
        }

        Ok(())
    }

    #[test]
    fn update_prunes_older_app_releases_after_success() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let paths = test_paths(tempdir.path())?;
        let layout = install_current_release(&paths)?;
        let old_source = paths.downloads().join("pv-0.0.9");
        write_bytes(&old_source, b"pv 0.0.9\n")?;
        layout.install_release_binary("0.0.9", &old_source)?;
        write_launch_agent(&paths, &paths.active_pv_binary())?;
        let environment = TestEnvironment::new(&paths, new_app_client());

        let output = environment.run_with_daemon(&["update"], [health_response()])?;
        let mut releases = state::fs::read_dir_paths(&paths.app_releases_dir())?
            .into_iter()
            .map(|path| path.file_name().unwrap_or("").to_string())
            .collect::<Vec<_>>();
        releases.sort();

        assert_eq!(output.exit_code, ExitCode::SUCCESS);
        assert_eq!(layout.active_release()?, Some("99.0.0".to_string()));
        assert_eq!(releases, vec![CURRENT_APP_VERSION, "99.0.0"]);

        Ok(())
    }

    struct PanickingClient;

    impl ResourceHttpClient for PanickingClient {
        fn get_text(&self, url: &str) -> resources::Result<String> {
            Err(ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "get_text should not be called when daemon is missing".to_string(),
            })
        }

        fn download(&self, url: &str, _writer: &mut dyn Write) -> resources::Result<()> {
            Err(ResourcesError::HttpRequestFailed {
                url: url.to_string(),
                reason: "download should not be called when daemon is missing".to_string(),
            })
        }
    }

    type Exchange = (DaemonCommand, String);

    fn managed_resource_update_check_response(current_artifact_path: impl AsRef<Path>) -> Exchange {
        managed_resource_status_response(
            "update_available",
            current_artifact_path,
            json!({"latest_artifact_version": "8.8.1-pv1"}),
        )
    }

    fn managed_resource_status_response(
        status: &str,
        current_artifact_path: impl AsRef<Path>,
        extra: serde_json::Value,
    ) -> Exchange {
        let mut resource = json!({
            "status": status,
            "resource": "redis",
            "track": "8.8",
            "current_artifact_version": "8.8.0-pv1",
            "current_artifact_path": current_artifact_path.as_ref().to_string_lossy(),
            "latest_artifact_version": null,
            "current_revocation": null,
            "latest_revocation": null,
            "blocked_by": null,
            "reason": null
        });

        if let Some(obj) = extra.as_object() {
            for (key, value) in obj {
                resource[key] = value.clone();
            }
        }

        (
            DaemonCommand::ManagedResourceUpdateCheck,
            json!({
                "type": "response",
                "protocol_version": daemon::PROTOCOL_VERSION,
                "status": "ok",
                "message": "Managed Resource update check completed",
                "update_check": {
                    "managed_resources": [resource]
                }
            })
            .to_string(),
        )
    }

    fn health_response() -> Exchange {
        (
            DaemonCommand::Health,
            json!(DaemonResponse::ok("daemon healthy")).to_string(),
        )
    }

    fn daemon_error_response(message: &str) -> Exchange {
        daemon_error_response_with_protocol(daemon::PROTOCOL_VERSION, message)
    }

    fn daemon_error_response_with_protocol(protocol_version: u16, message: &str) -> Exchange {
        let mut response = DaemonResponse::error(message);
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
        settings.add_filter(r"/[\w\-]+/home/\.pv", "<pv-home>");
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

    fn install_active_release(
        paths: &PvPaths,
        version: &str,
        content: &[u8],
    ) -> anyhow::Result<AppReleaseLayout> {
        let layout = AppReleaseLayout::new(paths.clone());
        let source = paths.downloads().join(format!("pv-{version}"));
        write_bytes(&source, content)?;
        layout.install_release_binary(version, &source)?;
        layout.activate_release(version)?;

        Ok(layout)
    }

    fn test_paths(root: &Utf8Path) -> anyhow::Result<PvPaths> {
        let paths = PvPaths::for_home(root.join("home"));
        state::fs::ensure_layout(&paths)?;
        Ok(paths)
    }

    fn installed_app() -> anyhow::Result<(Utf8TempDir, PvPaths, AppReleaseLayout)> {
        let directory = tempdir()?;
        let paths = test_paths(directory.path())?;
        let layout = install_current_release(&paths)?;
        write_launch_agent(&paths, &paths.active_pv_binary())?;
        Ok((directory, paths, layout))
    }

    fn install_current_release(paths: &PvPaths) -> anyhow::Result<AppReleaseLayout> {
        let content = format!("pv {CURRENT_APP_VERSION}\n");
        let layout = install_active_release(paths, CURRENT_APP_VERSION, content.as_bytes())?;
        let helper_source = paths.downloads().join("current-pv-helper");
        write_bytes(&helper_source, HELPER_BINARY)?;
        let helper_path = layout.install_release_helper(CURRENT_APP_VERSION, &helper_source)?;
        state::fs::write_sensitive_file(
            &helper_path.with_file_name("pv-helper.json"),
            &format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "version": PRIVILEGED_HELPER_VERSION,
                    "protocol_version": platform::HELPER_PROTOCOL_VERSION,
                    "sha256": HELPER_BINARY_SHA256,
                }))?
            ),
        )?;

        Ok(layout)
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
        let config = DaemonRegistrationConfig::new(
            paths.active_pv_binary(),
            paths.logs().join("launchd.out.log"),
            paths.logs().join("launchd.err.log"),
        );
        let content = config.render()?.replace("<!-- Managed by PV -->\n", "");
        state::fs::write_sensitive_file(&daemon_registration_path(paths), &content)?;

        Ok(())
    }

    fn daemon_registration_path(paths: &PvPaths) -> camino::Utf8PathBuf {
        paths
            .home()
            .join("Library/LaunchAgents/com.prvious.pv.daemon.plist")
    }

    fn assert_rollback_helper_retained(paths: &PvPaths) -> anyhow::Result<()> {
        let rollback_candidates = state::fs::read_dir_paths(paths.downloads())?
            .into_iter()
            .filter(|path| path.file_name().unwrap_or("").contains("helper-rollback"))
            .collect::<Vec<_>>();
        assert_eq!(rollback_candidates.len(), 1);
        assert_eq!(
            state::fs::read_to_string(&rollback_candidates[0])?.as_bytes(),
            HELPER_BINARY
        );
        Ok(())
    }

    fn update_temporary_files(paths: &PvPaths) -> anyhow::Result<Vec<Utf8PathBuf>> {
        Ok(state::fs::read_dir_paths(paths.downloads())?
            .into_iter()
            .filter(|path| path.extension() == Some("tmp"))
            .collect())
    }

    fn write_bytes(path: &Utf8Path, content: &[u8]) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            state::fs::ensure_user_dir(parent)?;
        }
        fs_err::write(path, content)?;

        Ok(())
    }

    fn app_update_client(manifest: &str) -> ScriptedClient {
        ScriptedClient::default()
            .with_text(manifest)
            .with_bytes(APP_BINARY)
            .with_bytes(HELPER_BINARY)
    }

    fn helper_update_client(manifest: &str) -> ScriptedClient {
        ScriptedClient::default()
            .with_text(manifest)
            .with_bytes(HELPER_BINARY)
    }

    fn new_app_client() -> ScriptedClient {
        app_and_helper_client("5.0.0", HELPER_PROTOCOL_VERSION)
    }

    fn app_and_helper_client(helper: &str, protocol: u32) -> ScriptedClient {
        app_update_client(&app_manifest(
            "99.0.0",
            helper,
            protocol,
            APP_BINARY_SHA256,
            APP_BINARY.len(),
        ))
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
        sha256: &str,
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
                    "size": HELPER_BINARY.len(),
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
                asset("darwin-arm64", APP_BINARY_URL, sha256, HELPER_BINARY_SHA256),
                asset("darwin-amd64", &format!("https://downloads.example.test/pv/{version}/pv-darwin-amd64"), &"b".repeat(64), &"c".repeat(64)),
            ],
        }).to_string()
    }
}
