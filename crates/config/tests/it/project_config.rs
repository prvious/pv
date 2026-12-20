use std::io;

use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use config::{
    ConfigError, ProjectConfig, ProjectConfigFile, normalize_primary_hostname,
    resolve_project_env_file_path, write_project_php_track,
};
use insta::{assert_debug_snapshot, assert_snapshot};

#[test]
fn project_config_rejects_invalid_hooks() {
    let mut errors = Vec::new();
    for (source, expected_field) in [
        ("hooks: null", "hooks"),
        ("hooks: []", "hooks"),
        ("hooks: install", "hooks"),
        ("hooks: { prepare: install }", "hooks.prepare"),
        ("hooks: { setup: null }", "hooks.setup"),
        ("hooks: { setup: [1] }", "hooks.setup"),
        ("hooks: { setup: [false] }", "hooks.setup"),
        ("hooks: { setup: [{}] }", "hooks.setup"),
        ("hooks: { prepare: [null] }", "hooks.prepare"),
    ] {
        let error = ProjectConfig::parse(source).unwrap_err();
        assert!(matches!(
            &error,
            ConfigError::InvalidFieldType { field, .. } if field == expected_field
        ));
        errors.push(error.to_string());
    }
    for source in ["hooks: { prepare: [''] }", "hooks: { setup: ['   '] }"] {
        let error = ProjectConfig::parse(source).unwrap_err();
        assert!(matches!(&error, ConfigError::EmptyField { .. }));
        errors.push(error.to_string());
    }
    let error = ProjectConfig::parse("hooks: { ready: [] }").unwrap_err();
    assert!(matches!(&error, ConfigError::UnknownHookKey { key } if key == "ready"));
    errors.push(error.to_string());
    assert_debug_snapshot!(errors);
}

#[test]
fn project_config_writer_preserves_hooks_when_updating_php() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path();
    let source = r#"
php: 8.3
hooks:
  prepare:
    - cp "$PV_SOURCE_PATH/auth.json" auth.json
  setup:
    - composer install
    - pnpm build
"#;
    fs_err::write(project.join("pv.yml"), source)?;
    let original = ProjectConfig::parse(source)?;
    let updated = write_project_php_track(project, "8.4")?;
    let reloaded = ProjectConfigFile::read_from_root(project)?;
    assert_eq!(updated.config.hooks, original.hooks);
    assert_eq!(reloaded.config, updated.config);
    assert_snapshot!(fs_err::read_to_string(project.join("pv.yml"))?);
    Ok(())
}

#[test]
fn project_config_rejects_invalid_shapes() -> Result<()> {
    let rejected = [
        "serve: disabled\n",
        "env_file: false\n",
        "env_file: /tmp/acme.env\n",
        "env_file: config/../../acme.env\n",
        "serve: false\nroot: /tmp/public\n",
        "serve: false\nroot: public/../../outside\n",
        "root: ../outside\n",
        "root: true\n",
        "php: false\n",
        "php: ../8.4\n",
        "php:\n  extensions: redis\n",
        "php:\n  extensions: null\n",
        "php:\n  extensions:\n",
        "php:\n  extensions:\n    - true\n",
        "mysql:\n  version: true\n",
        "mysql:\n  version: ../8.4\n",
        "postgres:\n  version: \"16\"\npg:\n  version: latest\n",
    ]
    .map(|yaml| (yaml, ProjectConfig::parse(yaml).unwrap_err().to_string()));
    assert_debug_snapshot!(rejected);

    // Values close to the rejected shapes that still parse.
    let config = ProjectConfig::parse("env:\n  FEATURE_ENABLED: true\n")?;
    assert_eq!(config.env["FEATURE_ENABLED"], "true");
    let php = ProjectConfig::parse("php: latest\n")?.php.unwrap();
    assert_eq!(php.version_selector(), Some("latest"));
    let mysql = ProjectConfig::parse("mysql:\n  version: 8.4\n")?;
    assert_eq!(mysql.resources["mysql"].track.as_deref(), Some("8.4"));

    Ok(())
}

#[test]
fn project_config_validates_proxy_port_and_serving_settings() -> Result<()> {
    for source in [
        "proxy: 0",
        "proxy: -1",
        "proxy: 65536",
        "proxy: 3000.0",
        "proxy: '3000'",
        "proxy: true",
    ] {
        assert!(
            matches!(
                ProjectConfig::parse(source),
                Err(ConfigError::InvalidProxyPort)
            ),
            "{source}"
        );
    }
    for field in ["php", "root"] {
        let source = format!("proxy: 3000\n{field}: 'public'\n");
        assert!(matches!(
            ProjectConfig::parse(&source),
            Err(ConfigError::ConflictingProxySetting { field: actual }) if actual == field
        ));
    }
    let config = ProjectConfig::parse("proxy: 65535")?;
    assert_eq!(config.active_proxy_port(), Some(65535));
    assert!(!config.serves_php());
    let config = ProjectConfig::parse("serve: false\nproxy: 1\nroot: public")?;
    assert_eq!(config.proxy_port, Some(1));
    assert_eq!(config.active_proxy_port(), None);

    Ok(())
}

#[test]
fn project_config_accepts_registered_resource_aliases() -> Result<()> {
    let config = ProjectConfig::parse(
        r#"
pg:
  version: latest
mail:
  env:
    MAIL_HOST: "${smtp_host}"
s3:
  allocations:
    app:
      env:
        S3_BUCKET: "${bucket}"
"#,
    )?;

    assert_debug_snapshot!(config.resources);

    Ok(())
}

#[test]
fn project_config_checks_env_placeholders_and_their_scope() -> Result<()> {
    let rejected = [
        "env:\n  APP_URL: \"${missing_value}\"\n",
        "env:\n  APP_URL: \"${ProjectUrl}\"\n",
        "env:\n  TLS_PATH: \"${tls_ca}\"\n",
        "env:\n  TLS_PATH: \"${tls_cert}\"\n",
        "env:\n  TLS_PATH: \"${tls_key}\"\n",
        "env:\n  TLS_PATH: \"${tls.other}\"\n",
        "env:\n  DB_DATABASE: \"${database}\"\n",
        "mysql:\n  env:\n    DB_DATABASE: \"${database}\"\n",
        "mysql:\n  env:\n    MAIL_HOST: \"${smtp_host}\"\n",
        "redis:\n  allocations:\n    app:\n      env:\n        S3_BUCKET: \"${bucket}\"\n",
        "mailpit:\n  env:\n    MAIL_URL: \"${url}\"\n",
        "mysql:\n  allocations:\n    app:\n      env:\n        DATABASE_URL: \"${database_url}\"\n",
        "env:\n  VALUE: \"ç$\"\n",
        "env:\n  VALUE: \"ç${url\"\n",
        "env:\n  VALUE: \"${}\"\n",
    ]
    .map(|yaml| (yaml, ProjectConfig::parse(yaml).unwrap_err().to_string()));
    assert_debug_snapshot!(rejected);

    for accepted in [
        "env:\n  APP_URL: \"$${missing_value}\"\n",
        "env:\n  APP_URL: \"${url}\"\n",
        "env:\n  VITE_DEV_SERVER_KEY: \"${tls.key}\"\n  VITE_DEV_SERVER_CERT: \"${tls.cert}\"\n  PV_TLS_CA: \"${tls.ca}\"\n",
        "mysql:\n  env:\n    APP_URL: \"${url}\"\n",
        "mysql:\n  env:\n    DB_HOST: \"${host}\"\n",
        "mysql:\n  allocations:\n    app:\n      env:\n        APP_URL: \"${url}\"\n",
        "mysql:\n  allocations:\n    app:\n      env:\n        DB_HOST: \"${host}\"\n        DB_DATABASE: \"${database}\"\n        DB_USERNAME: \"${username}\"\n        DB_PASSWORD: \"${password}\"\n        DB_PORT: \"${port}\"\n",
        "rustfs:\n  env:\n    PUBLIC_URL: \"${url}\"\n",
        "rustfs:\n  env:\n    AWS_ENDPOINT: \"${endpoint}\"\n    AWS_URL: \"${url}\"\n",
    ] {
        assert!(ProjectConfig::parse(accepted).is_ok(), "{accepted}");
    }

    Ok(())
}

#[test]
fn project_config_rejects_unsupported_and_colliding_allocations() {
    assert!(matches!(
        ProjectConfig::parse("mailpit:\n  allocations:\n    inbox: {}\n"),
        Err(ConfigError::UnsupportedResourceAllocations { resource }) if resource == "mailpit"
    ));
    for (resource, first, second) in [
        ("mysql", "app-db", "app_db"),
        ("rustfs", "media_bucket", "media-bucket"),
    ] {
        let yaml = format!("{resource}:\n  allocations:\n    {first}: {{}}\n    {second}: {{}}\n");
        assert!(matches!(
            ProjectConfig::parse(&yaml),
            Err(ConfigError::DuplicateNormalizedAllocation { resource: actual, normalized, .. })
                if actual == resource && normalized == second
        ));
    }
}

#[test]
fn project_config_rejects_helper_keys_unknown_keys_and_invalid_hostnames() {
    for (yaml, expected) in [
        (
            "defaults: &database\n  version: 16\npostgres:\n  <<: *database\n",
            "defaults",
        ),
        ("php: 8.4\nunexpected: true\n", "unexpected"),
        ("hostnames:\n  - api.acme.test\n", "hostnames"),
    ] {
        assert!(matches!(ProjectConfig::parse(yaml),
            Err(ConfigError::UnknownTopLevelKey { key }) if key == expected));
    }
    let long_label = format!("{}.test", "a".repeat(64));
    for name in ["api.example.com", &long_label, "*.acme.test"] {
        assert!(matches!(normalize_primary_hostname(name),
            Err(ConfigError::InvalidHostname { hostname, .. }) if hostname == name));
    }
}

#[test]
fn project_config_writer_updates_php_in_discovered_file() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path();
    fs_err::create_dir(project.join("public"))?;
    fs_err::write(
        project.join("pv.yml"),
        r#"
php:
  version: 8.2
  extensions:
    - redis
    - xdebug
root: public
serve: false
env_file: .env.local
hooks:
  setup:
    - php artisan migrate
env:
  APP_URL: "${url}"
mysql:
  version: 8.0
  env:
    DB_HOST: "${host}"
  allocations:
    app-db:
      env:
        DB_DATABASE: "${database}"
postgresql:
  version: latest
"#,
    )?;

    let updated = write_project_php_track(project, "8.4")?;
    let reloaded = ProjectConfigFile::read_from_root(project)?;

    // Updating the track keeps extensions, controls, hooks and resources.
    assert_eq!(reloaded.config, updated.config);
    assert_debug_snapshot!((updated.path.file_name(), updated.exists, updated.config,));
    assert_snapshot!(fs_err::read_to_string(project.join("pv.yml"))?);

    Ok(())
}

#[test]
fn project_config_validates_env_file_parent_and_symlink_boundaries() -> Result<()> {
    let tempdir = tempdir()?;
    let project = tempdir.path().join("acme");
    fs_err::create_dir(&project)?;
    let project = project.as_path();

    // Resolve a not-yet-created file to the same clean path a writer will use.
    fs_err::write(project.join("pv.yml"), "env_file: ./.env\n")?;
    let file = ProjectConfigFile::read_from_root(project)?;
    let target = resolve_project_env_file_path(project, &file.config)?;
    assert_eq!(target.as_str(), file.project_root()?.join(".env").as_str());

    fs_err::write(project.join("pv.yml"), "env_file: missing/.env\n")?;
    assert!(matches!(
        ProjectConfigFile::read_from_root(project),
        Err(ConfigError::EnvFileParentNotDirectory { env_file })
            if env_file == "missing/.env"
    ));

    let outside_env = tempdir.path().join(".env");
    fs_err::write(&outside_env, "")?;
    fs_err::os::unix::fs::symlink(&outside_env, project.join(".env.link"))?;
    fs_err::write(project.join("pv.yml"), "env_file: .env.link\n")?;
    assert!(matches!(
        ProjectConfigFile::read_from_root(project),
        Err(ConfigError::EnvFileEscapesProject { env_file })
            if env_file == ".env.link"
    ));

    Ok(())
}

#[test]
fn project_config_checks_roots_only_when_serving_and_reports_filesystem_errors() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path();
    fs_err::write(project.join("pv.yml"), "serve: false\nroot: missing\n")?;

    let config_file = ProjectConfigFile::read_from_root(project)?;

    assert!(!config_file.config.serve);
    assert_eq!(
        config_file.config.root.as_deref(),
        Some(Utf8Path::new("missing"))
    );

    fs_err::write(project.join("pv.yml"), "root: missing\n")?;

    let missing = ProjectConfigFile::read_from_root(project);

    assert!(matches!(
        missing,
        Err(ConfigError::RootNotDirectory { root })
            if root.as_str() == "missing"
    ));

    fs_err::write(project.join("not-a-directory"), "")?;
    fs_err::write(project.join("pv.yml"), "root: not-a-directory/public\n")?;
    let filesystem_error = ProjectConfigFile::read_from_root(project);

    assert!(matches!(
        filesystem_error,
        Err(ConfigError::Filesystem { source, .. })
            if source.kind() == io::ErrorKind::NotADirectory
    ));

    Ok(())
}
