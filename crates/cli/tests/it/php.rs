use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, ensure};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use cli::run_with_environment;
use config::ProjectConfigFile;
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::clock::{self, real};
use pv_fake::write_fixture;
use resources::TargetPlatform;
use state::{
    Database, ManagedResourceDesiredState, ManagedResourceTrackRecord, ProjectMode, ProjectRecord,
};
use state::{JobRecord, JobStatus, JobsLock, PvPaths, RuntimeLifecycleLock, StateError, fs};

use crate::file_events;
use crate::support::php_cli::{
    ExecCall, PhpPairArtifacts, TestEnvironment, manifest_resource, manifest_track,
    manifest_with_resources, php_pair_artifacts, php_pair_artifacts_for_platform,
    prepare_existing_php_pair_releases, record_installed_php, record_installed_php_pair,
    record_installed_php_with_extensions, register_project, register_project_with_mode,
    release_path, revoked_artifact, runtime_fixture_artifact, with_tempdir_filters,
    write_extension_catalog,
};
use crate::support::resource_cli::{ScriptedClient, pv_paths, resource_record_snapshots};
use crate::support::run_pv;
use crate::support::test_host;

struct ClosedStderr;

impl Write for ClosedStderr {
    fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn php_exec_env(home: &Utf8Path, track: &str) -> anyhow::Result<Vec<(String, String)>> {
    let defaults = resources::php_track_defaults(&pv_paths(home), track)?;

    Ok(vec![
        ("PHPRC".to_string(), defaults.etc_dir().to_string()),
        (
            "PHP_INI_SCAN_DIR".to_string(),
            defaults.conf_dir().to_string(),
        ),
    ])
}

#[test]
#[cfg(target_os = "macos")]
fn php_shim_does_not_create_state_during_exclusive_shutdown() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    fs_err::create_dir_all(&home)?;
    let paths = pv_paths(&home);
    let _exclusive = RuntimeLifecycleLock::acquire_exclusive(&paths)?;
    let environment = TestEnvironment::new(&home, &home, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-v"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(!fs::path_entry_exists(paths.root())?);
    assert!(environment.exec_calls().is_empty());
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!(output);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn php_shim_fails_clearly_when_resolved_project_track_is_missing() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(&project.join("pv.yml"), "php: 8.4\n")?;
    let project_record = register_project(&home, &project, "acme.test")?;
    select_project_php_track(&home, &project_record, "8.4")?;
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-v"], &environment)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert!(environment.exec_calls().is_empty());
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    assert_debug_snapshot!(output);

    Ok(())
}

#[test]
fn php_shim_execs_resolved_project_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(&project.join("pv.yml"), "php: 8.4\n")?;
    let project_record = register_project(&home, &project, "acme.test")?;
    select_project_php_track(&home, &project_record, "8.4")?;
    let release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-v"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: release.join("bin/php").as_std_path().to_path_buf(),
            args: vec!["-v".to_string()],
            env: php_exec_env(&home, "8.4")?,
        }]
    );
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((output, exec_calls));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_shim_runtime_follows_project_config_extensions() -> anyhow::Result<()> {
    let cases = [
        (
            "php:\n  version: 8.4\n  extensions: [redis]\n",
            ["redis"].as_slice(),
            ["redis"].as_slice(),
            "8.4+redis",
        ),
        (
            "php:\n  version: 8.4\n  extensions: [redis]\n",
            [].as_slice(),
            [].as_slice(),
            "8.4+redis",
        ),
        (
            "php:\n  version: 8.4\n",
            ["redis"].as_slice(),
            ["redis"].as_slice(),
            "8.4",
        ),
        (
            "php:\n  version: 8.4\n  extensions: [redis, pdo_sqlsrv]\n",
            ["redis"].as_slice(),
            ["redis"].as_slice(),
            "8.4+redis",
        ),
        (
            "php:\n  version: 8.4\n  extensions: [redis, pdo_sqlsrv]\n",
            ["redis", "pdo_sqlsrv"].as_slice(),
            ["redis", "pdo_sqlsrv"].as_slice(),
            "8.4+redis",
        ),
        (
            "serve: false\nphp:\n  version: 8.4\n  extensions: [redis, pdo_sqlsrv]\n",
            ["redis", "pdo_sqlsrv"].as_slice(),
            ["redis"].as_slice(),
            "8.4+pdo_sqlsrv+redis",
        ),
    ];

    for (config, applied_request, applied_loaded, runtime_key) in cases {
        let tempdir = tempdir()?;
        let home = tempdir.path().join("home");
        let project = tempdir.path().join("acme");
        fs_err::create_dir_all(&project)?;
        write_fixture(&project.join("pv.yml"), config)?;
        let project_record = register_project(&home, &project, "acme.test")?;
        let release = record_installed_php_with_extensions(&home, "8.4", "8.4.8-pv1", &["redis"])?;
        write_extension_catalog(&release, &["redis", "pdo_sqlsrv"])?;
        if !applied_request.is_empty() {
            let mut database = Database::open(&pv_paths(&home))?;
            database.replace_project_php_runtime(
                &project_record.id,
                Some(&state::ProjectPhpRuntimeInput {
                    track: "8.4".to_string(),
                    requested_extensions: applied_request
                        .iter()
                        .map(|name| name.to_string())
                        .collect(),
                    loaded_extensions: applied_loaded.iter().map(|name| name.to_string()).collect(),
                    ignored_extensions: applied_request
                        .iter()
                        .filter(|name| !applied_loaded.contains(name))
                        .map(|name| name.to_string())
                        .collect(),
                }),
            )?;
        } else {
            select_project_php_track(&home, &project_record, "8.4")?;
        }
        let environment =
            TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

        let output = run_pv(&["shim:php", "-m"], &environment)?;
        let exec_calls = environment.exec_calls();

        let paths = pv_paths(&home);
        if ProjectConfigFile::read_from_root(&project)?
            .config
            .serves_php()
        {
            let plan = daemon::gateway::build_runtime_plan(&paths)?;
            let [worker] = plan.workers.as_slice() else {
                anyhow::bail!("expected a single worker for {config}");
            };
            assert_eq!(worker.runtime_key, runtime_key, "{config}");
        }
        let mut expected_env = php_exec_env(&home, "8.4")?;
        assert_eq!(output.exit_code, ExitCode::SUCCESS, "{config}");
        if runtime_key != "8.4" {
            let (_, scan_dir) = &exec_calls[0].env[1];
            let Some((_, overlay)) = scan_dir.rsplit_once(':') else {
                anyhow::bail!("expected an extension overlay for {config}");
            };
            let runtime_dir = paths.config().join("php-runtimes").join(runtime_key);
            let Ok(relative_overlay) = Utf8Path::new(overlay).strip_prefix(&runtime_dir) else {
                anyhow::bail!(
                    "expected an overlay under {runtime_dir} for {config}, got {overlay}"
                );
            };
            let components = relative_overlay.iter().collect::<Vec<_>>();
            let [digest, "conf.d"] = components.as_slice() else {
                anyhow::bail!("expected a digest directory for {config}: {overlay}");
            };
            assert_eq!(digest.len(), 64, "{overlay}");
            assert!(
                digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "{overlay}"
            );
            expected_env[1].1.push_str(&format!(":{overlay}"));
        }
        assert_eq!(exec_calls[0].env, expected_env, "{config}");
    }

    Ok(())
}

#[test]
fn php_shim_uses_persisted_runtime_when_project_config_is_invalid() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(
        &project.join("pv.yml"),
        "php:\n  version: 8.4\n  extensions: [redis]\n",
    )?;
    let project_record = register_project(&home, &project, "acme.test")?;
    let release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    write_extension_catalog(&release, &["redis"])?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.replace_project_php_runtime(
            &project_record.id,
            Some(&state::ProjectPhpRuntimeInput {
                track: "8.4".to_string(),
                requested_extensions: vec!["redis".to_string()],
                loaded_extensions: vec!["redis".to_string()],
                ignored_extensions: Vec::new(),
            }),
        )?;
    }
    write_fixture(&project.join("pv.yml"), "php:\n  version: [\n")?;
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-m"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls[0].program,
        release.join("bin/php").as_std_path().to_path_buf(),
    );
    assert!(exec_calls[0].env.iter().any(|(key, value)| {
        key == "PHP_INI_SCAN_DIR"
            && value.contains("php-runtimes/8.4+redis/")
            && value.ends_with("/conf.d")
    }));

    Ok(())
}

#[test]
fn php_shim_resolves_config_track_when_recomputing_extensions() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(
        &project.join("pv.yml"),
        "php:\n  version: 8.4\n  extensions: [xdebug]\n",
    )?;
    let project_record = register_project(&home, &project, "acme.test")?;
    let old_release = record_installed_php(&home, "8.3", "8.3.25-pv1")?;
    write_extension_catalog(&old_release, &["redis"])?;
    let new_release = record_installed_php_with_extensions(&home, "8.4", "8.4.8-pv1", &["xdebug"])?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.replace_project_php_runtime(
            &project_record.id,
            Some(&state::ProjectPhpRuntimeInput {
                track: "8.3".to_string(),
                requested_extensions: vec!["redis".to_string()],
                loaded_extensions: vec!["redis".to_string()],
                ignored_extensions: Vec::new(),
            }),
        )?;
    }
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-m"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls[0].program,
        new_release.join("bin/php").as_std_path().to_path_buf(),
    );
    assert!(exec_calls[0].env.iter().any(|(key, value)| {
        key == "PHP_INI_SCAN_DIR"
            && value.contains("php-runtimes/8.4+xdebug/")
            && value.ends_with("/conf.d")
    }));

    Ok(())
}

#[test]
fn php_shim_recomputes_latest_extensions_against_persisted_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(
        &project.join("pv.yml"),
        "php:\n  version: latest\n  extensions: [redis]\n",
    )?;
    let project_record = register_project(&home, &project, "acme.test")?;
    let old_release = record_installed_php_with_extensions(&home, "8.4", "8.4.8-pv1", &["redis"])?;
    let new_release = record_installed_php(&home, "8.5", "8.5.0-pv1")?;
    write_extension_catalog(&new_release, &["redis"])?;
    let old_artifact =
        runtime_fixture_artifact("php", "8.4.8-pv1", "bin/php", TargetPlatform::DarwinArm64);
    let new_artifact =
        runtime_fixture_artifact("php", "8.5.0-pv1", "bin/php", TargetPlatform::DarwinArm64);
    cache_manifest(
        &home,
        &manifest_with_resources(&[manifest_resource(
            "php",
            "8.5",
            vec![
                manifest_track("8.4", &[&old_artifact]),
                manifest_track("8.5", &[&new_artifact]),
            ],
        )]),
    )?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.replace_project_php_runtime(
            &project_record.id,
            Some(&state::ProjectPhpRuntimeInput {
                track: "8.4".to_string(),
                requested_extensions: Vec::new(),
                loaded_extensions: Vec::new(),
                ignored_extensions: Vec::new(),
            }),
        )?;
    }
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-m"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls[0].program,
        old_release.join("bin/php").as_std_path().to_path_buf(),
    );
    assert!(exec_calls[0].env.iter().any(|(key, value)| {
        key == "PHP_INI_SCAN_DIR"
            && value.contains("php-runtimes/8.4+redis/")
            && value.ends_with("/conf.d")
    }));

    Ok(())
}

#[test]
fn php_shim_resolves_global_default_track_for_extension_only_config() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(&project.join("pv.yml"), "php:\n  extensions: [redis]\n")?;
    let project_record = register_project(&home, &project, "acme.test")?;
    let old_release = record_installed_php(&home, "8.3", "8.3.25-pv1")?;
    write_extension_catalog(&old_release, &["redis"])?;
    let new_release = record_installed_php_with_extensions(&home, "8.4", "8.4.8-pv1", &["redis"])?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.4")?;
        database.replace_project_php_runtime(
            &project_record.id,
            Some(&state::ProjectPhpRuntimeInput {
                track: "8.3".to_string(),
                requested_extensions: vec!["redis".to_string()],
                loaded_extensions: vec!["redis".to_string()],
                ignored_extensions: Vec::new(),
            }),
        )?;
    }
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-m"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls[0].program,
        new_release.join("bin/php").as_std_path().to_path_buf(),
    );
    assert!(exec_calls[0].env.iter().any(|(key, value)| {
        key == "PHP_INI_SCAN_DIR"
            && value.contains("php-runtimes/8.4+redis/")
            && value.ends_with("/conf.d")
    }));

    Ok(())
}

#[test]
fn php_shim_execs_global_default_track_outside_project() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let release = record_installed_php(&home, "8.3", "8.3.12-pv1")?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.3")?;
    }
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-r", "echo 1;"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: release.join("bin/php").as_std_path().to_path_buf(),
            args: vec!["-r".to_string(), "echo 1;".to_string()],
            env: php_exec_env(&home, "8.3")?,
        }]
    );
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((output, exec_calls));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_shim_uses_global_fallback_for_resource_only_project_without_php() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("resources");
    fs_err::create_dir_all(&project)?;
    write_fixture(&project.join("pv.yml"), "serve: false\n")?;
    let project_record =
        register_project_with_mode(&home, &project, "ignored.test", ProjectMode::ResourceOnly)?;
    let release = record_installed_php(&home, "8.3", "8.3.12-pv1")?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.3")?;
    }
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["shim:php", "-v"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: release.join("bin/php").as_std_path().to_path_buf(),
            args: vec!["-v".to_string()],
            env: php_exec_env(&home, "8.3")?,
        }]
    );

    Ok(())
}

#[test]
fn php_shim_forwards_help_and_version_flags() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.4")?;
    }
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let outputs = [
        run_pv(&["shim:php", "--help"], &environment)?,
        run_pv(&["shim:php", "-h"], &environment)?,
        run_pv(&["shim:php", "--version"], &environment)?,
        run_pv(&["shim:php", "-V"], &environment)?,
    ];
    let exec_calls = environment.exec_calls();
    let env = php_exec_env(&home, "8.4")?;

    assert!(
        outputs
            .iter()
            .all(|output| output.exit_code == ExitCode::SUCCESS)
    );
    assert!(outputs.iter().all(|output| output.stdout.is_empty()));
    assert!(outputs.iter().all(|output| output.stderr.is_empty()));
    assert_eq!(
        exec_calls,
        ["--help", "-h", "--version", "-V"]
            .into_iter()
            .map(|arg| ExecCall {
                program: release.join("bin/php").as_std_path().to_path_buf(),
                args: vec![arg.to_string()],
                env: env.clone(),
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((outputs, exec_calls));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_shim_uses_cached_manifest_default_without_network() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    cache_manifest(&home, &php_pair_manifest("8.4", &artifacts))?;
    let release = record_installed_php(&home, "8.4", "8.4.8-pv1")?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["shim:php", "--ini"], &environment)?;
    let exec_calls = environment.exec_calls();

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert_eq!(
        exec_calls,
        vec![ExecCall {
            program: release.join("bin/php").as_std_path().to_path_buf(),
            args: vec!["--ini".to_string()],
            env: php_exec_env(&home, "8.4")?,
        }]
    );
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((output, exec_calls));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_use_updates_project_config_state_and_reports_missing_daemon() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(
        &project.join("pv.yml"),
        "root: .\nhooks:\n  prepare:\n    - cp template.env .env\n  setup:\n    - composer install\n    - pnpm build\n",
    )?;
    let project_record = register_project(&home, &project, "acme.test")?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &project_record.path,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );

    let output = run_pv(&["php:use", "8.4"], &environment)?;
    let config_file = ProjectConfigFile::read_from_root(&project)?;
    let database = Database::open(&pv_paths(&home))?;
    let project_after = database
        .project_by_id(&project_record.id)?
        .ok_or_else(|| anyhow::anyhow!("missing linked project"))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_eq!(
        config_file
            .config
            .php
            .as_ref()
            .and_then(|php| php.version_selector()),
        Some("8.4")
    );
    assert_eq!(project_after.desired_php_track.as_deref(), Some("8.4"));
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            config_file.config,
            project_snapshot(&project_after, tempdir.path())?,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        Ok(())
    })?;

    environment.terminal_width.set(Some(120));
    let terminal = run_pv(&["php:use", "8.4", "--no-color"], &environment)?;
    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    with_tempdir_filters(tempdir.path(), || {
        assert_snapshot!("php_use_project_on_a_terminal", terminal.stdout);
        Ok(())
    })?;

    Ok(())
}

#[tokio::test]
async fn php_use_refreshes_other_project_cli_overlay_after_track_upgrade() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let root = tempdir.path();
    let home = root.to_path_buf();
    let paths = pv_paths(&home);
    let project = root.join("project");
    let other = root.join("other");
    fs_err::create_dir_all(&project)?;
    fs_err::create_dir_all(&other)?;
    write_fixture(&project.join("pv.yml"), "serve: false\nphp: '8.4'\n")?;
    write_fixture(
        &other.join("pv.yml"),
        "serve: false\nphp:\n  version: '8.4'\n  extensions: [redis]\n",
    )?;
    let project_record =
        register_project_with_mode(&home, &project, "project.test", ProjectMode::ResourceOnly)?;
    register_project_with_mode(&home, &other, "other.test", ProjectMode::ResourceOnly)?;

    let target = TargetPlatform::current()?;
    let old = php_pair_artifacts_for_platform("8.4.7-pv1", target);
    let new = php_pair_artifacts_for_platform("8.4.8-pv1", target);
    record_installed_php_pair(&home, "8.4", &old)?;
    prepare_existing_php_pair_releases(&home, "8.4", &new)?;
    cache_manifest(&home, &php_pair_manifest("8.4", &old))?;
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

    let host = test_host()?;
    pv_fake::seed_dns_port(&paths)?;
    file_events::wait_for_file_events_before_now().await?;
    let daemon =
        daemon::RunningDaemon::start_without_managed_resource_adapters(paths.clone(), host).await?;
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

        let manifest = php_pair_manifest("8.4", &new);
        let output = tokio::task::spawn_blocking(move || {
            let mut environment = TestEnvironment::new(
                &home,
                &project_record.path,
                ScriptedClient::default().with_text(&manifest),
            );
            environment.target_platform = Some(target);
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
    let shutdown = daemon.shutdown().await;
    let stop_runtimes = async {
        let _lifecycle_lock = RuntimeLifecycleLock::acquire_exclusive(&paths)?;
        daemon::stop_recorded_runtimes(paths).await
    }
    .await;
    let cleanup = shutdown.and(stop_runtimes);
    match (outcome, cleanup) {
        (outcome, Ok(())) => outcome,
        (Ok(()), Err(error)) => Err(error.into()),
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("daemon cleanup also failed: {cleanup:#}")))
        }
    }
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
fn php_use_latest_preserves_alias_in_config_and_records_resolved_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(&project.join("pv.yml"), "root: .\n")?;
    let project_record = register_project(&home, &project, "acme.test")?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &project_record.path,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );

    let output = run_pv(&["php:use", "latest"], &environment)?;
    let config_file = ProjectConfigFile::read_from_root(&project)?;
    let config_after = fs_err::read_to_string(project.join("pv.yml"))?;
    let database = Database::open(&pv_paths(&home))?;
    let project_after = database
        .project_by_id(&project_record.id)?
        .ok_or_else(|| anyhow::anyhow!("missing linked project"))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_eq!(
        config_file
            .config
            .php
            .as_ref()
            .and_then(|php| php.version_selector()),
        Some("latest")
    );
    assert_eq!(project_after.desired_php_track.as_deref(), Some("8.4"));
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            config_after,
            config_file.config,
            project_snapshot(&project_after, tempdir.path())?,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_use_global_records_default_and_reports_missing_daemon() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );

    let output = run_pv(&["php:use", "8.4", "--global"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let default_track = database.global_php_default_track()?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_eq!(default_track.as_deref(), Some("8.4"));
    assert_debug_snapshot!((
        output,
        default_track,
        resource_record_snapshots(&records, tempdir.path())?,
        environment.text_request_count(),
        environment.byte_request_count(),
    ));

    environment.terminal_width.set(Some(120));
    let terminal = run_pv(&["php:use", "8.4", "--global", "--no-color"], &environment)?;
    assert_eq!(terminal.exit_code, ExitCode::SUCCESS);
    with_tempdir_filters(tempdir.path(), || {
        assert_snapshot!("php_use_global_on_a_terminal", terminal.stdout);
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_use_global_install_failure_leaves_default_and_state_unchanged() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let existing_artifacts = php_pair_artifacts("8.3.24-pv1");
    let target_artifacts = php_pair_artifacts("8.4.8-pv1");
    record_installed_php_pair(&home, "8.3", &existing_artifacts)?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.3")?;
    }
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &target_artifacts)),
    );

    let output = run_pv(&["php:use", "8.4", "--global"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let default_track = database.global_php_default_track()?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert_eq!(default_track.as_deref(), Some("8.3"));
    assert_eq!(environment.text_request_count(), 1);
    assert_eq!(environment.byte_request_count(), 2);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            default_track,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_use_install_failure_leaves_project_config_and_state_unchanged() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    let original_config = "php: '8.3'\nroot: .\n";
    write_fixture(&project.join("pv.yml"), original_config)?;
    let project_record = register_project(&home, &project, "acme.test")?;
    select_project_php_track(&home, &project_record, "8.3")?;
    let environment = TestEnvironment::new(&home, &project_record.path, ScriptedClient::default());

    let output = run_pv(&["php:use", "8.4"], &environment)?;
    let config_after = fs_err::read_to_string(project.join("pv.yml"))?;
    let database = Database::open(&pv_paths(&home))?;
    let project_after = database
        .project_by_id(&project_record.id)?
        .ok_or_else(|| anyhow::anyhow!("missing linked project"))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert_eq!(config_after, original_config);
    assert_eq!(project_after.desired_php_track.as_deref(), Some("8.3"));
    assert!(records.is_empty());
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            config_after,
            project_snapshot(&project_after, tempdir.path())?,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_use_config_conflict_leaves_project_config_and_state_unchanged() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    let preferred_config = "php: '8.3'\nroot: .\n";
    let alternate_config = "php: '8.2'\n";
    write_fixture(&project.join("pv.yml"), preferred_config)?;
    let project_record = register_project(&home, &project, "acme.test")?;
    select_project_php_track(&home, &project_record, "8.3")?;
    write_fixture(&project.join("pv.yaml"), alternate_config)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &project_record.path,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );

    let output = run_pv(&["php:use", "8.4"], &environment)?;
    let preferred_after = fs_err::read_to_string(project.join("pv.yml"))?;
    let alternate_after = fs_err::read_to_string(project.join("pv.yaml"))?;
    let database = Database::open(&pv_paths(&home))?;
    let project_after = database
        .project_by_id(&project_record.id)?
        .ok_or_else(|| anyhow::anyhow!("missing linked project"))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert_eq!(preferred_after, preferred_config);
    assert_eq!(alternate_after, alternate_config);
    assert_eq!(project_after.desired_php_track.as_deref(), Some("8.3"));
    assert!(records.is_empty());
    assert_eq!(environment.text_request_count(), 0);
    assert_eq!(environment.byte_request_count(), 0);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            output,
            preferred_after,
            alternate_after,
            project_snapshot(&project_after, tempdir.path())?,
            resource_record_snapshots(&records, tempdir.path())?,
            environment.text_request_count(),
            environment.byte_request_count(),
        ));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_install_uses_manifest_default_and_installs_pair_without_network() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );

    let output = run_pv(&["php:install"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_debug_snapshot!((
        output,
        resource_record_snapshots(&records, tempdir.path())?,
        environment.text_request_count(),
        environment.byte_request_count(),
    ));

    Ok(())
}

#[test]
fn php_install_warns_when_newest_artifact_is_revoked() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let fallback_artifacts = php_pair_artifacts("8.4.8-pv1");
    let revoked_artifacts = PhpPairArtifacts {
        php: revoked_artifact(
            runtime_fixture_artifact("php", "8.4.9-pv1", "bin/php", TargetPlatform::DarwinArm64),
            "failed smoke test",
        ),
        frankenphp: revoked_artifact(
            runtime_fixture_artifact(
                "frankenphp",
                "8.4.9-pv1",
                "bin/frankenphp",
                TargetPlatform::DarwinArm64,
            ),
            "failed smoke test",
        ),
    };
    let manifest = manifest_with_resources(&[
        manifest_resource(
            "php",
            "8.4",
            vec![manifest_track(
                "8.4",
                &[&fallback_artifacts.php, &revoked_artifacts.php],
            )],
        ),
        manifest_resource(
            "frankenphp",
            "8.4",
            vec![manifest_track(
                "8.4",
                &[
                    &fallback_artifacts.frankenphp,
                    &revoked_artifacts.frankenphp,
                ],
            )],
        ),
    ]);
    prepare_existing_php_pair_releases(&home, "8.4", &fallback_artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default()
            .with_text(&manifest)
            .with_text(&manifest),
    );

    let output = run_pv(&["php:install", "8.4"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_eq!(environment.byte_request_count(), 0);
    assert_debug_snapshot!((
        output,
        resource_record_snapshots(&records, tempdir.path())?,
        environment.text_request_count(),
        environment.byte_request_count(),
    ));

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

#[test]
fn php_update_reports_missing_daemon_after_resource_update() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let old_artifacts = php_pair_artifacts("8.4.7-pv1");
    let new_artifacts = php_pair_artifacts("8.4.8-pv1");
    record_installed_php_pair(&home, "8.4", &old_artifacts)?;
    prepare_existing_php_pair_releases(&home, "8.4", &new_artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &new_artifacts)),
    );

    let output = run_pv(&["php:update"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(!output.stderr.contains("error:"));
    assert_debug_snapshot!((
        output,
        resource_record_snapshots(&records, tempdir.path())?,
        environment.text_request_count(),
        environment.byte_request_count(),
    ));

    Ok(())
}

#[test]
fn php_uninstall_refuses_project_selected_track_without_force() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &project,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );
    let install = run_pv(&["php:install", "8.4"], &environment)?;
    let project_record = register_project(&home, &project, "acme.test")?;
    select_project_php_track(&home, &project_record, "8.4")?;

    let uninstall = run_pv(&["php:uninstall", "8.4"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(install.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::FAILURE);
    assert!(uninstall.stdout.is_empty());
    assert!(
        records
            .iter()
            .all(|record| record.desired_state == ManagedResourceDesiredState::Installed)
    );
    assert_debug_snapshot!((
        uninstall,
        resource_record_snapshots(&records, tempdir.path())?,
    ));

    Ok(())
}

#[test]
fn php_uninstall_refuses_global_default_track_without_force() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &current_dir,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );
    let install = run_pv(&["php:install", "8.4"], &environment)?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.4")?;
    }

    let uninstall = run_pv(&["php:uninstall", "8.4"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(install.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::FAILURE);
    assert!(uninstall.stdout.is_empty());
    assert!(
        records
            .iter()
            .all(|record| record.desired_state == ManagedResourceDesiredState::Installed)
    );
    assert_debug_snapshot!((
        uninstall,
        resource_record_snapshots(&records, tempdir.path())?,
    ));

    Ok(())
}

#[test]
fn php_uninstall_refuses_manifest_default_track_inherited_by_project_without_force()
-> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    write_fixture(&project.join("pv.yml"), "root: .\n")?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    cache_manifest(&home, &php_pair_manifest("8.4", &artifacts))?;
    record_installed_php_pair(&home, "8.4", &artifacts)?;
    let _project_record = register_project(&home, &project, "acme.test")?;
    let environment = TestEnvironment::new(&home, &project, ScriptedClient::default());

    let uninstall = run_pv(&["php:uninstall", "8.4"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(uninstall.exit_code, ExitCode::FAILURE);
    assert!(uninstall.stdout.is_empty());
    assert!(
        records
            .iter()
            .all(|record| record.desired_state == ManagedResourceDesiredState::Installed)
    );
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((
            uninstall,
            resource_record_snapshots(&records, tempdir.path())?,
        ));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_uninstall_force_prune_queues_both_removal_intents_for_a_project_track() -> anyhow::Result<()>
{
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("acme");
    fs_err::create_dir_all(&project)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &project,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );
    let install = run_pv(&["php:install", "8.4"], &environment)?;
    let project_record = register_project(&home, &project, "acme.test")?;
    select_project_php_track(&home, &project_record, "8.4")?;

    environment.terminal_width.set(Some(120));
    let uninstall = run_pv(
        &["php:uninstall", "8.4", "--force", "--prune", "--no-color"],
        &environment,
    )?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(install.exit_code, ExitCode::SUCCESS);
    assert_eq!(uninstall.exit_code, ExitCode::SUCCESS);
    assert!(!uninstall.stderr.contains("error:"));
    assert!(records.iter().all(|record| {
        record.desired_state == ManagedResourceDesiredState::Removed
            && record.removal_force
            && record.removal_prune
    }));
    assert_debug_snapshot!((
        uninstall,
        resource_record_snapshots(&records, tempdir.path())?,
    ));

    Ok(())
}

#[test]
fn php_uninstall_prune_refuses_without_terminal() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    record_installed_php_pair(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());

    let output = run_pv(&["php:uninstall", "8.4", "--prune"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::FAILURE);
    assert!(output.stdout.is_empty());
    assert!(records.iter().all(|record| {
        record.desired_state == ManagedResourceDesiredState::Installed
            && !record.removal_prune
            && !record.removal_force
    }));
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!((output, resource_record_snapshots(&records, tempdir.path())?,));
        Ok(())
    })?;

    Ok(())
}

#[test]
fn php_uninstall_prune_defaults_to_no_on_a_terminal() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let current_dir = tempdir.path().join("outside");
    fs_err::create_dir_all(&current_dir)?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    record_installed_php_pair(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(&home, &current_dir, ScriptedClient::default());
    environment.terminal_width.set(Some(100));

    let output = run_pv(&["php:uninstall", "8.4", "--prune"], &environment)?;
    let database = Database::open(&pv_paths(&home))?;
    let records = managed_resource_records(&database)?;

    assert_eq!(output.exit_code, ExitCode::SUCCESS);
    assert!(output.stdout.contains("Prune cancelled."));
    assert!(records.iter().all(|record| {
        record.desired_state == ManagedResourceDesiredState::Installed
            && !record.removal_prune
            && !record.removal_force
    }));

    Ok(())
}

#[test]
fn php_list_marks_global_default_track() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let explicit_project = tempdir.path().join("explicit");
    let default_project = tempdir.path().join("default");
    fs_err::create_dir_all(&explicit_project)?;
    fs_err::create_dir_all(&default_project)?;
    write_fixture(&explicit_project.join("pv.yml"), "root: .\n")?;
    write_fixture(&default_project.join("pv.yml"), "root: .\n")?;
    let artifacts = php_pair_artifacts("8.4.8-pv1");
    prepare_existing_php_pair_releases(&home, "8.4", &artifacts)?;
    let environment = TestEnvironment::new(
        &home,
        &explicit_project,
        ScriptedClient::default().with_text(&php_pair_manifest("8.4", &artifacts)),
    );
    let install = run_pv(&["php:install", "8.4"], &environment)?;
    let explicit_project_record = register_project(&home, &explicit_project, "explicit.test")?;
    let _default_project_record = register_project(&home, &default_project, "default.test")?;
    select_project_php_track(&home, &explicit_project_record, "8.4")?;
    // Without a global default, inherited Projects use the manifest default.
    let inherited = run_pv(&["php:list"], &environment)?;
    {
        let mut database = Database::open(&pv_paths(&home))?;
        database.record_global_php_default_track("8.4")?;
    }

    let list = run_pv(&["php:list"], &environment)?;
    environment.terminal_width.set(Some(200));
    let decorated = run_pv(&["php:list", "--no-color"], &environment)?;

    assert_eq!(install.exit_code, ExitCode::SUCCESS);
    assert_eq!(inherited.exit_code, ExitCode::SUCCESS);
    assert!(inherited.stderr.is_empty());
    assert_eq!(list.exit_code, ExitCode::SUCCESS);
    assert!(list.stderr.is_empty());
    assert_eq!(decorated.exit_code, ExitCode::SUCCESS);
    with_tempdir_filters(tempdir.path(), || {
        assert_debug_snapshot!(
            "php_list_marks_manifest_default_track_for_inherited_projects",
            inherited
        );
        assert_debug_snapshot!(list);
        assert_snapshot!("php_list_on_a_terminal", decorated.stdout);
        Ok(())
    })?;

    Ok(())
}

fn select_project_php_track(
    home: &Utf8Path,
    project: &ProjectRecord,
    track: &str,
) -> anyhow::Result<()> {
    let mut database = Database::open(&pv_paths(home))?;
    database.replace_project_desired_php_track(&project.id, Some(track))?;

    Ok(())
}

fn managed_resource_records(
    database: &Database,
) -> anyhow::Result<Vec<ManagedResourceTrackRecord>> {
    Ok(database
        .managed_resource_tracks()?
        .into_iter()
        .filter(|record| record.resource_name == "php" || record.resource_name == "frankenphp")
        .collect())
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct ProjectSnapshot {
    primary_hostname: String,
    path: String,
    config_path: String,
    desired_php_track: Option<String>,
}

fn project_snapshot(project: &ProjectRecord, root: &Utf8Path) -> anyhow::Result<ProjectSnapshot> {
    Ok(ProjectSnapshot {
        primary_hostname: project
            .primary_hostname
            .clone()
            .ok_or_else(|| anyhow::anyhow!("expected served Project hostname"))?,
        path: normalize_path(&project.path, root),
        config_path: normalize_path(&project.config_path, root),
        desired_php_track: project.desired_php_track.clone(),
    })
}

fn normalize_path(path: &Utf8Path, root: &Utf8Path) -> String {
    let path = path.as_str();
    let root = root.as_str();
    let private_root = format!("/private{root}");

    if let Some(stripped) = path.strip_prefix(root) {
        return stripped.trim_start_matches('/').to_string();
    }
    if let Some(stripped) = path.strip_prefix(&private_root) {
        return stripped.trim_start_matches('/').to_string();
    }

    path.to_string()
}

fn php_pair_manifest(default_track: &str, artifacts: &PhpPairArtifacts) -> String {
    manifest_with_resources(&[
        manifest_resource(
            "php",
            default_track,
            vec![manifest_track(default_track, &[&artifacts.php])],
        ),
        manifest_resource(
            "frankenphp",
            default_track,
            vec![manifest_track(default_track, &[&artifacts.frankenphp])],
        ),
    ])
}

fn cache_manifest(home: &Utf8Path, manifest: &str) -> anyhow::Result<()> {
    let paths = pv_paths(home);
    write_fixture(&paths.downloads().join("manifest.json"), manifest)
}
