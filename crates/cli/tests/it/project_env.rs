use crate::support::{TestEnvironment, register_project, run_pv, tempdir_settings};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use pv_fake::{acme_project, write_fixture};
use state::testing::env_context;
use state::{Database, ProjectRecord, PvPaths, ResourceTrack};

#[test]
fn project_env_renders_current_project_values_to_stdout() -> anyhow::Result<()> {
    let (tempdir, paths, project) = acme_project(
        r#"env:
  APP_URL: "${url}"
  APP_ENV: local
  VITE_DEV_SERVER_KEY: "${tls.key}"
  VITE_DEV_SERVER_CERT: "${tls.cert}"
  PV_TLS_CA: "${tls.ca}"
"#,
    )?;
    fs_err::create_dir_all(project.join("nested"))?;
    let project_record = register_project(paths.home(), &project, Some("acme.test"))?;
    let environment = TestEnvironment::new(paths.home(), &project_record.path.join("nested"));

    let output = run_pv(&["project:env"], &environment)?;

    let mut settings = tempdir_settings(tempdir.path());
    settings.add_filter(project_record.id.as_str(), "<project-id>");
    settings.bind(|| {
        assert_debug_snapshot!(output);
    });

    Ok(())
}

#[test]
fn project_env_resolves_hostname_and_resource_values() -> anyhow::Result<()> {
    let (_tempdir, paths, project) = acme_project(
        r#"env:
  APP_URL: "${url}"
mysql:
  version: "8.0"
  env:
    DB_HOST: "${host}"
    DB_PORT: "${port}"
    RESOURCE_URL: "${url}"
  allocations:
    app:
      env:
        DATABASE_URL: "${url}"
        DB_DATABASE: "${database}"
"#,
    )?;
    let project_record = register_project(paths.home(), &project, Some("acme.test"))?;
    record_mysql_context(paths.home(), &project_record)?;
    let environment = TestEnvironment::new(paths.home(), &project);

    let output = run_pv(&["project:env", "acme.test"], &environment)?;
    let json = run_pv(&["project:env", "--json", "acme.test"], &environment)?;

    assert_debug_snapshot!((output, json));

    Ok(())
}

#[test]
fn project_env_resolves_resource_only_slug_and_reads_configured_env_file() -> anyhow::Result<()> {
    let tempdir = tempdir()?;
    let home = tempdir.path().join("home");
    let project = tempdir.path().join("Resource Project");
    fs_err::create_dir_all(project.join("config"))?;
    fs_err::write(
        project.join("pv.yml"),
        r#"serve: false
env_file: config/development.env
env:
  APP_NAME: resource-project
  APP_URL: "${url}"
"#,
    )?;
    let env_path = project.join("config/development.env");
    let env_before = "USER_VALUE=kept\n";
    fs_err::write(&env_path, env_before)?;
    register_project(&home, &project, None)?;
    let environment = TestEnvironment::new(&home, &project);

    let output = run_pv(&["project:env", "resource-project"], &environment)?;

    assert_eq!(fs_err::read_to_string(&env_path)?, env_before);
    assert_debug_snapshot!((output, env_before));

    Ok(())
}

#[test]
fn project_env_rejects_bare_slug_hostname_ambiguity() -> anyhow::Result<()> {
    let (tempdir, paths, resource_only) =
        acme_project("serve: false\nenv:\n  PROJECT_KIND: resource\n")?;
    let served = tempdir.path().join("web");
    let outside = tempdir.path().join("outside");
    fs_err::create_dir_all(&outside)?;
    write_fixture(&served.join("pv.yml"), "env:\n  PROJECT_KIND: served\n")?;
    register_project(paths.home(), &resource_only, None)?;
    register_project(paths.home(), &served, Some("acme.test"))?;
    let environment = TestEnvironment::new(paths.home(), &outside);

    let ambiguous = run_pv(&["project:env", "acme"], &environment)?;
    let explicit_hostname = run_pv(&["project:env", "acme.test"], &environment)?;

    assert_debug_snapshot!((ambiguous, explicit_hostname));

    Ok(())
}

#[test]
fn project_env_previews_without_writing_files_or_starting_jobs() -> anyhow::Result<()> {
    let mapping = "env:\n  APP_URL: \"${url}\"\n";
    let (_tempdir, paths, project) = acme_project(mapping)?;
    let linked = register_project(paths.home(), &project, Some("acme.test"))?;
    let environment = TestEnvironment::new(paths.home(), &linked.path);
    let env_path = project.join(".env");
    let mut previews = Vec::new();

    for (case, config, contents) in [
        ("no mappings", "php: 8.4\n", None),
        (
            "conflict",
            mapping,
            Some("APP_URL=https://user.test\nOTHER=value\n"),
        ),
        (
            "malformed block",
            mapping,
            Some("# >>> PV MANAGED\nAPP_URL=old\n"),
        ),
        ("invalid config", "unexpected: true\n", None),
    ] {
        fs_err::write(&linked.config_path, config)?;
        match contents {
            Some(contents) => fs_err::write(&env_path, contents)?,
            None => state::fs::remove_file_if_exists(&env_path)?,
        }
        let preview = |args: &[&str]| -> anyhow::Result<_> {
            let output = run_pv(args, &environment)?;
            assert_eq!(
                state::fs::read_optional_to_string(&env_path)?.as_deref(),
                contents,
                "{case}"
            );
            assert_eq!(
                fs_err::read_to_string(&linked.config_path)?,
                config,
                "{case}"
            );
            assert!(Database::open(&paths)?.recent_jobs()?.is_empty(), "{case}");
            Ok(output)
        };
        let text = preview(&["project:env"])?;
        let json = preview(&["project:env", "--json"])?;
        assert_eq!(text.exit_code, json.exit_code, "{case}");
        assert_eq!(text.stderr, json.stderr, "{case}");
        previews.push((case, text.exit_code, text.stdout, json.stdout, text.stderr));
    }
    assert_debug_snapshot!(previews);
    Ok(())
}

fn record_mysql_context(home: &Utf8Path, project: &ProjectRecord) -> anyhow::Result<()> {
    let mut database = Database::open(&PvPaths::for_home(home))?;
    database
        .replace_project_managed_resources(&project.id, &[ResourceTrack::new("mysql", "8.0")])?;
    database.record_managed_resource_track_env_context(
        "mysql",
        "8.0",
        &env_context(&[
            ("host", "127.0.0.1"),
            ("password", "root-secret"),
            ("port", "3306"),
            ("url", "mysql://root:root-secret@127.0.0.1:3306"),
            ("username", "root"),
        ]),
    )?;
    database.replace_project_resource_allocations(
        &project.id,
        "mysql",
        "8.0",
        &[("app", "acme_test_app")],
    )?;
    database.mark_resource_allocation_ready(
        &database.resource_allocation(&project.id, "mysql", "app", None)?,
        &env_context(&[
            ("database", "acme_test_app"),
            ("password", "app-secret"),
            ("url", "mysql://app:app-secret@127.0.0.1:3306/acme_test_app"),
            ("username", "app"),
        ]),
    )?;

    Ok(())
}
