use crate::run_pv_release;
use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use pv_release::recipe::{
    BackingRecipe, BackingRecipeKind, ComposerRecipe, PhpRecipe, backing_recipe_env,
    composer_recipe_env, php_recipe_env,
};
use resources::BUILT_IN_PHP_EXTENSIONS;
use toml::Table;

#[test]
fn built_in_php_extensions_match_the_committed_recipe() -> Result<()> {
    let workspace_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let php = PhpRecipe::load(&workspace_root.join("release/artifacts/recipes/php/tracks.toml"))?;

    // PV accepts these in Project config without a diagnostic, so each build must load them.
    assert_eq!(php.expected_extensions(), BUILT_IN_PHP_EXTENSIONS);
    // PHP builds these three in unconditionally. StaticPHP needs the rest as inputs.
    for &extension in BUILT_IN_PHP_EXTENSIONS {
        if !matches!(extension, "hash" | "json" | "pcre") {
            assert!(
                php.default_extensions()
                    .iter()
                    .any(|input| input == extension),
                "missing StaticPHP build input {extension}"
            );
        }
    }

    Ok(())
}

#[test]
fn backing_recipe_metadata_rejects_invalid_shapes() {
    let redis = |path: &str, original: &str, replacement: &str| {
        let recipe = VALID_REDIS_TOML.replacen(original, replacement, 1);
        BackingRecipe::from_toml(Utf8Path::new(path), BackingRecipeKind::REDIS, &recipe)
            .expect_err(path)
    };
    let mailpit = |path: &str, edit_track: fn(&mut Table)| {
        let mut recipe: Table = toml::from_str(VALID_MAILPIT_TOML).unwrap();
        edit_track(recipe["tracks"][0].as_table_mut().unwrap());
        let recipe = toml::to_string(&recipe).unwrap();
        BackingRecipe::from_toml(Utf8Path::new(path), BackingRecipeKind::MAILPIT, &recipe)
            .expect_err(path)
    };
    let errors = [
        redis("wrong-resource.toml", "\"redis\"", "\"mysql\""),
        redis(
            "missing-platform.toml",
            ", \"darwin-amd64\", \"linux-amd64\", \"linux-arm64\"",
            "",
        ),
        redis(
            "missing-default-track.toml",
            "default_track = \"8.2\"",
            "default_track = \"8.0\"",
        ),
        redis(
            "empty-payload-paths.toml",
            "\"bin/redis-server\", \"bin/redis-cli\"",
            "",
        ),
        redis(
            "unsafe-payload-path.toml",
            "bin/redis-cli",
            "../bin/redis-cli",
        ),
        redis("insecure-source-url.toml", "https:", "http:"),
        redis("bad-source-sha256.toml", &"a".repeat(64), "bad"),
        mailpit("missing-platform-source.toml", |track| {
            track["sources"].as_array_mut().unwrap().remove(1);
        }),
        mailpit("duplicate-platform-source.toml", |track| {
            track["sources"][1]["platform"] = "darwin-arm64".into();
        }),
        mailpit("unsupported-platform-source.toml", |track| {
            track["sources"][1]["platform"] = "any".into();
        }),
        mailpit("mixed-common-and-platform-sources.toml", |track| {
            for field in ["source_url", "source_sha256"] {
                track.insert(field.into(), track["sources"][0][field].clone());
            }
        }),
    ];
    assert_debug_snapshot!(errors);
}

#[test]
fn recipe_metadata_rejects_invalid_shapes() {
    let php = |path: &str, original: &str, replacement: &str| {
        let recipe = VALID_PHP_TOML.replacen(original, replacement, 1);
        PhpRecipe::from_toml(Utf8Path::new(path), &recipe).expect_err(path)
    };
    let composer = |path: &str, original: &str, replacement: &str| {
        let recipe = VALID_COMPOSER_TOML.replace(original, replacement);
        ComposerRecipe::from_toml(Utf8Path::new(path), &recipe).expect_err(path)
    };
    let errors = [
        php("duplicate.toml", "name = \"8.3\"", "name = \"8.4\""),
        php("missing-extension.toml", "\"phar\", ", ""),
        composer(
            "bad-composer.toml",
            "564e8ef1c09f08d3e3244b652e61379ee5153a8ea014debce0490ac9f81ec8de",
            "bad",
        ),
        php(
            "extra-license.toml",
            "\"LICENSE\"",
            "\"LICENSE\", \"COPYING\"",
        ),
        composer("alternate-notice.toml", "NOTICE", "THIRD_PARTY_NOTICES"),
        php("invalid-deployment-target.toml", "13.0", "14.0"),
        php("php-version-without-patch.toml", "8.4.20", "8.4"),
        php(
            "unexpected-expected-extension.toml",
            "\"zlib\"",
            "\"zlib\", \"xdebug\"",
        ),
        php(
            "duplicate-default-extension.toml",
            "\"bcmath\"",
            "\"bcmath\", \"bcmath\"",
        ),
        php("invalid-default-extension.toml", "bcmath", "bad-extension"),
        php("overlapping-optional-extension.toml", "redis", "bcmath"),
        php("empty-license-files.toml", "\"LICENSE\"", ""),
        php("unsafe-license-file.toml", "LICENSE", "../LICENSE"),
        php("unsafe-notice-file.toml", "NOTICE", "../NOTICE"),
    ];
    assert_debug_snapshot!(errors);
}

#[test]
fn print_recipe_env_requires_one_recipe() -> Result<()> {
    for recipes in [
        &[][..],
        &["--php", "php", "--composer", "composer"],
        &["--php", "php", "--redis", "redis"],
        &[
            "--redis",
            "redis",
            "--mysql",
            "mysql",
            "--mailpit",
            "mailpit",
        ],
    ] {
        let args = [
            "print-recipe-env",
            "--resource",
            "php",
            "--track",
            "8.4",
            "--platform",
            "darwin-arm64",
        ];
        let output = run_pv_release(args.iter().chain(recipes))?;
        assert_eq!(output.status.code(), Some(1), "{recipes:?}");
        assert_eq!(
            String::from_utf8(output.stderr)?.trim(),
            "Error: print-recipe-env requires exactly one recipe metadata path",
            "{recipes:?}"
        );
    }
    Ok(())
}

#[test]
fn print_recipe_env_php() -> Result<()> {
    let tempdir = tempdir()?;
    let php = tempdir.path().join("tracks.toml");
    fs_err::write(&php, VALID_PHP_TOML)?;

    let env = php_recipe_env(&php, "php", "8.4", "darwin-arm64")?;

    assert!(!env.lines().any(|line| line.starts_with("PV_PHP_SOURCE_")));
    assert_snapshot!(env);
    let env = php_recipe_env(&php, "php", "8.4", "linux-arm64")?;
    assert_snapshot!("print_recipe_env_php_linux", env);
    Ok(())
}

#[test]
fn print_recipe_env_frankenphp() -> Result<()> {
    let tempdir = tempdir()?;
    let php = tempdir.path().join("tracks.toml");
    fs_err::write(&php, VALID_PHP_TOML)?;

    let env = php_recipe_env(&php, "frankenphp", "8.4", "darwin-arm64")?;
    let php_source_env = env
        .lines()
        .filter(|line| line.starts_with("PV_PHP_SOURCE_"))
        .collect::<Vec<_>>();

    assert_eq!(
        php_source_env,
        vec![
            "PV_PHP_SOURCE_URL='https://www.php.net/distributions/php-8.4.20.tar.gz'",
            "PV_PHP_SOURCE_SHA256='a2def5d534d57c6a0236f2265de7537608af871900a4f7955eff463e9e38247d'",
        ]
    );
    assert_snapshot!(env);
    Ok(())
}

#[test]
fn print_backing_recipe_env_mailpit() -> Result<()> {
    let tempdir = tempdir()?;
    let mailpit = tempdir.path().join("recipe.toml");
    fs_err::write(&mailpit, VALID_MAILPIT_TOML)?;

    let env = backing_recipe_env(
        &mailpit,
        BackingRecipeKind::MAILPIT,
        "mailpit",
        "1",
        "darwin-arm64",
    )?;

    assert_snapshot!(env);
    Ok(())
}

#[test]
fn print_composer_recipe_env_quotes_shell_values() -> Result<()> {
    let tempdir = tempdir()?;
    let composer = tempdir.path().join("composer.toml");
    let source_url_with_query = VALID_COMPOSER_TOML.replace(
        "https://getcomposer.org/download/2.11.4/composer.phar",
        "https://getcomposer.org/download/2.11.4/composer.phar?mirror=primary&fallback=1",
    );
    fs_err::write(&composer, &source_url_with_query)?;

    let env = composer_recipe_env(&composer, "composer", "2", "any")?;

    assert_snapshot!(env);
    Ok(())
}

const VALID_PHP_TOML: &str = r#"
[recipe]
resources = ["php", "frankenphp"]
default_track = "8.4"
platforms = ["darwin-arm64", "darwin-amd64", "linux-amd64", "linux-arm64"]
minimum_pv_version = "0.1.0"
pv_build_revision = "pv2"
license_files = ["LICENSE"]
notice_files = ["NOTICE"]

[php]
deployment_target = "13.0"
rar_source_revision = "9c8fcd9ebc9feaf36f945d6d7407fdcd57b7136f"
rar_source_url = "https://github.com/static-php/php-rar/archive/9c8fcd9ebc9feaf36f945d6d7407fdcd57b7136f.tar.gz"
rar_source_sha256 = "5198de458e029950fb3462d83262345f0a3862c4e39125b3abca5d5c9b0b166b"
default_extensions = ["bcmath", "curl", "exif", "ftp", "gd", "intl", "mbstring", "mysqli", "opcache", "openssl", "pcntl", "pdo_mysql", "pdo_pgsql", "pdo_sqlite", "sockets", "sodium", "zip"]
optional_extensions = ["redis", "sqlsrv", "pdo_sqlsrv", "xdebug", "apcu", "pcov", "imagick", "mongodb", "yaml", "rar"]
expected_extensions = ["bcmath", "ctype", "curl", "dom", "exif", "fileinfo", "filter", "ftp", "gd", "hash", "iconv", "intl", "json", "libxml", "mbstring", "mysqli", "opcache", "openssl", "pcntl", "pcre", "pdo", "pdo_mysql", "pdo_pgsql", "pdo_sqlite", "phar", "posix", "session", "simplexml", "sockets", "sodium", "sqlite3", "tokenizer", "xml", "xmlreader", "xmlwriter", "zip", "zlib"]

[frankenphp]
version = "1.12.3"
source_url = "https://github.com/php/frankenphp/archive/refs/tags/v1.12.3.tar.gz"
source_sha256 = "2996fb95bbdf8410847fdcd59df04cd2e297568f6472ebe488af5fb5f3c79363"

[[tracks]]
name = "8.3"
php_version = "8.3.31"
php_source_url = "https://www.php.net/distributions/php-8.3.31.tar.gz"
php_source_sha256 = "4e7baaf0a690e954a20e7ced3dd633ce8cb8094e2b6b612a55e703ecbbdcbf4f"

[[tracks]]
name = "8.4"
php_version = "8.4.20"
php_source_url = "https://www.php.net/distributions/php-8.4.20.tar.gz"
php_source_sha256 = "a2def5d534d57c6a0236f2265de7537608af871900a4f7955eff463e9e38247d"
"#;

const VALID_COMPOSER_TOML: &str = r#"
[recipe]
resources = ["composer"]
default_track = "2"
platforms = ["any"]
pv_build_revision = "pv1"
minimum_pv_version = "0.1.0"
license_files = ["LICENSE"]
notice_files = ["NOTICE"]

[[tracks]]
name = "2"
upstream_version = "2.11.4"
source_url = "https://getcomposer.org/download/2.11.4/composer.phar"
source_sha256 = "564e8ef1c09f08d3e3244b652e61379ee5153a8ea014debce0490ac9f81ec8de"
"#;

const VALID_REDIS_TOML: &str = r#"
[recipe]
resources = ["redis"]
default_track = "8.2"
platforms = ["darwin-arm64", "darwin-amd64", "linux-amd64", "linux-arm64"]
minimum_pv_version = "0.1.0"
pv_build_revision = "pv1"
license_files = ["LICENSE"]
notice_files = ["NOTICE"]

[artifact]
payload_paths = ["bin/redis-server", "bin/redis-cli"]

[[tracks]]
name = "8.2"
upstream_version = "8.2.1"
source_url = "https://download.redis.io/releases/redis-8.2.1.tar.gz"
source_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

const VALID_MAILPIT_TOML: &str = r#"
[recipe]
resources = ["mailpit"]
default_track = "1"
platforms = ["darwin-arm64", "darwin-amd64", "linux-amd64", "linux-arm64"]
minimum_pv_version = "0.1.0"
pv_build_revision = "pv1"
license_files = ["LICENSE"]
notice_files = ["NOTICE"]

[artifact]
payload_paths = ["bin/mailpit"]

[[tracks]]
name = "1"
upstream_version = "1.35.0"

[[tracks.sources]]
platform = "darwin-arm64"
source_url = "https://github.com/axllent/mailpit/releases/download/v1.35.0/mailpit-darwin-arm64.tar.gz"
source_sha256 = "fe06e41ba3d4d91687377236a05c3d11adc2736c7576d52fb0debcc9dedc1b76"

[[tracks.sources]]
platform = "darwin-amd64"
source_url = "https://github.com/axllent/mailpit/releases/download/v1.35.0/mailpit-darwin-amd64.tar.gz"
source_sha256 = "a0d94ea13e8aefa3981dfd3a73fbdb49891d9b43e4e40b42b610b96a91ad8509"

[[tracks.sources]]
platform = "linux-amd64"
source_url = "https://github.com/axllent/mailpit/releases/download/v1.35.0/mailpit-linux-amd64.tar.gz"
source_sha256 = "5e1aa072d22fbd7a171a1cd55ae98ae6b9f237dee90ad9c9779c48e11674f130"

[[tracks.sources]]
platform = "linux-arm64"
source_url = "https://github.com/axllent/mailpit/releases/download/v1.35.0/mailpit-linux-arm64.tar.gz"
source_sha256 = "506ae5fe69ccbc01b6c55fa346b9ee5da5b2c7a88d544619907c9133dcc37f6a"
"#;
