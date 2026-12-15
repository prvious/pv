use super::project_env::{mysql, project_context};
use anyhow::Result;
use camino_tempfile::tempdir;
use config::{
    ConfigError, ProjectInitResourceName, ProjectInitSelection, default_project_init_selection,
    detect_project_init, render_project_env, render_project_init_config,
    validate_project_env_shape,
};
use insta::{assert_debug_snapshot, assert_snapshot};

#[test]
fn project_init_selects_a_database_only_from_a_named_connection() -> Result<()> {
    let tempdir = tempdir()?;
    let mut detections = Vec::new();

    for (case, env_example) in [
        (
            "ambiguous",
            "DB_HOST=127.0.0.1\nPOSTGRES_HOST=127.0.0.1\nREDIS_HOST=127.0.0.1\n",
        ),
        ("postgres", "DB_CONNECTION=postgres\n"),
        ("pgsql", "DB_CONNECTION=pgsql\n"),
    ] {
        let project = tempdir.path().join(case);
        fs_err::create_dir_all(&project)?;
        fs_err::write(project.join(".env.example"), env_example)?;

        let detection = detect_project_init(&project)?;
        let database = |name| {
            detection
                .resources
                .get(&name)
                .map(|resource| (resource.selected, resource.reason.clone()))
        };
        detections.push((
            case,
            database(ProjectInitResourceName::Mysql),
            database(ProjectInitResourceName::Postgres),
        ));
    }

    assert_debug_snapshot!(detections);

    Ok(())
}

#[test]
fn project_init_maps_only_clear_composer_php_constraints() -> Result<()> {
    for (constraint, expected) in [
        ("8.3", "8.3"),
        ("^8.4", "8.4"),
        ("~8.5.1", "8.5"),
        ("8.4.*", "8.4"),
        (">=8.2", "latest"),
        ("^8.3 || ^8.4", "latest"),
        ("^8.2", "latest"),
    ] {
        let project = tempdir()?;
        fs_err::write(
            project.path().join("composer.json"),
            format!(r#"{{"require":{{"php":"{constraint}"}}}}"#),
        )?;
        let detection = detect_project_init(project.path())?;
        assert_eq!(detection.suggested_php, expected, "{constraint}");
    }

    Ok(())
}

#[test]
fn project_init_generates_resource_defaults_with_prefixed_secondary_allocations() -> Result<()> {
    type Selections<'a> = &'a [(ProjectInitResourceName, &'a [&'a str])];
    let cases: [(&str, Option<&str>, Selections<'_>); 3] = [
        (
            "project_init_generates_resource_defaults_with_prefixed_secondary_allocations",
            None,
            &[
                (ProjectInitResourceName::Mysql, &["app", "analytics"]),
                (ProjectInitResourceName::Postgres, &["app"]),
                (ProjectInitResourceName::Redis, &["cache", "sessions"]),
                (ProjectInitResourceName::Mailpit, &[]),
                (ProjectInitResourceName::Rustfs, &["uploads", "backups"]),
            ],
        ),
        (
            "project_init_avoids_collisions_across_the_final_sql_allocation_set",
            Some("mysql:\n  version: \"8.4\"\n  allocations:\n    reporting: {}\n"),
            &[
                (ProjectInitResourceName::Mysql, &["reporting", "analytics"]),
                (ProjectInitResourceName::Postgres, &["app", "warehouse"]),
            ],
        ),
        (
            "project_init_keeps_rustfs_connection_keys_unprefixed_beside_an_inherited_region",
            Some("env:\n  AWS_DEFAULT_REGION: eu-west-1\n"),
            &[(ProjectInitResourceName::Rustfs, &["uploads"])],
        ),
    ];

    for (name, existing_config, selections) in cases {
        let tempdir = tempdir()?;
        let project = tempdir.path();
        if let Some(existing_config) = existing_config {
            fs_err::write(project.join("pv.yml"), existing_config)?;
        }

        let detection = detect_project_init(project)?;
        let mut selection = default_project_init_selection(&detection);
        for (resource, allocations) in selections {
            select_resource(&mut selection, *resource, allocations);
        }
        let config = render_project_init_config(&detection, &selection)?;
        validate_project_env_shape(&config)?;

        assert_snapshot!(name, yaml_serde::to_string(&config)?);
    }

    Ok(())
}

#[test]
fn project_init_preserves_existing_config_values_when_merging_defaults() -> Result<()> {
    let tempdir = tempdir()?;
    let project = tempdir.path();
    fs_err::create_dir(project.join("web"))?;
    fs_err::write(
        project.join("pv.yml"),
        r#"php:
  version: "8.3"
  extensions:
    - intl
root: web
env:
  APP_URL: "https://custom.test"
  CUSTOM_VALUE: preserved
mysql:
  version: "8.4"
  env:
    DB_HOST: custom-host
  allocations:
    app:
      env:
        DB_DATABASE: custom_database
redis:
  version: "7.4"
  env:
    CUSTOM_REDIS: preserved
"#,
    )?;
    fs_err::write(
        project.join(".env.example"),
        "APP_URL=http://localhost\nDB_CONNECTION=mysql\nMAIL_HOST=127.0.0.1\n",
    )?;
    fs_err::write(
        project.join("package.json"),
        r#"{"devDependencies":{"vite":"^7.0.0"}}"#,
    )?;

    let detection = detect_project_init(project)?;
    let selection = default_project_init_selection(&detection);
    let config = render_project_init_config(&detection, &selection)?;

    assert_snapshot!(yaml_serde::to_string(&config)?);

    Ok(())
}

#[test]
fn project_init_preserves_proxy_configs_without_adding_serving_defaults() -> Result<()> {
    let tempdir = tempdir()?;
    for (case, original) in [
        ("dormant", "serve: false\nproxy: 3000\n"),
        (
            "dormant with PHP settings",
            "serve: false\nproxy: 3000\nphp:\n  extensions: [intl]\nroot: web\n",
        ),
        (
            "active with explicit TLS",
            "proxy: 3000\nenv:\n  VITE_DEV_SERVER_CERT: ${tls.cert}\n",
        ),
    ] {
        let project = tempdir.path().join(case);
        fs_err::create_dir_all(project.join("public"))?;
        fs_err::write(project.join("pv.yml"), original)?;
        fs_err::write(
            project.join("package.json"),
            r#"{"devDependencies":{"vite":"^7.0.0"}}"#,
        )?;

        let detection = detect_project_init(&project)?;
        let selection = default_project_init_selection(&detection);
        let config = render_project_init_config(&detection, &selection)?;

        assert_eq!(config, detection.config_file.config, "{case}");
    }

    Ok(())
}

#[test]
fn project_init_generated_defaults_preserve_effective_ancestor_env_values() -> Result<()> {
    let tempdir = tempdir()?;
    let project = tempdir.path();
    fs_err::write(
        project.join("pv.yml"),
        r#"env:
  DB_CONNECTION: custom-root
mysql:
  version: "8.4"
  env:
    DB_HOST: custom-host
    DB_PORT: custom-port
  allocations:
    app: {}
"#,
    )?;

    let detection = detect_project_init(project)?;
    let mut selection = default_project_init_selection(&detection);
    select_resource(&mut selection, ProjectInitResourceName::Mysql, &["app"]);
    let config = render_project_init_config(&detection, &selection)?;
    validate_project_env_shape(&config)?;

    let app_env = &config.resources["mysql"].allocations["app"].env;
    let context = project_context([("mysql", mysql())]);
    let rendered = render_project_env(&config, &context)?;
    for (key, expected) in [
        ("DB_CONNECTION", "custom-root"),
        ("DB_HOST", "custom-host"),
        ("DB_PORT", "custom-port"),
    ] {
        assert!(!app_env.contains_key(key), "{key}");
        assert_eq!(rendered.values[key], expected, "{key}");
    }

    Ok(())
}

#[test]
fn project_init_returns_typed_error_for_invalid_json() -> Result<()> {
    let tempdir = tempdir()?;
    let project = tempdir.path();
    fs_err::write(project.join("composer.json"), "{invalid")?;

    let result = detect_project_init(project);
    let Err(ConfigError::InvalidInitJson { path, reason }) = result else {
        panic!("expected InvalidInitJson, got {result:?}");
    };

    assert_eq!(path.file_name(), Some("composer.json"));
    assert!(path.is_absolute());
    assert!(!reason.is_empty());

    Ok(())
}

fn select_resource(
    selection: &mut ProjectInitSelection,
    name: ProjectInitResourceName,
    allocations: &[&str],
) {
    let resource = selection.resources.get_mut(&name).unwrap();
    resource.selected = true;
    resource.allocations = allocations
        .iter()
        .map(|allocation| (*allocation).to_string())
        .collect();
}
