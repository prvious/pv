use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use cli::{Answer, run_with_environment};
use config::ProjectConfigFile;
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::clock::{self, real};
use pv_fake::{FakeSettings, Persona, acme_project, write_fixture};
use resources::testing::{
    FixtureArtifact, manifest_resource, manifest_track, manifest_with_resources, single_track,
};
use resources::{PHP_EXTENSION_METADATA_PATH, TargetPlatform};
use serde_json::json;
use state::testing::test_home;
use state::{
    Database, JobRecord, JobStatus, JobsLock, PortRequest, ProjectRecord, PvPaths,
    RuntimeLifecycleLock, StateError, app_release, fs, php_runtime_input,
};

use crate::support::php_cli::{PhpPair, php83, php84, write_extension_catalog};
use crate::support::resource_cli::{
    ClosedStderr, ScriptedClient, record_installed_artifact, release_path, resource_records,
};
use crate::support::{ExecCall, TestEnvironment, prompts::Step};
use crate::support::{register_project, run_pv, tempdir_settings};
use crate::support::{start_offline_daemon, test_host};

fn linked_project(config: &str) -> anyhow::Result<(Utf8TempDir, PvPaths, ProjectRecord)> {
    let (directory, paths, root) = acme_project(config)?;
    let project = register_project(paths.home(), &root, Some("acme.test"))?;
    Ok((directory, paths, project))
}

fn php_exec_env(home: &Utf8Path, track: &str) -> anyhow::Result<Vec<(String, String)>> {
    let defaults = resources::php_track_defaults(&PvPaths::for_home(home), track)?;

    Ok(vec![
        ("PHPRC".to_string(), defaults.etc_dir.into_string()),
        (
            "PHP_INI_SCAN_DIR".to_string(),
            defaults.conf_dir.into_string(),
        ),
    ])
}

#[test]
#[cfg(target_os = "macos")]
fn php_shim_does_not_create_state_during_exclusive_shutdown() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    fs_err::create_dir_all(paths.home())?;
    let _exclusive = RuntimeLifecycleLock::acquire_exclusive(&paths)?;
    let environment = TestEnvironment::offline(paths.home(), paths.home());

    let output = run_pv(&["shim:php", "-v"], &environment)?;

    assert!(!fs::path_entry_exists(paths.root())?);
    assert!(environment.exec_calls().is_empty());
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(output);
    Ok(())
}

#[test]
fn php_shim_uses_the_installed_project_track_without_network_access() -> anyhow::Result<()> {
    let (tempdir, paths, project) = linked_project("php: 8.4\n")?;
    select_project_php_track(paths.home(), &project, "8.4")?;
    let environment = TestEnvironment::offline(paths.home(), &project.path);

    let output = run_pv(&["shim:php", "-v"], &environment)?;
    assert!(environment.exec_calls().is_empty());
    assert_debug_snapshot!(
        "php_shim_fails_clearly_when_resolved_project_track_is_missing",
        output
    );

    php84().record_cli_only(paths.home())?;
    let output = run_pv(&["shim:php", "-v"], &environment)?;
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(
        "php_shim_execs_resolved_project_track",
        (output, environment.exec_calls())
    );
    environment.assert_offline();
    Ok(())
}

#[test]
fn php_shim_runtime_follows_project_config_extensions() -> anyhow::Result<()> {
    let redis = ["redis"].as_slice();
    let both = ["redis", "pdo_sqlsrv"].as_slice();
    let redis_config = "php:\n  version: 8.4\n  extensions: [redis]\n";
    let both_config = "php:\n  version: 8.4\n  extensions: [redis, pdo_sqlsrv]\n";
    let cli_only = format!("serve: false\n{both_config}");
    for (config, requested, loaded, runtime_key) in [
        (redis_config, redis, redis, "8.4+redis"),
        (redis_config, &[], &[], "8.4+redis"),
        ("php:\n  version: 8.4\n", redis, redis, "8.4"),
        (both_config, redis, redis, "8.4+redis"),
        (both_config, both, both, "8.4+redis"),
        (cli_only.as_str(), both, redis, "8.4+pdo_sqlsrv+redis"),
    ] {
        let (_tempdir, paths, project) = linked_project(config)?;
        let release = php84().record_with_extensions(paths.home(), &["redis"])?;
        write_extension_catalog(&release, &["redis", "pdo_sqlsrv"])?;
        let mut runtime = php_runtime_input("8.4", requested);
        (runtime.loaded_extensions, runtime.ignored_extensions) = runtime
            .requested_extensions
            .iter()
            .cloned()
            .partition(|extension| loaded.contains(&extension.as_str()));
        Database::open(&paths)?.replace_project_php_runtime(&project.id, &runtime)?;
        assert_php_shim_runtime(paths.home(), &project, &release, runtime_key)?;
        if ProjectConfigFile::read_from_root(&project.path)?
            .config
            .serves_php()
        {
            let plan = daemon::gateway::build_runtime_plan(&paths)?;
            assert_eq!(plan.workers.len(), 1, "{config}");
            let worker = &plan.workers[runtime_key];
            assert_eq!(worker.runtime_key, runtime_key, "{config}");
        }
    }
    Ok(())
}

fn assert_php_shim_runtime(
    home: &Utf8Path,
    project: &ProjectRecord,
    release: &Utf8Path,
    runtime_key: &str,
) -> anyhow::Result<()> {
    let environment = TestEnvironment::offline(home, &project.path);
    let output = run_pv(&["shim:php", "-m"], &environment)?;
    let exec_calls = environment.exec_calls();
    let [call] = exec_calls.as_slice() else {
        anyhow::bail!("expected one PHP invocation, got {exec_calls:?}");
    };
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(call.program, release.join("bin/php").as_std_path());
    assert_eq!(call.args, ["-m"]);
    environment.assert_offline();
    let (track, extensions) = runtime_key.split_once('+').unwrap_or((runtime_key, ""));
    let mut expected = php_exec_env(home, track)?;
    if !extensions.is_empty() {
        let (_, overlay) = call.env[1]
            .1
            .rsplit_once(':')
            .context("missing extension overlay")?;
        let runtime = PvPaths::for_home(home)
            .config()
            .join("php-runtimes")
            .join(runtime_key);
        let relative = Utf8Path::new(overlay).strip_prefix(runtime)?;
        let digest = relative.parent().unwrap().as_str();
        assert_eq!(relative.file_name(), Some("conf.d"));
        assert_eq!(digest.len(), 64, "{overlay}");
        assert!(
            digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{overlay}"
        );
        expected[1].1.push_str(&format!(":{overlay}"));
    }
    assert_eq!(call.env, expected, "{runtime_key}");
    Ok(())
}

#[test]
fn php_shim_uses_persisted_runtime_when_project_config_is_invalid() -> anyhow::Result<()> {
    let (_tempdir, paths, project) =
        linked_project("php:\n  version: 8.4\n  extensions: [redis]\n")?;
    let release = php84().record_cli_only(paths.home())?;
    write_extension_catalog(&release, &["redis"])?;
    Database::open(&paths)?
        .replace_project_php_runtime(&project.id, &php_runtime_input("8.4", &["redis"]))?;
    write_fixture(&project.path.join("pv.yml"), "php:\n  version: [\n")?;
    assert_php_shim_runtime(paths.home(), &project, &release, "8.4+redis")
}

#[test]
fn php_shim_resolves_explicit_or_global_track_when_recomputing_extensions() -> anyhow::Result<()> {
    for (config, global, extension) in [
        (
            "php:\n  version: 8.4\n  extensions: [xdebug]\n",
            "8.3",
            "xdebug",
        ),
        ("php:\n  extensions: [redis]\n", "8.4", "redis"),
    ] {
        let (_tempdir, paths, project) = linked_project(config)?;
        let old = PhpPair::new("8.3", "8.3.25-pv1").record_cli_only(paths.home())?;
        write_extension_catalog(&old, &["redis"])?;
        let release = php84().record_with_extensions(paths.home(), &[extension])?;
        let mut database = Database::open(&paths)?;
        database.record_global_php_default_track(global)?;
        database.replace_project_php_runtime(&project.id, &php_runtime_input("8.3", &["redis"]))?;
        assert_php_shim_runtime(
            paths.home(),
            &project,
            &release,
            &format!("8.4+{extension}"),
        )?;
    }
    Ok(())
}

#[test]
fn php_shim_recomputes_latest_extensions_against_persisted_track() -> anyhow::Result<()> {
    let (_tempdir, paths, project) =
        linked_project("php:\n  version: latest\n  extensions: [redis]\n")?;
    let old = php84();
    let new = PhpPair::new("8.5", "8.5.0-pv1");
    let old_release = old.record_with_extensions(paths.home(), &["redis"])?;
    let new_release = new.record_cli_only(paths.home())?;
    write_extension_catalog(&new_release, &["redis"])?;
    cache_manifest(
        paths.home(),
        &manifest_with_resources(&[manifest_resource(
            "php",
            "8.5",
            vec![
                manifest_track("8.4", &[&old.php]),
                manifest_track("8.5", &[&new.php]),
            ],
        )]),
    )?;
    Database::open(&paths)?
        .replace_project_php_runtime(&project.id, &php_runtime_input("8.4", &[]))?;
    assert_php_shim_runtime(paths.home(), &project, &old_release, "8.4+redis")
}

#[test]
fn php_shim_prefers_the_global_track_to_the_cached_default_outside_projects() -> anyhow::Result<()>
{
    let (tempdir, paths) = test_home()?;
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    let artifacts = php84();
    cache_manifest(paths.home(), &artifacts.manifest())?;
    artifacts.record_cli_only(paths.home())?;
    let offline = || TestEnvironment::offline(paths.home(), tempdir.path());

    let environment = offline();
    let output = run_pv(&["shim:php", "--ini"], &environment)?;
    assert_debug_snapshot!(
        "php_shim_uses_cached_manifest_default_without_network",
        (output, environment.exec_calls())
    );
    environment.assert_offline();

    PhpPair::new("8.3", "8.3.12-pv1").record_cli_only(paths.home())?;
    let mut database = Database::open(&paths)?;
    database.record_global_php_default_track("8.3")?;
    let environment = offline();
    let output = run_pv(&["shim:php", "-r", "echo 1;"], &environment)?;
    assert_debug_snapshot!(
        "php_shim_execs_global_default_track_outside_project",
        (output, environment.exec_calls())
    );
    environment.assert_offline();

    database.record_global_php_default_track("8.4")?;
    let environment = offline();
    let outputs = ["--help", "-h", "--version", "-V"]
        .into_iter()
        .map(|flag| run_pv(&["shim:php", flag], &environment))
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_debug_snapshot!(
        "php_shim_forwards_help_and_version_flags",
        (outputs, environment.exec_calls())
    );
    environment.assert_offline();
    Ok(())
}

#[test]
fn php_shim_uses_global_fallback_for_resource_only_project_without_php() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let project = tempdir.path().join("resources");
    write_fixture(&project.join("pv.yml"), "serve: false\n")?;
    let project_record = register_project(paths.home(), &project, None)?;
    let release = PhpPair::new("8.3", "8.3.12-pv1").record_cli_only(paths.home())?;
    {
        let mut database = Database::open(&paths)?;
        database.record_global_php_default_track("8.3")?;
    }
    let environment = TestEnvironment::offline(paths.home(), &project_record.path);

    let output = run_pv(&["shim:php", "-v"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: release.join("bin/php").as_std_path().to_path_buf(),
            args: vec!["-v".to_string()],
            env: php_exec_env(paths.home(), "8.3")?,
        }]
    );

    Ok(())
}

#[test]
fn php_use_preserves_the_selector_and_records_the_resolved_track() -> anyhow::Result<()> {
    for (selector, config, snapshot) in [
        (
            "8.4",
            "root: .\nhooks:\n  prepare:\n    - cp template.env .env\n  setup:\n    - composer install\n    - pnpm build\n",
            "php_use_updates_project_config_state_and_reports_missing_daemon",
        ),
        (
            "latest",
            "root: .\n",
            "php_use_latest_preserves_alias_in_config_and_records_resolved_track",
        ),
    ] {
        let (tempdir, paths, project) = linked_project(config)?;
        let environment = php84_environment(paths.home(), &project.path)?;

        let output = run_pv(&["php:use", selector], &environment)?;
        let config_file = ProjectConfigFile::read_from_root(&project.path)?;
        let database = Database::open(&paths)?;
        let project_after = project_record_for_snapshot(&database, &project.id)?;
        let records = resource_records(&database, tempdir.path())?;

        assert_eq!(
            config_file
                .config
                .php
                .as_ref()
                .and_then(|php| php.version_selector()),
            Some(selector)
        );
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        assert_debug_snapshot!(
            snapshot,
            (
                output,
                fs_err::read_to_string(project.path.join("pv.yml"))?,
                config_file.config,
                project_after,
                records,
                environment.client.text_request_count(),
                environment.client.byte_request_count(),
            )
        );

        if selector == "8.4" {
            let environment = environment.on_terminal(120).interactive([]);
            let terminal = run_pv(&["php:use", "8.4", "--no-color"], &environment)?;
            assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
            assert_snapshot!("php_use_project_on_a_terminal", terminal.stdout);
        }
    }
    Ok(())
}

#[tokio::test]
async fn php_use_refreshes_other_project_cli_overlay_after_track_upgrade() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let home = root.to_path_buf();
    let paths = PvPaths::for_home(&home);
    let project = root.join("project");
    let other = root.join("other");
    write_fixture(&project.join("pv.yml"), "serve: false\nphp: '8.4'\n")?;
    write_fixture(
        &other.join("pv.yml"),
        "serve: false\nphp:\n  version: '8.4'\n  extensions: [redis]\n",
    )?;
    let project_record = register_project(&home, &project, None)?;
    register_project(&home, &other, None)?;

    let target = TargetPlatform::current()?;
    let old = PhpPair::for_target("8.4", "8.4.7-pv1", target);
    let new = PhpPair::for_target("8.4", "8.4.8-pv1", target);
    old.record(&home)?;
    new.prepare(&home)?;
    cache_manifest(&home, &old.manifest())?;
    let module = "lib/php/extensions/redis.so";
    for artifact in [&old.php, &new.php] {
        let release = release_path(&home, "8.4", artifact);
        write_extension_catalog(&release, &["redis"])?;
    }
    let caddy = paths.resources().join("caddy/2/releases/test-pv1");
    pv_fake::install(&caddy.join("bin/caddy"), pv_fake::Persona::Caddy)?;
    pv_fake::seed_local_ca(&paths)?;
    Database::open(&paths)?
        .record_managed_resource_track_installed("caddy", "2", "test-pv1", &caddy)?;

    let daemon = start_offline_daemon(&paths).await?;
    let outcome = async {
        let overlay_ini = || -> anyhow::Result<Vec<String>> {
            fs::read_dir_paths(&paths.config().join("php-runtimes/8.4+redis"))?
                .iter()
                .map(|dir| Ok(fs::read_to_string(&dir.join("conf.d/50-pv-extensions.ini"))?))
                .collect()
        };
        let old_module = release_path(&home, "8.4", &old.php).join(module);
        let new_release = release_path(&home, "8.4", &new.php);
        let new_ini = format!("extension={}\n", new_release.join(module));
        let startup = wait_for_php_reconciliation(&paths, "job_000001").await?;
        ensure!(
            startup.status == JobStatus::Succeeded,
            "{startup:?}\nGateway log: {:?}",
            fs::read_to_string(&paths.gateway_supervisor_log())
        );
        ensure!(overlay_ini()?.contains(&format!("extension={old_module}\n")));

        let manifest = new.manifest();
        let output = tokio::task::spawn_blocking(move || {
            let mut environment = TestEnvironment::for_resources(
                &home,
                &project_record.path,
                ScriptedClient::default().with_text(&manifest),
            );
            environment.resource_target = Some(target);
            run_pv(&["php:use", "8.4"], &environment)
        })
        .await??;
        ensure!(output.exit_code == ExitCode::SUCCESS, "{output:?}");
        let id = output
            .stdout
            .split_whitespace()
            .find(|word| word.starts_with("job_"))
            .with_context(|| format!("php:use did not report a job: {output:?}"))?;
        let upgraded = wait_for_php_reconciliation(&paths, id).await?;
        ensure!(upgraded.status == JobStatus::Succeeded, "{upgraded:?}");
        ensure!(
            overlay_ini()?.contains(&new_ini),
            "the other Project is missing its standalone PHP overlay for {new_release} after {upgraded:?}"
        );
        ensure!(upgraded.scope == "system", "{upgraded:?}");

        Ok(())
    }
    .await;
    finish_php_daemon_test(&paths, daemon, outcome).await
}

async fn finish_php_daemon_test(
    paths: &PvPaths,
    daemon: daemon::RunningDaemon,
    outcome: anyhow::Result<()>,
) -> anyhow::Result<()> {
    let shutdown = daemon.shutdown().await;
    let stop_runtimes = async {
        let _lifecycle_lock = RuntimeLifecycleLock::acquire_exclusive(paths)?;
        daemon::stop_recorded_runtimes(paths).await
    }
    .await;
    let cleanup = pv_fake::propagate_after_cleanup(
        shutdown.map_err(Into::into),
        stop_runtimes.map_err(Into::into),
    );
    pv_fake::propagate_after_cleanup(outcome, cleanup)
}

async fn wait_for_php_reconciliation(paths: &PvPaths, id: &str) -> anyhow::Result<JobRecord> {
    real::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(job) = Database::open(paths)?.job(id)?
                && job.status != JobStatus::Running
            {
                // A terminal job record can be visible before the daemon releases its lock.
                match JobsLock::acquire(paths) {
                    Ok(_jobs_lock) => return Ok(job),
                    Err(StateError::CoordinationLockHeld { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            clock::poll(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("reconciliation {id} did not finish"))?
}

#[test]
fn php_use_global_changes_the_default_only_after_a_successful_install() -> anyhow::Result<()> {
    for (installed, snapshot) in [
        (
            true,
            "php_use_global_records_default_and_reports_missing_daemon",
        ),
        (
            false,
            "php_use_global_install_failure_leaves_default_and_state_unchanged",
        ),
    ] {
        let (tempdir, paths) = test_home()?;
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        let artifacts = php84();
        if installed {
            artifacts.prepare(paths.home())?;
        } else {
            php83().record(paths.home())?;
            Database::open(&paths)?.record_global_php_default_track("8.3")?;
        }
        let environment = TestEnvironment::for_resources(
            paths.home(),
            tempdir.path(),
            ScriptedClient::default().with_text(&artifacts.manifest()),
        );
        let output = run_pv(&["php:use", "8.4", "--global"], &environment)?;
        let database = Database::open(&paths)?;
        assert_debug_snapshot!(
            snapshot,
            (
                output,
                database.global_php_default_track()?,
                resource_records(&database, tempdir.path())?,
                environment.client.text_request_count(),
                environment.client.byte_request_count(),
            )
        );
        if installed {
            let environment = environment.on_terminal(120).interactive([]);
            let terminal = run_pv(&["php:use", "8.4", "--global", "--no-color"], &environment)?;
            assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
            assert_snapshot!("php_use_global_on_a_terminal", terminal.stdout);
        }
    }
    Ok(())
}

#[test]
fn failed_php_use_keeps_the_project_config_and_state() -> anyhow::Result<()> {
    for conflict in [false, true] {
        let config = "php: '8.3'\nroot: .\n";
        let (tempdir, paths, project) = linked_project(config)?;
        select_project_php_track(paths.home(), &project, "8.3")?;
        let alternate = project.path.join("pv.yaml");
        let environment = if conflict {
            write_fixture(&alternate, "php: '8.2'\n")?;
            php84_environment(paths.home(), &project.path)?
        } else {
            TestEnvironment::for_resources(paths.home(), &project.path, ScriptedClient::default())
        };

        let mut output = run_pv(&["php:use", "8.4"], &environment)?;
        let database = Database::open(&paths)?;
        let after = project_record_for_snapshot(&database, &project.id)?;
        let records = resource_records(&database, tempdir.path())?;
        assert_eq!(fs_err::read_to_string(project.path.join("pv.yml"))?, config);
        let texts = environment.client.text_request_count();
        let downloads = environment.client.byte_request_count();
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        if conflict {
            environment.assert_offline();
            let other = fs_err::read_to_string(alternate)?;
            assert_debug_snapshot!(
                "php_use_config_conflict_leaves_project_config_and_state_unchanged",
                (output, config, other, after, records, texts, downloads)
            );
        } else {
            let url = resources::default_artifact_manifest_url();
            assert_eq!(environment.client.text_requests(), [url]);
            output.stderr = output.stderr.replace(url, "<artifact-manifest>");
            assert_debug_snapshot!(
                "php_use_install_failure_leaves_project_config_and_state_unchanged",
                (output, config, after, records, texts, downloads)
            );
        }
    }
    Ok(())
}

#[test]
fn php_install_uses_manifest_default_and_installs_pair_without_network() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let environment = php84_environment(paths.home(), tempdir.path())?;

    assert_debug_snapshot!(environment.run_resource(&["php:install"], tempdir.path())?);

    Ok(())
}

#[test]
fn php_install_warns_when_newest_artifact_is_revoked() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let fallback = php84();
    let newer = PhpPair::new("8.4", "8.4.9-pv1");
    let manifest = manifest_with_resources(&[
        single_track(
            "php",
            "8.4",
            &[&fallback.php, &newer.php.revoked("failed smoke test")],
        ),
        single_track(
            "frankenphp",
            "8.4",
            &[
                &fallback.frankenphp,
                &newer.frankenphp.revoked("failed smoke test"),
            ],
        ),
    ]);
    fallback.prepare(paths.home())?;
    let environment = TestEnvironment::for_resources(
        paths.home(),
        tempdir.path(),
        ScriptedClient::default()
            .with_text(&manifest)
            .with_text(&manifest),
    );

    assert_debug_snapshot!(environment.run_resource(&["php:install", "8.4"], tempdir.path())?);

    let mut stdout = Vec::new();
    let exit_code = run_with_environment(
        ["pv", "php:install", "8.4"],
        &environment,
        &mut stdout,
        &mut ClosedStderr,
    )?;
    assert_eq!(exit_code, ExitCode::SUCCESS);

    Ok(())
}

fn current_app_manifest(paths: &PvPaths) -> anyhow::Result<String> {
    // Keep the test monitor as the active binary through the real app-current update phase.
    let version = env!("CARGO_PKG_VERSION");
    app_release::install_binary(paths, version, &pv_fake::example_binary("pv-monitor")?)?;
    app_release::activate(paths, version)?;
    platform::write_daemon_registration_file(
        &Utf8PathBuf::try_from(platform::daemon_registration_path(
            paths.home().as_std_path(),
        ))?,
        &platform::DaemonRegistrationConfig::for_paths(paths),
    )?;
    Ok(json!({
        "schema_version": 2, "channel": "stable", "version": version,
        "minimum_pv_version": "0.1.0", "published_at": "2026-06-11T12:00:00Z",
        "assets": [{
            "platform": TargetPlatform::current()?.as_str(),
            "url": "https://example.test/pv", "sha256": "a".repeat(64), "size": 1,
            "helper": {
                "version": platform::PRIVILEGED_HELPER_VERSION,
                "protocol_version": platform::HELPER_PROTOCOL_VERSION,
                "url": "https://example.test/pv-helper", "sha256": "b".repeat(64), "size": 1,
            }
        }]
    })
    .to_string())
}

#[tokio::test]
async fn php_update_rolls_back_rejected_worker_config() -> anyhow::Result<()> {
    for command in ["update", "php:update"] {
        exercise_php_update(command, WorkerUpdate::Rejected).await?;
    }
    exercise_php_update("update", WorkerUpdate::BothRejected).await
}

#[tokio::test]
async fn php_update_rolls_back_worker_start_failure() -> anyhow::Result<()> {
    for command in ["update", "php:update"] {
        exercise_php_update(command, WorkerUpdate::Exited).await?;
    }
    Ok(())
}

#[tokio::test]
async fn php_update_restores_the_applied_extensions_after_a_bad_build() -> anyhow::Result<()> {
    for outcome in [WorkerUpdate::BadCatalog, WorkerUpdate::ChangedExtensions] {
        exercise_php_update("php:update", outcome).await?;
    }
    Ok(())
}

#[tokio::test]
async fn php_update_refuses_a_revoked_previous_pair_and_still_recovers_caddy() -> anyhow::Result<()>
{
    exercise_php_update("update", WorkerUpdate::PreviousRevoked).await
}

#[tokio::test]
async fn php_update_waits_for_ready_workers_and_warns_about_revocations() -> anyhow::Result<()> {
    exercise_php_update("php:update", WorkerUpdate::Ready).await
}

#[tokio::test]
async fn php_update_recovers_an_earlier_pair_when_a_later_download_fails() -> anyhow::Result<()> {
    for command in ["update", "php:update"] {
        exercise_php_update(command, WorkerUpdate::Partial).await?;
    }
    Ok(())
}

#[tokio::test]
async fn php_update_reports_restore_failure_and_keeps_links_in_sync_with_records()
-> anyhow::Result<()> {
    exercise_php_update("php:update", WorkerUpdate::RestoreFailed).await
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WorkerUpdate {
    Rejected,
    BothRejected,
    BadCatalog,
    ChangedExtensions,
    PreviousRevoked,
    Exited,
    Ready,
    Partial,
    RestoreFailed,
}

fn check_current_release(
    home: &Utf8Path,
    track: &str,
    artifact: &FixtureArtifact,
) -> anyhow::Result<()> {
    let paths = PvPaths::for_home(home);
    let record = Database::open(&paths)?.managed_resource_track(&artifact.resource_name, track)?;
    ensure!(
        record.installed_version.as_ref() == Some(&artifact.version),
        "{record:?}"
    );
    ensure!(
        record.current_artifact_path == Some(release_path(home, track, artifact)),
        "{record:?}"
    );
    let current = paths
        .resources()
        .join(&artifact.resource_name)
        .join(track)
        .join("current");
    ensure!(fs::read_link(&current)? == format!("releases/{}", artifact.version));
    Ok(())
}

async fn exercise_php_update(command: &'static str, outcome: WorkerUpdate) -> anyhow::Result<()> {
    let (_directory, paths, project) =
        linked_project("php:\n  version: '8.4'\n  extensions: [redis]\nroot: .\n")?;
    let home = paths.home();
    let mut database = Database::open(&paths)?;
    let runtime_key = "8.4+redis";
    database.assign_port(
        PortRequest::php_worker(runtime_key, pv_fake::port()?),
        |_| true,
    )?;

    let target = TargetPlatform::current()?;
    let old = PhpPair::for_target("8.4", "8.4.7-pv1", target);
    let new = PhpPair::for_target("8.4", "8.4.8-pv1", target);
    old.record_with_extensions(home, &["redis"])?;
    new.prepare(home)?;
    for artifact in [&new.php, &new.frankenphp] {
        write_extension_catalog(&release_path(home, "8.4", artifact), &["redis"])?;
    }
    let worker =
        |pair: &PhpPair| release_path(home, "8.4", &pair.frankenphp).join("bin/frankenphp");
    pv_fake::install(&worker(&old), Persona::FrankenPhp)?;
    let mut settings = FakeSettings::default();
    match outcome {
        WorkerUpdate::BadCatalog => write_fixture(
            &release_path(home, "8.4", &new.frankenphp).join(PHP_EXTENSION_METADATA_PATH),
            "invalid",
        )?,
        WorkerUpdate::ChangedExtensions => {
            write_extension_catalog(&release_path(home, "8.4", &new.frankenphp), &[])?;
            database.assign_port(PortRequest::php_worker("8.4", pv_fake::port()?), |_| true)?;
            settings.validate_exit_code = Some(42);
        }
        WorkerUpdate::Rejected
        | WorkerUpdate::BothRejected
        | WorkerUpdate::PreviousRevoked
        | WorkerUpdate::Partial
        | WorkerUpdate::RestoreFailed => settings.validate_exit_code = Some(42),
        WorkerUpdate::Exited => settings.run_exit_code = Some(42),
        WorkerUpdate::Ready => {}
    }
    let candidate = pv_fake::install_with_settings(&worker(&new), Persona::FrankenPhp, settings)?;

    // An unrelated PHP track should advance through either command, and Caddy only through pv update.
    let other = PhpPair::for_target("8.3", "8.3.23-pv1", target);
    PhpPair::for_target("8.3", "8.3.22-pv1", target).record(home)?;
    other.prepare(home)?;
    let caddy = FixtureArtifact::new("caddy", "2.11.4-pv1", target.as_str());
    let next_caddy = FixtureArtifact::new("caddy", "2.11.5-pv1", target.as_str());
    let gateway = |artifact: &FixtureArtifact| release_path(home, "2", artifact).join("bin/caddy");
    record_installed_artifact(home, "2", &caddy)?;
    pv_fake::install(&gateway(&caddy), Persona::Caddy)?;
    pv_fake::install_with_settings(
        &gateway(&next_caddy),
        Persona::Caddy,
        FakeSettings {
            validate_exit_code: (outcome == WorkerUpdate::BothRejected).then_some(53),
            run_exit_code: (outcome == WorkerUpdate::PreviousRevoked).then_some(53),
            ..FakeSettings::default()
        },
    )?;
    pv_fake::seed_local_ca(&paths)?;
    let missing = PhpPair::for_target("8.5", "8.5.2-pv1", target);
    if outcome == WorkerUpdate::Partial {
        PhpPair::for_target("8.5", "8.5.1-pv1", target).record(home)?;
    }
    let revoked = PhpPair::for_target("8.4", "8.4.9-pv1", target);
    let previous = if outcome == WorkerUpdate::PreviousRevoked {
        old.frankenphp.clone().revoked("withdrawn")
    } else {
        old.frankenphp.clone()
    };
    let revoked_php = revoked.php.revoked("failed smoke test");
    let revoked_worker = revoked.frankenphp.revoked("failed smoke test");
    let revoked_other =
        FixtureArtifact::new("php", "8.3.24-pv1", target.as_str()).revoked("withdrawn");
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![
                manifest_track("8.3", &[&other.php, &revoked_other]),
                manifest_track("8.4", &[&new.php, &revoked_php]),
                manifest_track("8.5", &[&missing.php]),
            ],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![
                manifest_track("8.3", &[&other.frankenphp]),
                manifest_track("8.4", &[&previous, &new.frankenphp, &revoked_worker]),
                manifest_track("8.5", &[&missing.frankenphp]),
            ],
        ),
        single_track("caddy", "2", &[&next_caddy]),
    ]);
    cache_manifest(home, &old.manifest())?;
    let app_manifest = (command == "update")
        .then(|| current_app_manifest(&paths))
        .transpose()?;
    pv_fake::seed_dns_port(&paths)?;
    let host = test_host()?;
    let client = ScriptedClient::serving(manifest, [])
        .with_download_status(404)
        .with_download_status(404);
    let catalog = daemon::RuntimeCatalog::new("https://example.test/manifest.json", client)?;
    crate::file_events::wait_for_file_events_before_now().await?;
    let daemon = daemon::RunningDaemon::start_with_catalog(paths.clone(), host, catalog).await?;
    let outcome = async {
        let startup = wait_for_php_reconciliation(&paths, "job_000001").await?;
        ensure!(startup.status == JobStatus::Succeeded, "{startup:?}");
        let runtime_pid = |metadata: &Utf8Path| -> anyhow::Result<_> {
            Ok(daemon::supervisor::adopt_recorded(&paths, metadata)?
                .with_context(|| format!("no running process for {metadata}"))?
                .pid())
        };
        let worker_pid = || runtime_pid(&paths.worker_runtime_metadata(runtime_key));
        let gateway_pid = || runtime_pid(&paths.gateway_runtime_metadata());
        let gateway_before = gateway_pid()?;
        let before = worker_pid()?;
        let applied = database.require_project(&project.id)?.php_runtime;
        if outcome == WorkerUpdate::RestoreFailed {
            state::testing::execute_batch(
                &mut database,
                "CREATE TRIGGER reject_restore BEFORE UPDATE OF installed_version ON managed_resource_tracks
                 WHEN NEW.resource_name = 'frankenphp' AND NEW.installed_version = '8.4.7-pv1'
                 BEGIN SELECT RAISE(ABORT, 'forced restore failure'); END;",
            )?;
        }
        let run = |args: &[&'static str]| {
            let home = home.to_owned();
            let manifest = app_manifest.clone();
            let args = args.to_vec();
            tokio::task::spawn_blocking(move || {
                let mut client = ScriptedClient::default();
                if let Some(manifest) = manifest {
                    client = client.with_text(&manifest);
                }
                let mut environment = TestEnvironment::for_resources(&home, &home, client);
                environment.resource_target = Some(target);
                run_pv(&args, &environment)
            })
        };
        let output = run(&[command]).await??;
        let job = database
            .recent_jobs()?
            .into_iter()
            .find(|job| job.kind == "update")
            .context("missing update job")?;
        ensure!(
            job.scope == if command == "update" { "system" } else { "php" },
            "{job:?}"
        );
        assert_eq!(
            candidate.events()?.is_empty(),
            outcome == WorkerUpdate::BadCatalog,
            "{command}: {output:?}"
        );
        check_current_release(home, "8.3", &other.php)?;
        check_current_release(home, "8.3", &other.frankenphp)?;
        let expected_caddy = match (command, outcome) {
            ("php:update", _)
            | (_, WorkerUpdate::Partial | WorkerUpdate::BothRejected | WorkerUpdate::PreviousRevoked) => {
                &caddy
            }
            _ => &next_caddy,
        };
        check_current_release(home, "2", expected_caddy)?;
        assert_eq!(
            gateway_pid()? == gateway_before,
            expected_caddy.version == caddy.version
        );
        let warnings = output
            .stderr
            .lines()
            .filter(|line| line.starts_with("warning: "))
            .collect::<Vec<_>>();
        if outcome == WorkerUpdate::Ready {
            ensure!(
                output.exit_code == ExitCode::SUCCESS && job.status == JobStatus::Succeeded,
                "{output:?}"
            );
            ensure!(worker_pid()? != before);
            check_current_release(home, "8.4", &new.php)?;
            check_current_release(home, "8.4", &new.frankenphp)?;
            assert_debug_snapshot!("php_update_success", (output.stdout, warnings));
            return Ok(());
        }
        if command == "php:update"
            && matches!(outcome, WorkerUpdate::Rejected | WorkerUpdate::Partial)
        {
            assert_eq!(
                warnings,
                ["warning: newest php artifact 8.3.24-pv1 for track 8.3 was revoked (withdrawn); installed fallback 8.3.23-pv1"]
            );
        }
        ensure!(
            output.exit_code == ExitCode::FAILURE && job.status == JobStatus::Failed,
            "{output:?}"
        );
        let error = job.error.context("missing update failure")?;
        ensure!(output.stderr.contains(&error), "{output:?} {error}");
        ensure!(
            error.contains(match outcome {
                WorkerUpdate::Exited => "exited before readiness",
                WorkerUpdate::BadCatalog => "invalid PHP extension metadata",
                _ => "FrankenPHP config validation failed",
            }),
            "{error}"
        );
        if outcome == WorkerUpdate::BothRejected {
            ensure!(error.contains("Caddy config validation failed"), "{error}");
        }
        if matches!(
            outcome,
            WorkerUpdate::RestoreFailed | WorkerUpdate::PreviousRevoked
        ) {
            let failure = if outcome == WorkerUpdate::PreviousRevoked {
                "was revoked"
            } else {
                "forced restore failure"
            };
            ensure!(error.contains(failure), "{error}");
            check_current_release(home, "8.4", &new.php)?;
            check_current_release(home, "8.4", &new.frankenphp)?;
            ensure!(worker_pid()? == before);
            return Ok(());
        }
        if outcome == WorkerUpdate::Partial {
            ensure!(
                error.contains("HTTP status 404") && error.contains("updated 2 artifact(s)"),
                "{error}"
            );
        }
        check_current_release(home, "8.4", &old.php)?;
        check_current_release(home, "8.4", &old.frankenphp)?;
        assert_eq!(database.require_project(&project.id)?.php_runtime, applied);
        let recovered = worker_pid()?;
        ensure!((before != recovered) == (outcome == WorkerUpdate::Exited));
        let restart = run(&["php:restart", "8.4"]).await??;
        ensure!(restart.exit_code == ExitCode::SUCCESS, "{restart:?}");
        ensure!(worker_pid()? != recovered);
        Ok(())
    }
    .await;
    finish_php_daemon_test(&paths, daemon, outcome).await
}

#[test]
fn php_update_requires_daemon_before_changing_the_pair() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    PhpPair::new("8.4", "8.4.7-pv1").record(paths.home())?;
    let environment = php84_environment(paths.home(), tempdir.path())?;

    assert_debug_snapshot!(environment.run_resource(&["php:update"], tempdir.path())?);

    Ok(())
}

#[test]
fn php_uninstall_requires_force_for_a_project_track_and_queues_both_removals() -> anyhow::Result<()>
{
    let (tempdir, paths) = test_home()?;
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    let environment = php84_environment(paths.home(), &project)?;
    let install = run_pv(&["php:install", "8.4"], &environment)?;
    assert_eq!(install.exit_code, ExitCode::SUCCESS);
    let project_record = register_project(paths.home(), &project, Some("acme.test"))?;
    select_project_php_track(paths.home(), &project_record, "8.4")?;

    let database = Database::open(&paths)?;
    let uninstall = run_pv(&["php:uninstall", "8.4"], &environment)?;
    let records = resource_records(&database, tempdir.path())?;
    assert_debug_snapshot!(
        "php_uninstall_refuses_a_project_track_without_force",
        (uninstall, records)
    );

    let command = &["php:uninstall", "8.4", "--force", "--prune", "--no-color"];
    let before = resource_records(&database, tempdir.path())?;
    let refused = run_pv(command, &environment)?;
    assert_eq!(resource_records(&database, tempdir.path())?, before);
    let environment = environment
        .on_terminal(120)
        .interactive([Step::Answer(Answer::Confirmed(true))]);
    let uninstall = run_pv(command, &environment)?;
    let records = resource_records(&database, tempdir.path())?;
    assert_debug_snapshot!(
        "php_uninstall_force_prune_queues_both_removal_intents_for_a_project_track",
        (
            refused,
            environment.prompts.transcript(),
            uninstall,
            records
        )
    );
    Ok(())
}

#[test]
fn php_uninstall_protects_global_and_inherited_defaults() -> anyhow::Result<()> {
    for global in [true, false] {
        let (tempdir, paths) = test_home()?;
        let project = tempdir.path().join("acme");
        let artifacts = php84();
        artifacts.record(paths.home())?;
        let mut database = Database::open(&paths)?;
        if global {
            fs_err::create_dir_all(&project)?;
            database.record_global_php_default_track("8.4")?;
        } else {
            write_fixture(&project.join("pv.yml"), "root: .\n")?;
            cache_manifest(paths.home(), &artifacts.manifest())?;
            register_project(paths.home(), &project, Some("acme.test"))?;
        }
        let environment = TestEnvironment::offline(paths.home(), &project);
        let uninstall = run_pv(&["php:uninstall", "8.4"], &environment)?;
        let records = resource_records(&database, tempdir.path())?;
        let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
        let snapshot = if global {
            "php_uninstall_refuses_global_default_track_without_force"
        } else {
            "php_uninstall_refuses_a_project_track_without_force"
        };
        assert_debug_snapshot!(snapshot, (uninstall, records));
    }
    Ok(())
}

#[test]
fn php_uninstall_prune_requires_confirmation_and_defaults_to_no() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    php84().record(paths.home())?;
    let environment = TestEnvironment::offline(paths.home(), tempdir.path());
    let database = Database::open(&paths)?;
    let command = &["php:uninstall", "8.4", "--prune"];
    let output = run_pv(command, &environment)?;
    let records = resource_records(&database, tempdir.path())?;
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_debug_snapshot!(
        "php_uninstall_prune_refuses_without_terminal",
        (output, &records)
    );

    let output = run_pv(
        command,
        &environment.on_terminal(100).interactive([Step::Accept]),
    )?;
    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.contains("Prune cancelled."));
    assert_eq!(resource_records(&database, tempdir.path())?, records);
    Ok(())
}

#[test]
fn php_list_marks_global_default_track() -> anyhow::Result<()> {
    let (tempdir, paths) = test_home()?;
    let explicit_project = tempdir.path().join("explicit");
    let default_project = tempdir.path().join("default");
    write_fixture(&explicit_project.join("pv.yml"), "root: .\n")?;
    write_fixture(&default_project.join("pv.yml"), "root: .\n")?;
    let environment = php84_environment(paths.home(), &explicit_project)?;
    let install = run_pv(&["php:install", "8.4"], &environment)?;
    let explicit_project_record =
        register_project(paths.home(), &explicit_project, Some("explicit.test"))?;
    let _default_project_record =
        register_project(paths.home(), &default_project, Some("default.test"))?;
    select_project_php_track(paths.home(), &explicit_project_record, "8.4")?;
    // Without a global default, inherited Projects use the manifest default.
    let inherited = run_pv(&["php:list"], &environment)?;
    {
        let mut database = Database::open(&paths)?;
        database.record_global_php_default_track("8.4")?;
    }

    let list = run_pv(&["php:list"], &environment)?;
    let environment = environment.on_terminal(200).interactive([]);
    let decorated = run_pv(&["php:list", "--no-color"], &environment)?;

    assert_eq!(install.exit_code, ExitCode::SUCCESS);
    assert_eq!(decorated.exit_code, ExitCode::SUCCESS);
    let _settings = tempdir_settings(tempdir.path()).bind_to_scope();
    assert_eq!(inherited, list);
    assert_debug_snapshot!(list);
    assert_snapshot!("php_list_on_a_terminal", decorated.stdout);

    Ok(())
}

fn select_project_php_track(
    home: &Utf8Path,
    project: &ProjectRecord,
    track: &str,
) -> anyhow::Result<()> {
    let mut database = Database::open(&PvPaths::for_home(home))?;
    database.replace_project_php_runtime(&project.id, &php_runtime_input(track, &[]))?;

    Ok(())
}

fn project_record_for_snapshot(database: &Database, id: &str) -> anyhow::Result<ProjectRecord> {
    let mut project = database.require_project(id)?;
    project.id.clear();
    project.created_at.clear();
    project.updated_at.clear();
    Ok(project)
}

fn php84_environment(home: &Utf8Path, current_dir: &Utf8Path) -> anyhow::Result<TestEnvironment> {
    let artifacts = php84();
    artifacts.prepare(home)?;
    Ok(TestEnvironment::for_resources(
        home,
        current_dir,
        ScriptedClient::default().with_text(&artifacts.manifest()),
    ))
}

fn cache_manifest(home: &Utf8Path, manifest: &str) -> anyhow::Result<()> {
    let paths = PvPaths::for_home(home);
    write_fixture(&paths.downloads().join("manifest.json"), manifest)
}
