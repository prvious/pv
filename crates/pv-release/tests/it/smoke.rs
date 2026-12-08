use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use data_encoding::HEXLOWER;
use flate2::Compression;
use flate2::write::GzEncoder;
use insta::{assert_debug_snapshot, assert_snapshot};
use platform::clock;
use pv_release::ReleaseError;
use pv_release::smoke::{SMOKE_HOOK_TIMEOUT, run_smoke_hook};
use resources::TargetPlatform;
use serde_json::Value;
use sha2::{Digest, Sha256};

use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Output;
use tar::{Builder, Header};

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests execute smoke hook fixtures directly"
)]
type StdCommand = std::process::Command;

#[test]
fn smoke_hook_reports_success_and_failure() -> Result<()> {
    let tempdir = tempdir()?;
    let success = tempdir.path().join("success.sh");
    let failure = tempdir.path().join("failure.sh");
    write_executable(&success, "#!/bin/sh\nexit 0\n")?;
    write_executable(&failure, "#!/bin/sh\nexit 42\n")?;

    assert_debug_snapshot!((
        summarize_result(run_smoke_hook(&success, tempdir.path())),
        summarize_result(run_smoke_hook(&failure, tempdir.path())),
    ));

    Ok(())
}

#[test]
fn smoke_hook_times_out_and_kills_child() -> Result<()> {
    let tempdir = tempdir()?;
    let hook = tempdir.path().join("timeout.sh");
    write_executable(
        &hook,
        r#"#!/bin/sh
while :; do
  :
done
"#,
    )?;
    let clock = clock::install_fake_for_test();
    clock.advance_when_waiting_in_background(&SMOKE_HOOK_TIMEOUT);

    let result = run_smoke_hook(&hook, tempdir.path());

    assert_debug_snapshot!(summarize_result(result));
    Ok(())
}

#[test]
fn caddy_smoke_executes_runtime_health_proxy_tls_and_reload_checks() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let command_bin = tempdir.path().join("commands");
    let caddy_log = tempdir.path().join("caddy.log");
    let curl_log = tempdir.path().join("curl.log");
    let state_path = tempdir.path().join("caddy.state");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&command_bin)?;
    write_file(&caddy_log, "")?;
    write_file(&curl_log, "")?;
    write_fake_caddy(&artifact_bin.join("caddy"))?;
    write_fake_caddy_curl(&command_bin.join("curl"))?;

    let output = StdCommand::new(caddy_smoke_hook())
        .arg(&artifact_root)
        .env(
            "PATH",
            format!("{command_bin}:/usr/bin:/bin:/usr/sbin:/sbin"),
        )
        .env("PV_TEST_CADDY_LOG", &caddy_log)
        .env("PV_TEST_CADDY_CURL_LOG", &curl_log)
        .env("PV_TEST_CADDY_STATE", &state_path)
        .env("PV_UPSTREAM_VERSION", "2.11.4")
        .output()?;

    assert!(
        output.status.success(),
        "Caddy smoke should execute its runtime checks: {}",
        command_output_debug(&output)
    );
    let caddy_log = read_file(&caddy_log)?;
    assert_eq!(caddy_log.matches("version\n").count(), 1);
    assert_eq!(caddy_log.matches("validate ").count(), 2);
    assert_eq!(caddy_log.matches("run ").count(), 1);

    let curl_log = read_file(&curl_log)?;
    assert!(curl_log.contains("GET http /config/"));
    assert!(curl_log.contains("GET http /proxy/check"));
    assert!(curl_log.contains("GET https /health"));
    assert_eq!(curl_log.matches("POST http /load").count(), 2);
    assert!(curl_log.contains("Caddyfile.changed"));
    assert!(curl_log.contains("Caddyfile.invalid"));
    assert!(read_file(&state_path)?.contains("health=health-v2\n"));

    Ok(())
}

#[test]
fn php_smoke_validates_frankenphp_when_cli_binary_is_also_present() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let command_bin = tempdir.path().join("commands");
    let frankenphp_log = tempdir.path().join("frankenphp.log");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&command_bin)?;
    write_file(&frankenphp_log, "")?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  -m) printf '%s\n' 'json' ;;
  *) exit 99 ;;
esac
"#,
    )?;
    write_executable(
        &artifact_bin.join("frankenphp"),
        r#"#!/bin/sh
set -eu
case "${1:-}" in
  php-cli)
    [ "${2:-}" = "-r" ] || exit 99
    code=${3:-}
    if [ "$code" = 'printf("PHP %s\n", PHP_VERSION);' ]; then
      printf '%s\n' 'php-cli -r version' >>"$PV_FRANKENPHP_LOG"
      printf '%s\n' 'PHP 8.4.20'
    elif [ "$code" = 'exit(function_exists("mb_split") ? 0 : 1);' ]; then
      printf '%s\n' 'php-cli -r mbregex' >>"$PV_FRANKENPHP_LOG"
    elif [ "$code" = 'foreach (get_loaded_extensions() as $extension) { echo $extension, PHP_EOL; }' ]; then
      printf '%s\n' 'php-cli -r extensions' >>"$PV_FRANKENPHP_LOG"
      printf '%s\n' 'json'
    elif printf '%s' "$code" | grep -F 'gd_info()' >/dev/null; then
      printf '%s\n' 'php-cli -r capabilities' >>"$PV_FRANKENPHP_LOG"
    else
      exit 99
    fi
    ;;
  php-server)
    shift
    listen=
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --listen)
          shift
          listen=${1:-}
          ;;
      esac
      shift
    done
    [ "$listen" != "127.0.0.1:48123" ] || exit 70
    printf 'php-server %s\n' "$listen" >>"$PV_FRANKENPHP_LOG"
    exec sleep 60
    ;;
  *) exit 99 ;;
esac
"#,
    )?;
    write_executable(
        &command_bin.join("curl"),
        r#"#!/bin/sh
set -eu
i=0
while [ "$i" -lt 5 ]; do
  if grep -F 'php-server 127.0.0.1:' "$PV_FRANKENPHP_LOG" >/dev/null; then
    printf '%s\n' 'pv-frankenphp-ok' 'json' \
      'PHP_CONFIG_FILE_PATH=/var/empty/com.prvious.pv/php' \
      'PHP_CONFIG_FILE_SCAN_DIR=/var/empty/com.prvious.pv/php/conf.d' \
      'php_ini_loaded_file='
    exit 0
  fi
  i=$((i + 1))
  sleep 1
done
exit 28
"#,
    )?;

    let smoke_hook = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/php/smoke.sh");
    let status = StdCommand::new(smoke_hook)
        .arg(&artifact_root)
        .env(
            "PATH",
            format!("{command_bin}:/usr/bin:/bin:/usr/sbin:/sbin"),
        )
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_FRANKENPHP_LOG", &frankenphp_log)
        .env("PV_UPSTREAM_VERSION", "8.4.20-frankenphp1.12.3")
        .status()?;

    assert!(status.success(), "smoke hook exited with {status}");
    let frankenphp_log = read_file(&frankenphp_log)?;
    assert!(frankenphp_log.starts_with(
        "php-cli -r version\nphp-cli -r extensions\nphp-cli -r mbregex\nphp-cli -r capabilities\nphp-server 127.0.0.1:"
    ));
    assert!(
        !frankenphp_log.contains("php-server 127.0.0.1:48123\n"),
        "smoke hook should not use the old fixed loopback port: {frankenphp_log}"
    );

    Ok(())
}

#[test]
fn php_smoke_requires_frankenphp_optional_metadata_names_to_load() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let command_bin = tempdir.path().join("commands");
    let metadata_dir = artifact_root.join("share/pv");
    let extension_dir = artifact_root.join("lib/php/extensions");
    let frankenphp_log = tempdir.path().join("frankenphp.log");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&command_bin)?;
    create_dir_all(&metadata_dir)?;
    create_dir_all(&extension_dir)?;
    write_file(&extension_dir.join("redis.so"), "redis module\n")?;
    write_file(
        &metadata_dir.join("php-extensions.json"),
        r#"[
  {
    "name": "redis",
    "load_kind": "extension",
    "path": "lib/php/extensions/redis.so"
  }
]
"#,
    )?;
    write_file(&frankenphp_log, "")?;
    write_executable(
        &artifact_bin.join("frankenphp"),
        r#"#!/bin/sh
set -eu
case "${1:-}" in
  php-cli)
    [ "${2:-}" = "-r" ] || exit 99
    code=${3:-}
    if [ "$code" = 'printf("PHP %s\n", PHP_VERSION);' ]; then
      printf '%s\n' 'PHP 8.4.20'
    elif [ "$code" = 'exit(function_exists("mb_split") ? 0 : 1);' ]; then
      exit 0
    elif [ "$code" = 'foreach (get_loaded_extensions() as $extension) { echo $extension, PHP_EOL; }' ]; then
      printf '%s\n' 'json'
    elif printf '%s' "$code" | grep -F 'gd_info()' >/dev/null; then
      exit 0
    else
      exit 99
    fi
    ;;
  php-server)
    printf '%s\n' 'php-server' >>"$PV_FRANKENPHP_LOG"
    exec sleep 60
    ;;
  *) exit 99 ;;
esac
"#,
    )?;
    write_executable(
        &command_bin.join("curl"),
        r#"#!/bin/sh
set -eu
if grep -F 'php-server' "$PV_FRANKENPHP_LOG" >/dev/null; then
  printf '%s\n' 'pv-frankenphp-ok' 'json' \
    'PHP_CONFIG_FILE_PATH=/var/empty/com.prvious.pv/php' \
    'PHP_CONFIG_FILE_SCAN_DIR=/var/empty/com.prvious.pv/php/conf.d' \
    'php_ini_loaded_file='
  exit 0
fi
exit 28
"#,
    )?;

    let output = StdCommand::new(php_smoke_hook())
        .arg(&artifact_root)
        .env(
            "PATH",
            format!("{command_bin}:/usr/bin:/bin:/usr/sbin:/sbin"),
        )
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_FRANKENPHP_LOG", &frankenphp_log)
        .env("PV_UPSTREAM_VERSION", "8.4.20-frankenphp1.12.3")
        .output()?;

    assert!(
        !output.status.success(),
        "smoke hook should require FrankenPHP metadata extension names: {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(43));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("missing PHP extension: redis"),
        "smoke hook should report the missing metadata extension: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_normalizes_realistic_module_output() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");

    create_dir_all(&artifact_bin)?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  --ini) printf '%s\n' 'Configuration File (php.ini) Path: /var/empty/com.prvious.pv/php' ;;
  -m)
    printf '%s\n' \
      '[PHP Modules]' \
      'Core' \
      'date' \
      'PDO' \
      'Phar' \
      'SimpleXML' \
      'SPL' \
      'Reflection' \
      'standard' \
      'json' \
      '[Zend Modules]'
    ;;
  -r) exit 0 ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let smoke_hook = php_smoke_hook();
    let output = StdCommand::new(smoke_hook)
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json,pdo,phar,simplexml")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        output.status.success(),
        "smoke hook failed: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_requires_mb_split() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");

    create_dir_all(&artifact_bin)?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  --ini) printf '%s\n' 'Configuration File (php.ini) Path: /var/empty/com.prvious.pv/php' ;;
  -m) printf '%s\n' 'json' ;;
  -r) exit 1 ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let output = StdCommand::new(php_smoke_hook())
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        !output.status.success(),
        "smoke hook should require mb_split(): {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(47));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("missing mbstring regex function: mb_split"),
        "smoke hook should identify the missing mbstring regex function: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_requires_default_runtime_capabilities() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");

    create_dir_all(&artifact_bin)?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  -m) printf '%s\n' 'json' ;;
  -r)
    [ "${2:-}" = 'exit(function_exists("mb_split") ? 0 : 1);' ] || exit 1
    ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let output = StdCommand::new(php_smoke_hook())
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        !output.status.success(),
        "smoke hook should require default runtime capabilities: {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(48));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("missing required PHP runtime capability: SQLite3, FTP, or GD codecs"),
        "smoke hook should identify the missing runtime capability: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_requires_rar_archive_capability() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let metadata_dir = artifact_root.join("share/pv");
    let extension_dir = artifact_root.join("lib/php/extensions");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&metadata_dir)?;
    create_dir_all(&extension_dir)?;
    write_file(
        &artifact_root.join("share/pv/php-extensions.json"),
        r#"[{"name":"rar","load_kind":"extension","path":"lib/php/extensions/rar.so"}]"#,
    )?;
    write_file(
        &artifact_root.join("lib/php/extensions/rar.so"),
        "rar module\n",
    )?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  -m) printf '%s\n' 'json' ;;
  -r)
    code=${2:-}
    case "$code" in
      'foreach (get_loaded_extensions() as $extension) { echo $extension, PHP_EOL; }')
        printf '%s\n' 'json' 'rar'
        ;;
      'exit(class_exists("RarArchive") ? 0 : 1);')
        exit 1
        ;;
    esac
    ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let output = StdCommand::new(php_smoke_hook())
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        !output.status.success(),
        "smoke hook should require RarArchive: {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(49));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("missing optional PHP runtime capability: RarArchive"),
        "smoke hook should identify the missing RAR capability: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_allows_extra_extensions() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");

    create_dir_all(&artifact_bin)?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  --ini) printf '%s\n' 'Configuration File (php.ini) Path: /var/empty/com.prvious.pv/php' ;;
  -m) printf '%s\n' 'json' 'xdebug' ;;
  -r) exit 0 ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let smoke_hook = php_smoke_hook();
    let output = StdCommand::new(smoke_hook)
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        output.status.success(),
        "smoke hook failed: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_loads_optional_extensions_from_metadata() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let metadata_dir = artifact_root.join("share/pv");
    let extension_dir = artifact_root.join("lib/php/extensions");
    let smoke_log = tempdir.path().join("php-smoke.log");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&metadata_dir)?;
    create_dir_all(&extension_dir)?;
    write_file(&extension_dir.join("redis.so"), "redis module\n")?;
    write_file(&extension_dir.join("xdebug.so"), "xdebug module\n")?;
    write_file(
        &metadata_dir.join("php-extensions.json"),
        r#"[
  {
    "name": "redis",
    "load_kind": "extension",
    "path": "lib/php/extensions/redis.so"
  },
  {
    "name": "xdebug",
    "load_kind": "zend_extension",
    "path": "lib/php/extensions/xdebug.so"
  }
]
"#,
    )?;
    write_file(&smoke_log, "")?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v)
    printf '%s\n' 'PHP 8.4.20 (cli)'
    ;;
  --ini)
    [ -z "${PHP_INI_SCAN_DIR:-}" ] || exit 70
    printf '%s\n' 'Configuration File (php.ini) Path: /var/empty/com.prvious.pv/php'
    ;;
  -m)
    if [ -n "${PHP_INI_SCAN_DIR:-}" ] \
      && grep -R -F "extension=$PV_TEST_ARTIFACT_ROOT/lib/php/extensions/redis.so" "$PHP_INI_SCAN_DIR" >/dev/null \
      && grep -R -F "zend_extension=$PV_TEST_ARTIFACT_ROOT/lib/php/extensions/xdebug.so" "$PHP_INI_SCAN_DIR" >/dev/null; then
      printf '%s\n' optional >>"$PV_TEST_PHP_SMOKE_LOG"
      printf '%s\n' 'json' 'redis' 'xdebug'
    else
      printf '%s\n' default >>"$PV_TEST_PHP_SMOKE_LOG"
      printf '%s\n' 'json'
    fi
    ;;
  -r)
    if [ -n "${PHP_INI_SCAN_DIR:-}" ] \
      && grep -R -F "extension=$PV_TEST_ARTIFACT_ROOT/lib/php/extensions/redis.so" "$PHP_INI_SCAN_DIR" >/dev/null \
      && grep -R -F "zend_extension=$PV_TEST_ARTIFACT_ROOT/lib/php/extensions/xdebug.so" "$PHP_INI_SCAN_DIR" >/dev/null; then
      printf '%s\n' optional >>"$PV_TEST_PHP_SMOKE_LOG"
      printf '%s\n' 'json' 'redis' 'xdebug'
    fi
    ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let smoke_hook = php_smoke_hook();
    let output = StdCommand::new(smoke_hook)
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_TEST_ARTIFACT_ROOT", &artifact_root)
        .env("PV_TEST_PHP_SMOKE_LOG", &smoke_log)
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        output.status.success(),
        "smoke hook failed: {}",
        command_output_debug(&output)
    );
    let smoke_log = read_file(&smoke_log)?;
    assert!(
        smoke_log.contains("optional\n"),
        "smoke hook should check optional extension metadata: {smoke_log}"
    );

    Ok(())
}

#[test]
fn php_smoke_rejects_optional_metadata_names_that_do_not_load() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let metadata_dir = artifact_root.join("share/pv");
    let extension_dir = artifact_root.join("lib/php/extensions");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&metadata_dir)?;
    create_dir_all(&extension_dir)?;
    write_file(&extension_dir.join("redis.so"), "redis module\n")?;
    write_file(
        &metadata_dir.join("php-extensions.json"),
        r#"[
  {
    "name": "redis",
    "load_kind": "extension",
    "path": "lib/php/extensions/redis.so"
  }
]
"#,
    )?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  --ini) printf '%s\n' 'Configuration File (php.ini) Path: /var/empty/com.prvious.pv/php' ;;
  -m) printf '%s\n' 'json' ;;
  -r) exit 0 ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let output = StdCommand::new(php_smoke_hook())
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        !output.status.success(),
        "smoke hook should require metadata extension names: {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(43));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("missing PHP extension: redis"),
        "smoke hook should report the missing metadata extension: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn php_smoke_rejects_usr_local_ini_path_from_php_ini_output() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");

    create_dir_all(&artifact_bin)?;
    write_executable(
        &artifact_bin.join("php"),
        r#"#!/bin/sh
set -eu
case "$1" in
  -v) printf '%s\n' 'PHP 8.4.20 (cli)' ;;
  -m) printf '%s\n' 'json' ;;
  --ini) printf '%s\n' 'Configuration File (php.ini) Path: /usr/local/etc/php' ;;
  -r) exit 0 ;;
  *) exit 99 ;;
esac
"#,
    )?;

    let smoke_hook = php_smoke_hook();
    let output = StdCommand::new(smoke_hook)
        .arg(&artifact_root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PV_EXPECTED_EXTENSIONS", "json")
        .env("PV_UPSTREAM_VERSION", "8.4.20")
        .output()?;

    assert!(
        !output.status.success(),
        "smoke hook should reject unsafe PHP ini fallback: {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(46));

    Ok(())
}

#[test]
fn php_frankenphp_smoke_checks_extensions_and_ini_path_over_http() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let command_bin = tempdir.path().join("commands");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&command_bin)?;
    let metadata_dir = artifact_root.join("share/pv");
    create_dir_all(&metadata_dir)?;
    write_file(
        &metadata_dir.join("php-extensions.json"),
        r#"[
  {"name":"sqlsrv","load_kind":"extension","path":"lib/php/extensions/sqlsrv.so"},
  {"name":"pdo_sqlsrv","load_kind":"extension","path":"lib/php/extensions/pdo_sqlsrv.so"}
]"#,
    )?;
    write_executable(
        &artifact_bin.join("frankenphp"),
        r#"#!/bin/sh
set -eu
case "${1:-}" in
  php-cli)
    [ "${2:-}" = "-r" ] || exit 99
    code=${3:-}
    if [ "$code" = 'printf("PHP %s\n", PHP_VERSION);' ]; then
      printf '%s\n' 'PHP 8.4.20'
    elif [ "$code" = 'exit(function_exists("mb_split") ? 0 : 1);' ]; then
      exit 0
    elif [ "$code" = 'foreach (get_loaded_extensions() as $extension) { echo $extension, PHP_EOL; }' ]; then
      printf '%s\n' 'json'
      if [ -n "${PHP_INI_SCAN_DIR:-}" ]; then
        printf '%s\n' 'sqlsrv' 'pdo_sqlsrv'
      fi
    elif printf '%s' "$code" | grep -F 'gd_info()' >/dev/null; then
      exit 0
    else
      exit 99
    fi
    ;;
  php-server)
    exec sleep 60
    ;;
  *) exit 99 ;;
esac
"#,
    )?;
    write_executable(
        &command_bin.join("curl"),
        r#"#!/bin/sh
set -eu
printf '%s\n' 'pv-frankenphp-ok'
[ -f "$PHP_INI_SCAN_DIR/10-sqlsrv.ini" ]
[ -f "$PHP_INI_SCAN_DIR/20-pdo_sqlsrv.ini" ]
printf '%s\n' 'json' 'sqlsrv'
if [ "$PV_TEST_FRANKENPHP_RESPONSE" != missing-module ]; then
  printf '%s\n' 'pdo_sqlsrv'
fi
config_path=/var/empty/com.prvious.pv/php
if [ "$PV_TEST_FRANKENPHP_RESPONSE" = unsafe-config-path ]; then
  config_path=/usr/local/etc/php
fi
printf '%s\n' "PHP_CONFIG_FILE_PATH=$config_path" \
  'PHP_CONFIG_FILE_SCAN_DIR=/var/empty/com.prvious.pv/php/conf.d' 'php_ini_loaded_file='
"#,
    )?;

    let smoke_hook = php_smoke_hook();
    for (response, status) in [
        ("complete", 0),
        ("missing-module", 43),
        ("unsafe-config-path", 46),
    ] {
        let output = StdCommand::new(&smoke_hook)
            .arg(&artifact_root)
            .env(
                "PATH",
                format!("{command_bin}:/usr/bin:/bin:/usr/sbin:/sbin"),
            )
            .env_remove("PHP_INI_SCAN_DIR")
            .env("PV_TEST_FRANKENPHP_RESPONSE", response)
            .env("PV_EXPECTED_EXTENSIONS", "json")
            .env("PV_UPSTREAM_VERSION", "8.4.20-frankenphp1.12.3")
            .output()?;

        assert_eq!(
            output.status.code(),
            Some(status),
            "{response}: {}",
            command_output_debug(&output)
        );
    }

    Ok(())
}

#[test]
fn composer_smoke_requires_php_binary() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");

    create_dir_all(&artifact_root)?;
    write_file(&artifact_root.join("composer.phar"), "composer fixture\n")?;

    let output = StdCommand::new(composer_smoke_hook())
        .arg(&artifact_root)
        .env_remove("PV_COMPOSER_SMOKE_PHP")
        .env("PV_UPSTREAM_VERSION", "2.10.1")
        .output()?;

    assert!(
        !output.status.success(),
        "Composer smoke should fail without a PHP binary: {}",
        command_output_debug(&output)
    );
    assert_eq!(output.status.code(), Some(42));

    Ok(())
}

#[test]
fn php_build_recipe_smoke() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        php_optional_extensions: "redis,xdebug,imagick,rar",
        ..default_build_recipe_options()
    })?;
    let php_source_dir = format!("{}/sources/php-8.4.20-source/php-source", run.out_dir);
    let frankenphp_source_dir = format!(
        "{}/sources/frankenphp-8.4.20-frankenphp1.12.3-pv1-source/frankenphp-source",
        run.out_dir
    );
    let rar_source_dir = format!(
        "{}/sources/php-rar-0123456789abcdef0123456789abcdef01234567-source/php-rar-source",
        run.out_dir
    );
    let imagick_include = format!(
        "{}/work/php-pair-8.4-darwin-arm64/staticphp/buildroot/include/ImageMagick-7",
        run.out_dir
    );
    let pkg_config_libdir = format!(
        "{}/work/php-pair-8.4-darwin-arm64/staticphp/buildroot/lib/pkgconfig",
        run.out_dir
    );
    let libtiff_archive = format!(
        "{}/work/php-pair-8.4-darwin-arm64/tiff-4.7.2.tar.xz",
        run.out_dir
    );
    let expected_log = format!(
        "pwd={}/work/php-pair-8.4-darwin-arm64/staticphp\n\
spc-cflags=-I{imagick_include}\n\
spc-cxxflags=-I{imagick_include}\n\
spc-php-extra-ldflags=-Wl,-export_dynamic -framework CoreFoundation -framework CoreServices -framework SystemConfiguration\n\
spc-frankenphp-ldflags=-Wl,-export_dynamic\n\
spc-pkg-config=pkg-config\n\
spc-pkg-config-libdir={pkg_config_libdir}\n\
argv=[build:php][json,mbregex][--build-shared=redis,xdebug,imagick,rar][--with-packages=freetype,libjpeg,libavif,libwebp][--build-cli][--build-frankenphp][--enable-zts][--with-config-file-path=/var/empty/com.prvious.pv/php][--with-config-file-scan-dir=/var/empty/com.prvious.pv/php/conf.d][--dl-with-php=8.4.20][--dl-retry=3][--dl-custom-url][libtiff:file://{libtiff_archive}][--dl-custom-local][ext-rar:{rar_source_dir}][--dl-custom-local][php-src:{php_source_dir}][--dl-custom-local][frankenphp:{frankenphp_source_dir}]\n",
        run.out_dir
    );

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert_eq!(run.spc_log, expected_log);
    assert!(
        !run.spc_log.contains("/usr/local/etc/php"),
        "PHP recipe must not pass /usr/local/etc/php fallback paths: {}",
        run.spc_log
    );
    let expected_curl_log = format!(
        "argv=[-L][--fail][--show-error][--silent][--retry][3][--retry-delay][2][--retry-all-errors][--connect-timeout][20][--max-time][600][https://github.com/crazywhalecc/static-php-cli/releases/download/0.0.0/spc-macos-aarch64.tar.gz][-o][{}/work/php-pair-8.4-darwin-arm64/spc-macos-aarch64.tar.gz]\n\
argv=[-L][--fail][--show-error][--silent][--retry][3][--retry-delay][2][--retry-all-errors][--connect-timeout][20][--max-time][120][https://sources.example.test/tiff-4.7.2.tar.xz][-o][{libtiff_archive}]\n\
argv=[-L][--fail][--show-error][--silent][--retry][3][--retry-delay][2][--retry-all-errors][--connect-timeout][20][--max-time][600][https://sources.example.test/php.tar.gz][-o][{}/sources/php-8.4.20-source.tar.gz]\n\
argv=[-L][--fail][--show-error][--silent][--retry][3][--retry-delay][2][--retry-all-errors][--connect-timeout][20][--max-time][600][https://sources.example.test/frankenphp.tar.gz][-o][{}/sources/frankenphp-8.4.20-frankenphp1.12.3-pv1-source.tar.gz]\n\
argv=[-L][--fail][--show-error][--silent][--retry][3][--retry-delay][2][--retry-all-errors][--connect-timeout][20][--max-time][600][https://sources.example.test/php-rar.tar.gz][-o][{}/sources/php-rar-0123456789abcdef0123456789abcdef01234567-source.tar.gz]\n",
        run.out_dir, run.out_dir, run.out_dir, run.out_dir
    );
    assert_eq!(run.curl_log, expected_curl_log);
    assert!(run.php_record_json.is_some(), "PHP record was not written");
    assert_eq!(
        build_recipe_record_php_extension_names(run.php_record_json.as_deref())?,
        vec!["imagick", "rar", "redis", "xdebug"]
    );
    for (resource, notice) in [
        ("PHP", run.php_notice.as_deref()),
        ("FrankenPHP", run.frankenphp_notice.as_deref()),
    ] {
        let notice = notice.ok_or_else(|| anyhow::anyhow!("{resource} NOTICE was not written"))?;
        assert!(
            notice.contains("UnRAR code is copyright Alexander L. Roshal"),
            "{resource} NOTICE omitted the UnRAR attribution"
        );
        assert!(
            notice.contains("develop a RAR (WinRAR) compatible archiver"),
            "{resource} NOTICE omitted the RAR-compatible archiver restriction"
        );
        assert!(
            notice.contains("re-create the RAR compression algorithm"),
            "{resource} NOTICE omitted the RAR compression restriction"
        );
    }
    assert!(
        run.frankenphp_record_json.is_some(),
        "FrankenPHP record was not written"
    );
    assert_eq!(
        build_recipe_record_php_extension_names(run.frankenphp_record_json.as_deref())?,
        vec!["imagick", "rar", "redis", "xdebug"]
    );
    assert!(run.php_archive_exists, "PHP archive was not written");
    assert!(
        run.frankenphp_archive_exists,
        "FrankenPHP archive was not written"
    );
    assert_debug_snapshot!(
        "php_pair_build_smoke_builds_cli_and_frankenphp_from_one_staticphp_buildroot",
        build_recipe_record_provenance(run.php_record_json.as_deref())?
    );
    assert_debug_snapshot!(
        "php_pair_build_smoke_builds_cli_and_frankenphp_from_one_staticphp_buildroot-2",
        build_recipe_record_provenance(run.frankenphp_record_json.as_deref())?
    );
    assert_debug_snapshot!(
        "php_pair_build_smoke_builds_cli_and_frankenphp_from_one_staticphp_buildroot-3",
        build_recipe_notice_source_lines(run.frankenphp_notice.as_deref())?
    );

    Ok(())
}

#[test]
fn php_macos_pair_builds_sqlsrv_extensions_for_both_artifacts() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        php_optional_extensions: "redis,sqlsrv,pdo_sqlsrv,xdebug",
        ..default_build_recipe_options()
    })?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    for record in [&run.php_record_json, &run.frankenphp_record_json] {
        assert_eq!(
            build_recipe_record_php_extension_names(record.as_deref())?,
            ["pdo_sqlsrv", "redis", "sqlsrv", "xdebug"]
        );
    }

    Ok(())
}

#[test]
fn php_build_recipe_rejects_mismatched_staticphp_checksum() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        invalid_staticphp_checksum: true,
        ..default_build_recipe_options()
    })?;

    assert_eq!(run.output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run.output.stderr).contains("checksum mismatch"));
    assert!(run.spc_log.is_empty());
    Ok(())
}

#[test]
fn php_pair_build_smoke_prepares_staticphp_php83_compatibility_context() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        recipe_track: "8.3",
        php_version: "8.3.31",
        frankenphp_version: "1.12.4",
        require_staticphp_php83_frankenphp_patch_context: true,
        ..default_build_recipe_options()
    })?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.frankenphp_archive_exists,
        "FrankenPHP archive was not written"
    );

    Ok(())
}

#[test]
fn composer_build_smoke_uses_platform_suffixed_archive_name() -> Result<()> {
    let run = run_composer_build_recipe_smoke()?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.platform_archive_exists,
        "Composer archive should include the platform in its basename"
    );
    assert!(
        !run.legacy_archive_exists,
        "Composer archive should not use the old platformless basename"
    );
    assert_eq!(
        run.validate_log,
        "archive=composer-2.10.1-pv1-any.tar.gz record=composer-2.10.1-pv1-any.json smoke=smoke.sh\n"
    );
    let expected_curl_log = format!(
        "argv=[-L][--fail][--show-error][--silent][--retry][3][--retry-delay][2][--retry-all-errors][--connect-timeout][20][--max-time][300][https://sources.example.test/composer.phar][-o][{}/work/composer-2.10.1-pv1-any/composer-2.10.1-pv1-any/composer.phar]\n",
        run.out_dir
    );
    assert_eq!(run.curl_log, expected_curl_log);

    let record_json = run
        .record_json
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Composer build recipe did not write a record"))?;
    let record: Value = serde_json::from_str(record_json)?;
    assert_eq!(
        record["object_key"],
        "resources/composer/2/2.10.1-pv1/any/composer-2.10.1-pv1-any.tar.gz"
    );

    Ok(())
}

#[test]
fn redis_build_recipe_signs_binaries_and_requires_third_party_notices() -> Result<()> {
    let run = run_redis_build_recipe_smoke(default_redis_build_recipe_options())?;

    assert!(
        run.output.status.success(),
        "Redis build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.archive_exists,
        "Redis archive was not written: {}",
        command_output_debug(&run.output)
    );
    assert!(run.record_json.is_some(), "Redis record was not written");
    assert_eq!(
        run.validate_log,
        "archive=redis-8.2.7-pv1-darwin-arm64.tar.gz record=redis-8.2.7-pv1-darwin-arm64.json smoke=smoke.sh\n"
    );
    assert_eq!(
        codesigned_file_names(&run.codesign_log),
        ["redis-cli".to_string(), "redis-server".to_string()]
    );

    assert!(
        run.archive_entries
            .contains(&"redis-8.2.7-pv1-darwin-arm64/THIRD-PARTY-NOTICES".to_string()),
        "Redis archive should contain third-party legal notices: {:?}",
        run.archive_entries
    );

    let record_json = run
        .record_json
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Redis build recipe did not write a record"))?;
    let record: Value = serde_json::from_str(record_json)?;
    assert_eq!(record["license_files"], serde_json::json!(["LICENSE"]));
    assert_eq!(
        record["notice_files"],
        serde_json::json!(["NOTICE", "THIRD-PARTY-NOTICES"])
    );

    Ok(())
}

#[test]
fn redis_build_recipe_does_not_publish_outputs_before_archive_validation() -> Result<()> {
    let run = run_redis_build_recipe_smoke(RedisBuildRecipeOptions {
        validate_archive_failure: true,
        ..default_redis_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "Redis build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.record_json.is_none(),
        "Redis record should not be written before archive validation succeeds"
    );
    assert!(
        !run.archive_exists,
        "Redis archive should not be written before archive validation succeeds"
    );
    assert_eq!(
        String::from_utf8_lossy(&run.output.stdout),
        "",
        "archive path should not be printed before validation succeeds"
    );

    Ok(())
}

#[test]
fn redis_build_recipe_rejects_missing_third_party_legal_header() -> Result<()> {
    let run = run_redis_build_recipe_smoke(RedisBuildRecipeOptions {
        include_fast_float_legal_header: false,
        ..default_redis_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "Redis build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(
        stderr.contains("missing Redis legal header"),
        "Redis build recipe should report the missing legal header: {stderr}"
    );
    assert!(
        run.record_json.is_none(),
        "Redis record should not be written when legal notice collection fails"
    );
    assert!(
        !run.archive_exists,
        "Redis archive should not be written when legal notice collection fails"
    );

    Ok(())
}

#[test]
fn mailpit_build_recipe_rejects_unexpected_macho_architecture() -> Result<()> {
    let run = run_mailpit_build_recipe_smoke(BackingBuildRecipeOptions {
        lipo_archs: "x86_64",
        ..default_backing_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "Mailpit build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert!(
        !run.archive_exists,
        "Mailpit archive should not be written before Mach-O validation succeeds"
    );
    assert!(
        run.record_json.is_none(),
        "Mailpit record should not be written before Mach-O validation succeeds"
    );
    assert_eq!(
        run.validate_log, "",
        "archive validation should not run before Mach-O validation succeeds"
    );

    Ok(())
}

#[test]
fn rustfs_build_recipe_rejects_newer_macho_minimum_os() -> Result<()> {
    let run = run_rustfs_build_recipe_smoke(BackingBuildRecipeOptions {
        macho_minos: "14.0",
        ..default_backing_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "RustFS build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert!(
        !run.archive_exists,
        "RustFS archive should not be written before Mach-O validation succeeds"
    );
    assert!(
        run.record_json.is_none(),
        "RustFS record should not be written before Mach-O validation succeeds"
    );
    assert_eq!(
        run.validate_log, "",
        "archive validation should not run before Mach-O validation succeeds"
    );

    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn common_recipe_helper_validates_linux_openssl_prefix() -> Result<()> {
    let tempdir = tempdir()?;
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");
    let build = tempdir.path().join("build.sh");
    write_executable(
        &build,
        r#"#!/bin/sh
set -eu
cd "$PV_TEST_ROOT"
mkdir -p valid/include/openssl valid/lib
printf '%s\n' 'fixture header' > valid/include/openssl/ssl.h
printf '%s\n' 'fixture license' > valid/LICENSE.txt
printf '%s\n' 'int crypto(void) { return 1; }' > crypto.c
printf '%s\n' 'int crypto(void); int ssl(void) { return crypto(); }' > ssl.c
cc -shared -fPIC crypto.c -Wl,-soname,libcrypto.so.3 -o valid/lib/libcrypto.so.3
cc -shared -fPIC ssl.c -Lvalid/lib -l:libcrypto.so.3 -Wl,-soname,libssl.so.3 '-Wl,-rpath,$ORIGIN' -o valid/lib/libssl.so.3
cp -R valid missing-library
rm missing-library/lib/libssl.so.3
cp -R valid invalid-rpath
patchelf --set-rpath /tmp/build/lib invalid-rpath/lib/libssl.so.3
"#,
    )?;
    let output = StdCommand::new(&build)
        .env("PV_TEST_ROOT", tempdir.path())
        .output()?;
    assert!(
        output.status.success(),
        "OpenSSL ELF fixture compilation failed: {}",
        command_output_debug(&output)
    );
    let platform = if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-amd64"
    };
    let mut results = Vec::new();
    for (scenario, expected_success) in [
        ("valid", true),
        ("missing-library", false),
        ("invalid-rpath", false),
    ] {
        let output = StdCommand::new("/bin/sh")
            .args([
                "-ec",
                r#". "$PV_TEST_COMMON_SH"
pv_recipe_validate_openssl_prefix "$PV_TEST_PREFIX" "$PV_TEST_PLATFORM" ''
"#,
            ])
            .env("PV_TEST_COMMON_SH", &common)
            .env("PV_TEST_PREFIX", tempdir.path().join(scenario))
            .env("PV_TEST_PLATFORM", platform)
            .output()?;
        assert_eq!(
            output.status.success(),
            expected_success,
            "{scenario}: {}",
            command_output_debug(&output)
        );
        assert!(output.stdout.is_empty());
        results.push((
            scenario,
            expected_success,
            String::from_utf8(output.stderr)?.replace(tempdir.path().as_str(), "<tmp>"),
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn common_recipe_helper_validates_real_elf_portability() -> Result<()> {
    let tempdir = tempdir()?;
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");
    let build = tempdir.path().join("build.sh");
    write_executable(
        &build,
        r#"#!/bin/sh
set -eu
cd "$PV_TEST_ROOT"
printf '%s\n' 'int fixture(void) { return 0; }' > library.c
printf '%s\n' '#include <stdio.h>' 'int fixture(void);' 'int main(void) { puts("fixture"); return fixture(); }' > main.c
printf '%s\n' 'GLIBC_2.35 { global: fixture; local: *; };' > baseline.map
printf '%s\n' 'GLIBC_2.36 { global: fixture; local: *; };' > newer.map
printf '%s\n' 'GLIBC_ABI_DT_RELR { global: fixture; local: *; };' > newer-abi.map
mkdir -p valid/bin valid/lib
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -Wl,--version-script=baseline.map -o valid/lib/libfixture.so.1
cc main.c -Lvalid/lib -l:libfixture.so.1 '-Wl,-rpath,$ORIGIN/../lib:${ORIGIN}/../lib' -o valid/bin/tool
printf '%s\n' 'ordinary non-ELF content' > valid/README

for scenario in legacy-rpath absolute-rpath missing-library; do
    cp -R valid "$scenario"
done
patchelf --force-rpath --set-rpath '$ORIGIN/../lib' legacy-rpath/bin/tool
patchelf --set-rpath /tmp/build/lib absolute-rpath/bin/tool
rm missing-library/lib/libfixture.so.1

mkdir -p newer-definition/share/nested newer-requirement/bin newer-requirement/lib static/bin
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -Wl,--version-script=newer.map -o newer-definition/share/nested/libfixture.so.1
cc main.c -Lnewer-definition/share/nested -l:libfixture.so.1 '-Wl,-rpath,$ORIGIN/../lib' -o newer-requirement/bin/tool
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -o newer-requirement/lib/libfixture.so.1
mkdir -p abi-link newer-abi/bin newer-abi/lib
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -Wl,--version-script=newer-abi.map -o abi-link/libfixture.so.1
cc main.c -Labi-link -l:libfixture.so.1 '-Wl,-rpath,$ORIGIN/../lib' -o newer-abi/bin/tool
cp newer-requirement/lib/libfixture.so.1 newer-abi/lib/
printf '%s\n' 'int main(void) { return 0; }' > static.c
cc -static static.c -o static/bin/tool
"#,
    )?;
    let output = StdCommand::new(&build)
        .env("PV_TEST_ROOT", tempdir.path())
        .output()?;
    assert!(
        output.status.success(),
        "ELF fixture compilation failed: {}",
        command_output_debug(&output)
    );

    let (native_platform, other_platform, native_arch, other_arch) =
        if cfg!(target_arch = "aarch64") {
            ("linux-arm64", "linux-amd64", "aarch64", "x86_64")
        } else {
            ("linux-amd64", "linux-arm64", "x86_64", "aarch64")
        };
    let mut results = Vec::new();
    for (scenario, platform, expected_success) in [
        ("valid", native_platform, true),
        ("legacy-rpath", native_platform, true),
        ("static", native_platform, true),
        ("static", other_platform, false),
        ("absolute-rpath", native_platform, false),
        ("missing-library", native_platform, false),
        ("newer-definition", native_platform, false),
        ("newer-requirement", native_platform, false),
        ("newer-abi", native_platform, false),
    ] {
        let root = tempdir.path().join(scenario);
        let mut command = StdCommand::new("/bin/sh");
        command
            .args([
                "-ec",
                r#". "$PV_TEST_COMMON_SH"
pv_recipe_validate_elf_tree "$PV_TEST_ARTIFACT_ROOT" "$PV_TEST_PLATFORM"
"#,
            ])
            .env("PV_TEST_COMMON_SH", &common)
            .env("PV_TEST_ARTIFACT_ROOT", &root)
            .env("PV_TEST_PLATFORM", platform);
        let output = command.output()?;
        assert_eq!(
            output.status.success(),
            expected_success,
            "{scenario} ({platform}): {}",
            command_output_debug(&output)
        );
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr)?
            .replace(tempdir.path().as_str(), "<tmp>")
            .replace(native_platform, "<native-platform>")
            .replace(other_platform, "<other-platform>")
            .replace(native_arch, "<native-arch>")
            .replace(other_arch, "<other-arch>");
        results.push((scenario, expected_success, error));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn common_recipe_helper_ad_hoc_signs_macho_files() -> Result<()> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let artifact_lib = artifact_root.join("lib");
    let sign_log = tempdir.path().join("codesign.log");
    let harness = tempdir.path().join("sign-harness.sh");
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");

    create_dir_all(&fake_bin)?;
    create_dir_all(&artifact_bin)?;
    create_dir_all(&artifact_lib)?;
    write_file(&artifact_bin.join("mysql"), "mach-o fixture\n")?;
    write_file(&artifact_bin.join("mysqladmin"), "mach-o fixture\n")?;
    write_file(&artifact_bin.join("README"), "plain text\n")?;
    write_file(
        &artifact_lib.join("libmysqlclient.dylib"),
        "mach-o fixture\n",
    )?;
    write_file(&sign_log, "")?;
    write_fake_signing_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_codesign(&fake_bin.join("codesign"))?;
    write_executable(
        &harness,
        r#"#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$PV_TEST_COMMON_SH"
pv_recipe_ad_hoc_sign_macho_tree "$PV_TEST_ARTIFACT_ROOT"
"#,
    )?;

    let output = StdCommand::new(&harness)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_TEST_ARTIFACT_ROOT", &artifact_root)
        .env("PV_TEST_CODESIGN_LOG", &sign_log)
        .env("PV_TEST_COMMON_SH", &common)
        .output()?;

    assert!(
        output.status.success(),
        "signing helper failed: {}",
        command_output_debug(&output)
    );
    let mut signed_files = read_file(&sign_log)?
        .lines()
        .map(|line| line.replace(tempdir.path().as_str(), "<tmp>"))
        .collect::<Vec<_>>();
    signed_files.sort();
    assert_debug_snapshot!(signed_files);

    Ok(())
}

#[test]
fn common_recipe_helper_removes_only_unmanaged_macho_rpaths() -> Result<()> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let deleted_rpath_log = tempdir.path().join("deleted-rpaths.log");
    let removed_rpaths_log = tempdir.path().join("removed-rpaths.log");
    let install_name_log = tempdir.path().join("install-name.log");
    let harness = tempdir.path().join("rpath-harness.sh");
    let build_prefix = tempdir.path().join("build/openssl/lib");
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");

    create_dir_all(&fake_bin)?;
    create_dir_all(&artifact_bin)?;
    write_file(&artifact_bin.join("postgres"), "mach-o fixture\n")?;
    write_file(&deleted_rpath_log, "")?;
    write_file(&removed_rpaths_log, "")?;
    write_file(&install_name_log, "")?;
    write_fake_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_install_name_tool(&fake_bin.join("install_name_tool"))?;
    write_executable(
        &harness,
        r#"#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$PV_TEST_COMMON_SH"
pv_recipe_cleanup_macho_rpaths_tree "$PV_TEST_ARTIFACT_ROOT"
"#,
    )?;

    let mut command = StdCommand::new(&harness);
    command
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_TEST_ARTIFACT_ROOT", &artifact_root)
        .env("PV_TEST_COMMON_SH", &common)
        .env("PV_TEST_DELETED_RPATH_LOG", &deleted_rpath_log)
        .env("PV_TEST_INSTALL_NAME_LOG", &install_name_log)
        .env("PV_TEST_REMOVED_RPATHS_LOG", &removed_rpaths_log);
    let output = command
        .env(
            "PV_TEST_MACHO_RPATHS",
            format!("{build_prefix}\n@loader_path/../lib"),
        )
        .output()?;

    assert!(
        output.status.success(),
        "Mach-O rpath cleanup failed: {}",
        command_output_debug(&output)
    );
    let normalized_log = read_file(&deleted_rpath_log)?.replace(tempdir.path().as_str(), "<tmp>");
    assert_debug_snapshot!(normalized_log);

    write_file(&deleted_rpath_log, "")?;
    let output = command.env("PV_TEST_MACHO_RPATHS", "").output()?;

    assert!(
        output.status.success(),
        "Mach-O cleanup without rpaths failed: {}",
        command_output_debug(&output)
    );
    assert_eq!(read_file(&deleted_rpath_log)?, "");

    Ok(())
}

#[test]
fn common_recipe_helper_rewrites_nested_macho_install_names() -> Result<()> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let artifact_lib = artifact_root.join("lib");
    let artifact_plugin = artifact_lib.join("plugin");
    let artifact_postgresql = artifact_lib.join("postgresql");
    let openssl_prefix = tempdir.path().join("openssl@3");
    let install_name_log = tempdir.path().join("install-name.log");
    let harness = tempdir.path().join("rewrite-harness.sh");
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");

    create_dir_all(&fake_bin)?;
    create_dir_all(&artifact_bin)?;
    create_dir_all(&artifact_lib)?;
    create_dir_all(&artifact_plugin)?;
    create_dir_all(&artifact_postgresql)?;
    write_file(&artifact_bin.join("mysql"), "mach-o fixture\n")?;
    write_file(
        &artifact_lib.join("libmysqlclient.dylib"),
        "mach-o fixture\n",
    )?;
    write_file(&artifact_lib.join("libssl.3.dylib"), "mach-o fixture\n")?;
    write_file(&artifact_plugin.join("auth.so"), "mach-o fixture\n")?;
    write_file(
        &artifact_postgresql.join("extension.so"),
        "mach-o fixture\n",
    )?;
    write_file(&install_name_log, "")?;
    write_fake_install_name_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_install_name_tool(&fake_bin.join("install_name_tool"))?;
    write_executable(
        &harness,
        r#"#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$PV_TEST_COMMON_SH"
rewrite_macho_install_names "$PV_TEST_ARTIFACT_ROOT" "$PV_TEST_INSTALL_DIR" "$PV_TEST_OPENSSL_PREFIX"
"#,
    )?;

    let install_dir = "/opt/pv-mysql";
    let output = StdCommand::new(&harness)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_TEST_ARTIFACT_ROOT", &artifact_root)
        .env("PV_TEST_COMMON_SH", &common)
        .env("PV_TEST_INSTALL_DIR", install_dir)
        .env("PV_TEST_INSTALL_NAME_LOG", &install_name_log)
        .env("PV_TEST_OPENSSL_PREFIX", &openssl_prefix)
        .output()?;

    assert!(
        output.status.success(),
        "rewrite helper failed: {}",
        command_output_debug(&output)
    );

    let mut rewrites = read_file(&install_name_log)?
        .lines()
        .map(|line| {
            line.replace(tempdir.path().as_str(), "<tmp>")
                .replace(install_dir, "<install>")
        })
        .collect::<Vec<_>>();
    rewrites.sort();
    assert_debug_snapshot!(rewrites);

    Ok(())
}

#[test]
fn common_recipe_helper_fails_when_signing_one_macho_file_fails() -> Result<()> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let sign_count = tempdir.path().join("codesign.count");
    let harness = tempdir.path().join("sign-fail-harness.sh");
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");

    create_dir_all(&fake_bin)?;
    create_dir_all(&artifact_bin)?;
    write_file(&artifact_bin.join("mysql"), "mach-o fixture\n")?;
    write_file(&artifact_bin.join("mysqladmin"), "mach-o fixture\n")?;
    write_fake_signing_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_first_call_failing_codesign(&fake_bin.join("codesign"))?;
    write_file(&sign_count, "0\n")?;
    write_executable(
        &harness,
        r#"#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$PV_TEST_COMMON_SH"
pv_recipe_ad_hoc_sign_macho_tree "$PV_TEST_ARTIFACT_ROOT"
"#,
    )?;

    let output = StdCommand::new(&harness)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_TEST_ARTIFACT_ROOT", &artifact_root)
        .env("PV_TEST_CODESIGN_COUNT", &sign_count)
        .env("PV_TEST_COMMON_SH", &common)
        .output()?;

    assert!(
        !output.status.success(),
        "signing helper should fail on the first failed file: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn common_recipe_helper_fails_when_install_name_rewrite_fails() -> Result<()> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let artifact_root = tempdir.path().join("artifact");
    let artifact_lib = artifact_root.join("lib");
    let install_name_count = tempdir.path().join("install-name.count");
    let harness = tempdir.path().join("rewrite-fail-harness.sh");
    let common =
        Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/common.sh");

    create_dir_all(&fake_bin)?;
    create_dir_all(&artifact_lib)?;
    write_file(&artifact_lib.join("liba.dylib"), "mach-o fixture\n")?;
    write_file(&artifact_lib.join("libz.dylib"), "mach-o fixture\n")?;
    write_fake_rewrite_failure_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_first_call_failing_install_name_tool(&fake_bin.join("install_name_tool"))?;
    write_file(&install_name_count, "0\n")?;
    write_executable(
        &harness,
        r#"#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$PV_TEST_COMMON_SH"
rewrite_macho_install_names "$PV_TEST_ARTIFACT_ROOT" "$PV_TEST_INSTALL_DIR"
"#,
    )?;

    let output = StdCommand::new(&harness)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_TEST_ARTIFACT_ROOT", &artifact_root)
        .env("PV_TEST_COMMON_SH", &common)
        .env("PV_TEST_INSTALL_DIR", "/opt/pv-mysql")
        .env("PV_TEST_INSTALL_NAME_COUNT", &install_name_count)
        .output()?;

    assert!(
        !output.status.success(),
        "rewrite helper should fail on the first failed file: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn mysql_smoke_uses_tcp_readiness_and_select() -> Result<()> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let command_bin = tempdir.path().join("commands");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&command_bin)?;
    write_fake_mysql_server(&artifact_bin.join("mysqld"))?;
    write_fake_mysqladmin_requires_tcp(&artifact_bin.join("mysqladmin"))?;
    write_fake_mysql_requires_tcp(&artifact_bin.join("mysql"))?;
    write_executable(&command_bin.join("sleep"), "#!/bin/sh\nexit 0\n")?;

    let output = StdCommand::new(mysql_smoke_hook())
        .arg(&artifact_root)
        .env(
            "PATH",
            format!("{command_bin}:/usr/bin:/bin:/usr/sbin:/sbin"),
        )
        .output()?;

    assert!(
        output.status.success(),
        "MySQL smoke should validate TCP readiness and SELECT 1: {}",
        command_output_debug(&output)
    );

    Ok(())
}

#[test]
fn postgres_dependency_cache_contract_is_exact_and_track_independent() -> Result<()> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let compiler = fake_bin.join("clang");
    let workspace_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dependency_script =
        workspace_root.join("release/artifacts/recipes/postgres/dependencies.sh");

    create_dir_all(&fake_bin)?;
    write_fake_compiler(&compiler)?;
    write_fake_uname(&fake_bin.join("uname"))?;
    write_fake_xcrun(&fake_bin.join("xcrun"))?;
    write_fake_xcodebuild(&fake_bin.join("xcodebuild"))?;
    write_fake_codesign(&fake_bin.join("codesign"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_install_name_tool(&fake_bin.join("install_name_tool"))?;
    write_fake_lipo(&fake_bin.join("lipo"))?;
    write_fake_otool(&fake_bin.join("otool"))?;

    let run_describe = |track: &str,
                        platform: &str,
                        architecture: &str,
                        cflags: &str,
                        work_dir: &Utf8Path|
     -> Result<Output> {
        Ok(StdCommand::new(&dependency_script)
            .arg("describe")
            .env("CC", &compiler)
            .env("CFLAGS", cflags)
            .env_remove("CPPFLAGS")
            .env_remove("LDFLAGS")
            .env_remove("SDKROOT")
            .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
            .env("PV_BUILD_JOBS", "2")
            .env("PV_POSTGRES_DEPENDENCY_WORK_DIR", work_dir)
            .env("PV_RECIPE_PLATFORM", platform)
            .env("PV_RECIPE_TRACK", track)
            .env("PV_TEST_COMPILER_PATH", &compiler)
            .env("PV_TEST_UNAME_ARCH", architecture)
            .output()?)
    };
    let cache_key = |output: &Output| -> Result<String> {
        assert!(
            output.status.success(),
            "dependency description failed: {}",
            command_output_debug(output)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("cache_key="))
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("dependency description omitted cache_key"))
    };

    let arm_17_work = tempdir.path().join("arm-17");
    let arm_17 = run_describe("17", "darwin-arm64", "arm64", "", &arm_17_work)?;
    let arm_18 = run_describe(
        "18",
        "darwin-arm64",
        "arm64",
        "",
        &tempdir.path().join("arm-18"),
    )?;
    let arm_optimized = run_describe(
        "17",
        "darwin-arm64",
        "arm64",
        "-O2",
        &tempdir.path().join("arm-optimized"),
    )?;
    let intel = run_describe(
        "17",
        "darwin-amd64",
        "x86_64",
        "",
        &tempdir.path().join("intel"),
    )?;
    let multiline_flags = run_describe(
        "17",
        "darwin-arm64",
        "arm64",
        "-O2\ncppflags=-Iinvalid",
        &tempdir.path().join("multiline-flags"),
    )?;

    let arm_17_key = cache_key(&arm_17)?;
    assert_eq!(arm_17_key, cache_key(&arm_18)?);
    assert_ne!(arm_17_key, cache_key(&arm_optimized)?);
    assert_ne!(arm_17_key, cache_key(&intel)?);
    assert!(arm_17_key.starts_with("postgres-openssl-v1-darwin-arm64-"));
    assert!(!multiline_flags.status.success());
    assert!(
        String::from_utf8_lossy(&multiline_flags.stderr)
            .contains("Postgres dependency build contract values must be single-line")
    );

    let contract_path = arm_17_work.join("openssl-contract.txt");
    assert_eq!(
        arm_17_key,
        format!(
            "postgres-openssl-v1-darwin-arm64-{}",
            file_sha256(&contract_path)?
        )
    );
    let common_script_sha256 =
        file_sha256(&workspace_root.join("release/artifacts/recipes/common.sh"))?;
    let dependencies_script_sha256 = file_sha256(&dependency_script)?;
    let contract = read_file(&contract_path)?
        .replace(compiler.as_str(), "<compiler>")
        .replace(&common_script_sha256, "<common-script>")
        .replace(&dependencies_script_sha256, "<dependencies-script>");
    assert_snapshot!(contract, @r#"
    format=1
    source_version=3.5.8
    source_url=https://github.com/openssl/openssl/releases/download/openssl-3.5.8/openssl-3.5.8.tar.gz
    source_sha256=a8f84a39918ec6415ce765d9b429d313ba97b8143169c172e734b9514464f5b2
    platform=darwin-arm64
    architecture=arm64
    sdk_version=15.5
    sdk_path=/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX15.5.sdk
    sdk_root=/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX15.5.sdk
    deployment_target=13.0
    compiler_path=<compiler>
    compiler_version=Apple clang version 17.0.0 (clang-1700.0.13.5)
    xcode_version=Xcode 16.4
    xcode_build_version=Build version 16F6
    configure_target=darwin64-arm64-cc
    configure_flags=no-tests
    openssl_dir=/etc/ssl
    common_script_sha256=<common-script>
    dependencies_script_sha256=<dependencies-script>
    cflags=
    cppflags=
    ldflags=-Wl,-headerpad_max_install_names
    build_jobs=2
    "#);

    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn postgres_linux_dependency_contract_uses_native_toolchain() -> Result<()> {
    let tempdir = tempdir()?;
    let workspace_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dependencies = workspace_root.join("release/artifacts/recipes/postgres/dependencies.sh");
    let (platform, other_platform, architecture) = if cfg!(target_arch = "aarch64") {
        ("linux-arm64", "linux-amd64", "aarch64")
    } else {
        ("linux-amd64", "linux-arm64", "x86_64")
    };
    let describe = |track: &str, target: &str, cflags: &str, directory: &str| {
        StdCommand::new(&dependencies)
            .arg("describe")
            .env("CC", "cc")
            .env("CFLAGS", cflags)
            .env_remove("CPPFLAGS")
            .env_remove("LDFLAGS")
            .env_remove("SDKROOT")
            .env_remove("MACOSX_DEPLOYMENT_TARGET")
            .env("PV_RECIPE_PLATFORM", target)
            .env("PV_RECIPE_TRACK", track)
            .env("PV_BUILD_JOBS", "2")
            .env(
                "PV_POSTGRES_DEPENDENCY_WORK_DIR",
                tempdir.path().join(directory),
            )
            .output()
    };
    let first = describe("17", platform, "", "first")?;
    assert!(
        first.status.success(),
        "native dependency description failed: {}",
        command_output_debug(&first)
    );
    let next_track = describe("18", platform, "", "next-track")?;
    assert!(next_track.status.success());
    assert_eq!(first.stdout, next_track.stdout);
    let changed_flags = describe("17", platform, "-O2", "changed-flags")?;
    assert!(changed_flags.status.success());
    assert_ne!(first.stdout, changed_flags.stdout);
    let wrong_cpu = describe("17", other_platform, "", "wrong-cpu")?;
    assert!(!wrong_cpu.status.success());
    assert!(!path_exists(
        &tempdir.path().join("wrong-cpu/openssl-contract.txt")
    ));

    let contract_path = tempdir.path().join("first/openssl-contract.txt");
    let contract = read_file(&contract_path)?;
    let description = String::from_utf8(first.stdout)?;
    let expected_cache_key = format!(
        "cache_key=postgres-openssl-v1-{platform}-{}",
        file_sha256(&contract_path)?
    );
    assert_eq!(
        description.lines().next(),
        Some(expected_cache_key.as_str())
    );
    let mut normalized = Vec::new();
    for line in contract.lines() {
        if let Some((key, value)) = line.split_once('=')
            && matches!(key, "compiler_path" | "compiler_version" | "libc_version")
        {
            assert!(!value.is_empty(), "missing native toolchain value: {key}");
            normalized.push(format!("{key}=<{key}>"));
        } else if line.starts_with("common_script_sha256=") {
            assert_eq!(
                line,
                format!(
                    "common_script_sha256={}",
                    file_sha256(&workspace_root.join("release/artifacts/recipes/common.sh"))?
                )
            );
            normalized.push("common_script_sha256=<common-script>".to_string());
        } else if line.starts_with("dependencies_script_sha256=") {
            assert_eq!(
                line,
                format!("dependencies_script_sha256={}", file_sha256(&dependencies)?)
            );
            normalized.push("dependencies_script_sha256=<dependencies-script>".to_string());
        } else {
            normalized.push(
                line.replace(platform, "<native-platform>")
                    .replace(architecture, "<native-arch>"),
            );
        }
    }
    assert_snapshot!(normalized.join("\n"));
    Ok(())
}

#[test]
fn postgres_smoke_uses_pv_auth_and_validates_supplied_extensions() -> Result<()> {
    let (initdb_log, pg_ctl_log, psql_log, _) = run_postgres_smoke_fixture("darwin-arm64", false)?;
    let extension_catalog = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/postgres/catalogs/17.txt");
    let expected_extension_creates = read_file(&extension_catalog)?
        .lines()
        .filter(|extension| !extension.is_empty() && *extension != "plpgsql")
        .count();
    let extension_creates = psql_log
        .lines()
        .filter(|line| line.starts_with("CREATE EXTENSION"))
        .count();

    assert_eq!(extension_creates, expected_extension_creates);
    assert!(psql_log.contains("CREATE EXTENSION earthdistance CASCADE"));
    assert!(psql_log.contains("gin_trgm_ops"));
    assert!(psql_log.contains("gen_salt('md5')"));
    assert!(psql_log.contains("cipher-algo=aes256"));
    assert!(psql_log.contains("NOT ssl_is_used()"));
    let bootstrap_summary = format!(
        "initdb_username_pv_root={}\ninitdb_password_file={}\ninitdb_host_scram={}\ninitdb_local_trust={}\nlisten_tcp={}\nunix_sockets_disabled={}\nstarts={}\nstops={}",
        initdb_log.contains("[--username][pv_root]"),
        initdb_log.contains("[--pwfile]"),
        initdb_log.contains("[--auth-host][scram-sha-256]"),
        initdb_log.contains("[--auth-local][trust]"),
        pg_ctl_log.contains("[listen_addresses = '127.0.0.1']"),
        pg_ctl_log.contains("[unix_socket_directories = '']"),
        pg_ctl_log.matches("action=start").count(),
        pg_ctl_log.matches("action=stop").count(),
    );
    assert_debug_snapshot!(bootstrap_summary);

    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn postgres_linux_smoke_validates_elf_before_initializing_database() -> Result<()> {
    let platform = if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-amd64"
    };
    let mut results = Vec::new();
    for invalid_elf in [false, true] {
        let (initdb, pg_ctl, psql, error) = run_postgres_smoke_fixture(platform, invalid_elf)?;
        assert_eq!(initdb.is_empty(), invalid_elf);
        assert_eq!(pg_ctl.is_empty(), invalid_elf);
        assert_eq!(psql.is_empty(), invalid_elf);
        results.push((
            invalid_elf,
            pg_ctl.matches("action=start").count(),
            pg_ctl.matches("action=stop").count(),
            psql.lines()
                .filter(|line| line.starts_with("CREATE EXTENSION"))
                .count(),
            error,
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn postgres_build_recipe_packages_restore_tools_and_supplied_extensions() -> Result<()> {
    let run = run_postgres_build_recipe_smoke(false)?;

    assert!(
        run.output.status.success(),
        "Postgres build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.archive_exists,
        "Postgres archive missing under {}",
        run.out_dir
    );
    assert_eq!(
        run.validate_log,
        "archive=postgres-17.12-pv1-darwin-arm64.tar.gz record=postgres-17.12-pv1-darwin-arm64.json smoke=smoke.sh\n"
    );
    assert!(run.configure_log.contains("[--with-ssl=openssl]"));
    assert!(run.make_log.contains("make=[-j][1][world-bin][pkglibdir="));
    assert!(run.make_log.contains("/install/lib/postgresql]"));
    assert!(run.make_log.contains("make=[install-world-bin][pkglibdir="));
    assert!(run.openssl_build_log.contains("openssldir=/etc/ssl"));
    assert!(
        run.openssl_build_log
            .contains("ldflags=-Wl,-headerpad_max_install_names")
    );
    assert!(
        run.record_arguments_log
            .contains("[--license-file][OPENSSL-LICENSE]")
    );
    assert!(
        run.record_arguments_log
            .contains("[--notice-file][THIRD-PARTY-NOTICES]")
    );
    assert!(run.deleted_rpaths_log.contains("openssl-3.5.8/lib"));
    assert!(run.codesign_log.contains("lib/postgresql/pgcrypto.dylib"));
    assert!(!run.codesign_log.contains("libpgcommon.a"));

    let archive_entries = run.archive_entries.join("\n");
    for relative_path in [
        "bin/pg_dump",
        "bin/pg_restore",
        "lib/libcrypto.3.dylib",
        "lib/libssl.3.dylib",
        "lib/postgresql/pg_trgm.dylib",
        "lib/postgresql/pgcrypto.dylib",
        "lib/postgresql/sslinfo.dylib",
        "lib/postgresql/vector.dylib",
        "share/extension/pg_trgm.control",
        "share/extension/pgcrypto.control",
        "share/extension/sslinfo.control",
        "share/extension/vector.control",
        "OPENSSL-LICENSE",
        "ZLIB-LICENSE",
        "PGVECTOR-LICENSE",
        "THIRD-PARTY-NOTICES",
    ] {
        assert!(
            archive_entries.contains(relative_path),
            "Postgres archive is missing {relative_path}: {archive_entries}"
        );
    }

    let record: Value = serde_json::from_str(
        run.record_json
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Postgres release record was not written"))?,
    )?;
    assert_debug_snapshot!(record["provenance"]["source_inputs"]);

    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn postgres_linux_build_packages_relocatable_elf_and_rejects_newer_glibc() -> Result<()> {
    let platform = if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-amd64"
    };
    let mut results = Vec::new();
    for invalid_elf in [false, true] {
        let run = run_postgres_build_recipe_smoke_with_options(PostgresBuildRecipeOptions {
            platform,
            invalid_elf,
            ..PostgresBuildRecipeOptions::default()
        })?;
        assert_eq!(
            run.output.status.success(),
            !invalid_elf,
            "invalid_elf={invalid_elf}: {}",
            command_output_debug(&run.output)
        );
        assert_eq!(run.archive_exists, !invalid_elf);
        assert_eq!(run.record_json.is_some(), !invalid_elf);
        assert_eq!(run.validate_log.is_empty(), invalid_elf);
        assert!(run.codesign_log.is_empty());
        let mut libraries = run
            .archive_entries
            .iter()
            .filter(|entry| entry.contains("/lib/") && !entry.ends_with('/'))
            .map(|entry| entry.replace(platform, "<native-platform>"))
            .collect::<Vec<_>>();
        libraries.sort();
        results.push((
            invalid_elf,
            run.validate_log.replace(platform, "<native-platform>"),
            libraries,
            String::from_utf8(run.output.stderr)?
                .replace(&run.out_dir, "<out>")
                .replace(platform, "<native-platform>"),
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn postgres_build_recipe_rejects_catalog_drift_before_archiving() -> Result<()> {
    let run = run_postgres_build_recipe_smoke(true)?;

    assert!(
        !run.output.status.success(),
        "Postgres build unexpectedly accepted a mismatched extension catalog"
    );
    assert!(!run.archive_exists);
    assert!(run.record_json.is_none());
    assert_eq!(run.validate_log, "");
    assert!(
        String::from_utf8_lossy(&run.output.stderr)
            .contains("Postgres supplied extension catalog does not match track 17")
    );

    Ok(())
}

#[test]
fn postgres_build_recipe_rejects_reused_dependency_contract_mismatch() -> Result<()> {
    let run = run_postgres_build_recipe_smoke_with_options(PostgresBuildRecipeOptions {
        mismatch_openssl_contract: true,
        reuse_openssl_bundle: true,
        ..PostgresBuildRecipeOptions::default()
    })?;

    assert!(
        !run.output.status.success(),
        "Postgres build unexpectedly accepted a mismatched OpenSSL contract"
    );
    assert!(
        String::from_utf8_lossy(&run.output.stderr)
            .contains("reusable OpenSSL bundle does not match the expected build contract"),
        "unexpected Postgres failure: {}",
        command_output_debug(&run.output)
    );
    assert_eq!(run.configure_log, "");
    assert!(!run.archive_exists);

    Ok(())
}

#[test]
fn postgres_build_recipe_rejects_mismatched_handed_off_contract() -> Result<()> {
    let run = run_postgres_build_recipe_smoke_with_options(PostgresBuildRecipeOptions {
        corrupt_producer_contract: true,
        reuse_openssl_bundle: true,
        use_producer_contract: true,
        ..PostgresBuildRecipeOptions::default()
    })?;

    assert!(!run.output.status.success());
    assert!(
        String::from_utf8_lossy(&run.output.stderr)
            .contains("reusable OpenSSL bundle does not match the expected build contract")
    );
    assert_eq!(run.configure_log, "");

    Ok(())
}

#[test]
fn postgres_build_recipe_rejects_corrupted_source_cache() -> Result<()> {
    let run = run_postgres_build_recipe_smoke_with_options(PostgresBuildRecipeOptions {
        corrupt_postgres_source_cache: true,
        reuse_openssl_bundle: true,
        ..PostgresBuildRecipeOptions::default()
    })?;

    assert!(!run.output.status.success());
    assert!(String::from_utf8_lossy(&run.output.stderr).contains("checksum mismatch"));
    assert_eq!(run.configure_log, "");
    assert!(!run.archive_exists);

    Ok(())
}

#[test]
fn postgres_build_recipe_rejects_invalid_reused_dependency_bundle() -> Result<()> {
    let run = run_postgres_build_recipe_smoke_with_options(PostgresBuildRecipeOptions {
        corrupt_openssl_bundle: true,
        reuse_openssl_bundle: true,
        ..PostgresBuildRecipeOptions::default()
    })?;

    let dependency_output = run
        .dependency_output
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("reusable dependency build did not run"))?;
    assert!(
        dependency_output.status.success(),
        "OpenSSL dependency fixture build failed: {}",
        command_output_debug(dependency_output)
    );
    assert!(
        !run.output.status.success(),
        "Postgres build unexpectedly accepted an invalid OpenSSL bundle"
    );
    assert!(String::from_utf8_lossy(&run.output.stderr).contains("OpenSSL headers not found"));
    assert_eq!(run.configure_log, "");
    assert!(!run.archive_exists);

    Ok(())
}

#[test]
fn mysql_build_recipe_builds_openssl_prefix_for_cmake() -> Result<()> {
    let run = run_mysql_build_recipe_smoke()?;

    assert!(
        run.output.status.success(),
        "MySQL build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.archive_exists,
        "MySQL archive should be written after CMake build and archive validation"
    );
    assert!(run.record_json.is_some(), "MySQL record was not written");
    assert_eq!(
        run.validate_log,
        "archive=mysql-8.4.9-pv1-darwin-arm64.tar.gz record=mysql-8.4.9-pv1-darwin-arm64.json smoke=smoke.sh\n"
    );
    let cmake_log = run.cmake_log.replace(&run.openssl_prefix, "<openssl>");
    let cmake_log = cmake_log.replace(&run.bison_executable, "<bison>");
    let openssl_build_log = run
        .openssl_build_log
        .replace(&run.openssl_prefix, "<openssl>");
    assert!(
        openssl_build_log.contains("configure-target=darwin64-arm64-cc deployment=13.0"),
        "MySQL recipe should configure its OpenSSL dependency for arm64 macOS 13: {openssl_build_log}"
    );
    assert!(
        openssl_build_log.contains("make=[-j][1]"),
        "MySQL recipe should build OpenSSL before configuring MySQL: {openssl_build_log}"
    );
    assert!(
        openssl_build_log.contains("make=[install_sw]"),
        "MySQL recipe should install the recipe-built OpenSSL prefix before configuring MySQL: {openssl_build_log}"
    );
    assert!(
        openssl_build_log.contains("openssldir=<openssl>/ssl"),
        "MySQL recipe should preserve its private OpenSSL directory: {openssl_build_log}"
    );
    assert!(
        cmake_log.contains("[-DWITH_SSL=<openssl>]"),
        "MySQL CMake invocation should use the recipe-built OpenSSL prefix: {cmake_log}"
    );
    assert!(
        !cmake_log.contains("OPENSSL_USE_STATIC_LIBS"),
        "MySQL CMake invocation should let WITH_SSL select the recipe-built OpenSSL libraries: {cmake_log}"
    );
    assert!(
        cmake_log.contains("[-DBISON_EXECUTABLE=<bison>]"),
        "MySQL CMake invocation should use a Homebrew Bison executable: {cmake_log}"
    );
    assert!(
        !cmake_log.contains("[-DWITH_SSL=bundled]"),
        "MySQL 8.4 rejects WITH_SSL=bundled: {cmake_log}"
    );
    assert_debug_snapshot!(mysql_record_source_inputs(&run)?, @r#"
    Array [
        Object {
            "name": String("openssl"),
            "source_sha256": String("ae8fb74173066e791044f26e58c3d089b261b2170e47efe43bb2fc56fc8cc85c"),
            "source_url": String("https://sources.example.test/openssl.tar.gz"),
        },
    ]
    "#);

    Ok(())
}

#[test]
fn mysql_build_recipe_prunes_broken_optional_plugin_symlinks() -> Result<()> {
    let run = run_mysql_build_recipe_smoke_with_options(MysqlBuildRecipeOptions {
        install_broken_plugin_symlink: true,
        ..MysqlBuildRecipeOptions::default()
    })?;

    assert!(
        run.output.status.success(),
        "MySQL build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.archive_exists,
        "MySQL archive should still be written when an optional plugin symlink is broken"
    );

    Ok(())
}

#[test]
fn mysql_80_build_recipe_records_boost_source_input() -> Result<()> {
    let run = run_mysql_build_recipe_smoke_with_options(MysqlBuildRecipeOptions {
        track: "8.0",
        upstream_version: "8.0.46",
        ..MysqlBuildRecipeOptions::default()
    })?;

    assert!(
        run.output.status.success(),
        "MySQL 8.0 build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert_debug_snapshot!(mysql_record_source_inputs(&run)?);

    Ok(())
}

#[test]
fn mysql_build_recipe_rejects_unknown_broken_symlinks() -> Result<()> {
    let run = run_mysql_build_recipe_smoke_with_options(MysqlBuildRecipeOptions {
        install_broken_required_symlink: true,
        ..MysqlBuildRecipeOptions::default()
    })?;

    assert!(
        !run.output.status.success(),
        "MySQL build recipe should reject unknown broken symlinks: {}",
        command_output_debug(&run.output)
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(
        stderr.contains("broken MySQL install symlink"),
        "MySQL build recipe should report the broken symlink path: {stderr}"
    );
    assert!(
        !run.archive_exists,
        "MySQL archive should not be written after an unknown broken symlink"
    );

    Ok(())
}

#[test]
fn backing_build_recipes_ad_hoc_sign_macho_payloads() -> Result<()> {
    let mut summaries = Vec::new();
    for recipe in BackingBuildRecipe::all() {
        let run = run_backing_build_recipe_payload_smoke(recipe, false)?;
        assert!(
            run.output.status.success(),
            "{} build recipe failed: {}",
            recipe.resource,
            command_output_debug(&run.output)
        );
        assert!(
            run.archive_exists,
            "{} build recipe did not write an archive",
            recipe.resource
        );
        assert!(
            run.record_json.is_some(),
            "{} build recipe did not write a record",
            recipe.resource
        );
        let expected_signed_files = recipe
            .signed_files
            .iter()
            .map(|file_name| (*file_name).to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            run.signed_files, expected_signed_files,
            "{} build recipe did not ad-hoc sign the expected payloads",
            recipe.resource
        );
        summaries.push((
            recipe.resource,
            run.signed_files,
            run.validate_log.replace(&run.out_dir, "<out>"),
        ));
    }

    assert_debug_snapshot!(summaries);

    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn linux_build_recipes_validate_elf_before_final_outputs() -> Result<()> {
    let mut summaries = Vec::new();
    for mut recipe in BackingBuildRecipe::all() {
        recipe.platform = if cfg!(target_arch = "aarch64") {
            "linux-arm64"
        } else {
            "linux-amd64"
        };
        for invalid_rpath in [false, true] {
            let run = run_backing_build_recipe_payload_smoke(recipe, invalid_rpath)?;
            assert_eq!(
                run.output.status.success(),
                !invalid_rpath,
                "{} invalid_rpath={invalid_rpath}: {}",
                recipe.resource,
                command_output_debug(&run.output)
            );
            assert_eq!(run.archive_exists, !invalid_rpath);
            assert_eq!(run.record_json.is_some(), !invalid_rpath);
            assert!(run.signed_files.is_empty());
            assert_eq!(run.validate_log.is_empty(), invalid_rpath);
            summaries.push((
                recipe.resource,
                invalid_rpath,
                run.validate_log
                    .replace(&run.out_dir, "<out>")
                    .replace(recipe.platform, "<native-platform>"),
                String::from_utf8(run.output.stderr)?
                    .replace(&run.out_dir, "<out>")
                    .replace(recipe.platform, "<native-platform>"),
            ));
        }
    }
    assert_debug_snapshot!(summaries);
    Ok(())
}

#[test]
fn php_build_smoke_rejects_unexpected_macho_architecture() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        lipo_archs: "x86_64",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_pair_build_smoke_passes_per_resource_metadata_to_archive_validation() -> Result<()> {
    let run = run_php_build_recipe_smoke()?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert_eq!(
        run.validate_log,
        "archive=php-8.4.20-pv1-darwin-arm64.tar.gz record=php-8.4.20-pv1-darwin-arm64.json upstream=8.4.20 php=8.4.20 expected=json deployment=13.0\n\
archive=frankenphp-8.4.20-frankenphp1.12.3-pv1-darwin-arm64.tar.gz record=frankenphp-8.4.20-frankenphp1.12.3-pv1-darwin-arm64.json upstream=8.4.20-frankenphp1.12.3 php=8.4.20 expected=json deployment=13.0\n"
    );

    Ok(())
}

#[test]
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn php_linux_pair_exports_symbols_for_relocated_modules_and_rejects_newer_glibc() -> Result<()> {
    let platform = if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-amd64"
    };
    let mut results = Vec::new();
    for invalid_elf in [false, true] {
        let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
            platform,
            invalid_elf,
            ..default_build_recipe_options()
        })?;
        assert_eq!(
            run.output.status.success(),
            !invalid_elf,
            "invalid_elf={invalid_elf}: {}",
            command_output_debug(&run.output)
        );
        assert_eq!(run.php_archive_exists, !invalid_elf);
        assert_eq!(run.frankenphp_archive_exists, !invalid_elf);
        assert_eq!(run.php_record_json.is_some(), !invalid_elf);
        assert_eq!(run.frankenphp_record_json.is_some(), !invalid_elf);
        assert_eq!(run.validate_log.is_empty(), invalid_elf);
        assert!(run.deleted_rpath_log.is_empty());
        let mut modules = Vec::new();
        for record in [&run.php_record_json, &run.frankenphp_record_json]
            .into_iter()
            .flatten()
        {
            let record: Value = serde_json::from_str(record)?;
            modules.push(record["php_extensions"].clone());
        }
        results.push((
            invalid_elf,
            modules,
            run.spc_log
                .replace(&run.out_dir, "<out>")
                .replace(platform, "<native-platform>"),
            run.validate_log.replace(platform, "<native-platform>"),
            String::from_utf8(run.output.stderr)?
                .replace(&run.out_dir, "<out>")
                .replace(platform, "<native-platform>"),
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn php_pair_build_smoke_rejects_frankenphp_archive_validation_without_final_outputs() -> Result<()>
{
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        validate_archive_failure_resource: "frankenphp",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.php_record_json.is_none(),
        "PHP record should not be written before the FrankenPHP archive is valid"
    );
    assert!(
        run.frankenphp_record_json.is_none(),
        "FrankenPHP record should not be written when its archive is invalid"
    );
    assert!(
        !run.php_archive_exists,
        "PHP archive should not be written before the FrankenPHP archive is valid"
    );
    assert!(
        !run.frankenphp_archive_exists,
        "FrankenPHP archive should not be written when its archive is invalid"
    );
    assert_eq!(
        String::from_utf8_lossy(&run.output.stdout),
        "",
        "archive paths should not be printed before both archives are valid"
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_build_smoke_rejects_newer_macho_minimum_os() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        macho_minos: "14.0",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_build_smoke_rejects_homebrew_linked_dylib() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        macho_libraries: "\t/opt/homebrew/opt/icu4c/lib/libicuuc.74.dylib (compatibility version 74.0.0, current version 74.2.0)",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_build_smoke_rejects_usr_local_linked_dylib() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        macho_libraries: "\t/usr/local/lib/libfoo.dylib (compatibility version 1.0.0, current version 1.0.0)",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_pair_build_smoke_rejects_homebrew_rpath_on_frankenphp_binary() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        frankenphp_macho_libraries: "\t@rpath/libphp.dylib (compatibility version 1.0.0, current version 1.0.0)",
        frankenphp_macho_rpaths: "/usr/local/opt/openssl@3/lib",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert!(
        run.php_record_json.is_none(),
        "PHP record should not be written before the FrankenPHP binary is valid"
    );
    assert!(
        !run.php_archive_exists,
        "PHP archive should not be written before the FrankenPHP binary is valid"
    );
    assert_eq!(
        run.validate_log, "",
        "archive validation should not run before both pair binaries are valid"
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_pair_build_smoke_rejects_runner_rpath_on_frankenphp_binary() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        frankenphp_macho_libraries: "\t@rpath/libphp.dylib (compatibility version 1.0.0, current version 1.0.0)",
        frankenphp_macho_rpaths: "/Users/runner/hostedtoolcache/php/lib",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run));

    Ok(())
}

#[test]
fn php_pair_build_smoke_removes_unmanaged_frankenphp_rpath_before_validation() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        frankenphp_macho_rpaths: "@loader_path/../lib\n/usr/local/lib",
        ..default_build_recipe_options()
    })?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    assert_eq!(run.deleted_rpath_log, "/usr/local/lib\n");
    assert!(
        run.frankenphp_archive_exists,
        "FrankenPHP archive should be written after the unmanaged rpath is removed"
    );

    Ok(())
}

#[test]
fn php_pair_build_smoke_removes_unmanaged_optional_extension_rpath_before_validation() -> Result<()>
{
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        extension_macho_rpaths: "@loader_path/../lib\n/usr/local/lib\n__PV_TEST_STATICPHP_BUILDROOT_LIB__",
        ..default_build_recipe_options()
    })?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );
    let removed_rpaths_log = run.removed_rpaths_log.replace(&run.out_dir, "<out>");
    assert!(
        removed_rpaths_log
            .contains("<out>/work/php-pair-8.4-darwin-arm64/php-8.4.20-pv1-darwin-arm64/lib/php/extensions/redis.so|/usr/local/lib"),
        "PHP optional redis module should have its stale rpath deleted: {removed_rpaths_log}"
    );
    assert!(
        removed_rpaths_log
            .contains("<out>/work/php-pair-8.4-darwin-arm64/php-8.4.20-pv1-darwin-arm64/lib/php/extensions/xdebug.so|/usr/local/lib"),
        "PHP optional xdebug module should have its stale rpath deleted: {removed_rpaths_log}"
    );
    assert!(
        removed_rpaths_log
            .contains("<out>/work/php-pair-8.4-darwin-arm64/php-8.4.20-pv1-darwin-arm64/lib/php/extensions/xdebug.so|<out>/work/php-pair-8.4-darwin-arm64/staticphp/buildroot/lib"),
        "PHP optional xdebug module should have its StaticPHP buildroot rpath deleted: {removed_rpaths_log}"
    );
    assert!(
        removed_rpaths_log
            .contains("<out>/work/php-pair-8.4-darwin-arm64/frankenphp-8.4.20-frankenphp1.12.3-pv1-darwin-arm64/lib/php/extensions/redis.so|/usr/local/lib"),
        "FrankenPHP optional redis module should have its stale rpath deleted: {removed_rpaths_log}"
    );
    assert!(
        removed_rpaths_log
            .contains("<out>/work/php-pair-8.4-darwin-arm64/frankenphp-8.4.20-frankenphp1.12.3-pv1-darwin-arm64/lib/php/extensions/xdebug.so|/usr/local/lib"),
        "FrankenPHP optional xdebug module should have its stale rpath deleted: {removed_rpaths_log}"
    );
    assert!(
        removed_rpaths_log
            .contains("<out>/work/php-pair-8.4-darwin-arm64/frankenphp-8.4.20-frankenphp1.12.3-pv1-darwin-arm64/lib/php/extensions/xdebug.so|<out>/work/php-pair-8.4-darwin-arm64/staticphp/buildroot/lib"),
        "FrankenPHP optional xdebug module should have its StaticPHP buildroot rpath deleted: {removed_rpaths_log}"
    );

    Ok(())
}

#[test]
fn php_pair_build_smoke_rejects_unmanaged_optional_extension_library() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        extension_macho_libraries: "\t/usr/local/lib/libfoo.dylib (compatibility version 1.0.0, current version 1.0.0)",
        ..default_build_recipe_options()
    })?;

    assert!(
        !run.output.status.success(),
        "build recipe unexpectedly succeeded: {}",
        command_output_debug(&run.output)
    );
    assert_eq!(
        run.validate_log, "",
        "archive validation should not run before optional extension Mach-O validation succeeds"
    );
    assert_debug_snapshot!(build_recipe_output_summary(&run), @r#"
    (
        false,
        Some(
            1,
        ),
        "",
        "error: <out>/work/php-pair-8.4-darwin-arm64/php-8.4.20-pv1-darwin-arm64/lib/php/extensions/redis.so Mach-O linked library references unmanaged runtime path /usr/local/lib/libfoo.dylib\n",
    )
    "#);

    Ok(())
}

#[test]
fn php_build_smoke_accepts_system_and_relative_macho_runtime_metadata() -> Result<()> {
    let run = run_php_build_recipe_smoke_with_options(BuildRecipeOptions {
        macho_libraries: "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1351.0.0)\n\t/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation (compatibility version 150.0.0, current version 2503.1.0)\n\t@rpath/libphp.dylib (compatibility version 1.0.0, current version 1.0.0)\n\t@loader_path/../lib/libz.dylib (compatibility version 1.0.0, current version 1.3.1)",
        macho_rpaths: "@loader_path\n@loader_path/../lib\n@executable_path\n@executable_path/../lib",
        ..default_build_recipe_options()
    })?;

    assert!(
        run.output.status.success(),
        "build recipe failed: {}",
        command_output_debug(&run.output)
    );

    Ok(())
}

fn summarize_result(result: pv_release::Result<()>) -> Result<(), ErrorSummary> {
    result.map_err(ErrorSummary::from)
}

struct BuildRecipeRun {
    out_dir: String,
    output: Output,
    php_record_json: Option<String>,
    frankenphp_record_json: Option<String>,
    php_notice: Option<String>,
    frankenphp_notice: Option<String>,
    spc_log: String,
    curl_log: String,
    validate_log: String,
    deleted_rpath_log: String,
    removed_rpaths_log: String,
    php_archive_exists: bool,
    frankenphp_archive_exists: bool,
}

struct ComposerBuildRecipeRun {
    out_dir: String,
    output: Output,
    record_json: Option<String>,
    curl_log: String,
    validate_log: String,
    platform_archive_exists: bool,
    legacy_archive_exists: bool,
}

struct RedisBuildRecipeRun {
    output: Output,
    record_json: Option<String>,
    validate_log: String,
    codesign_log: String,
    archive_entries: Vec<String>,
    archive_exists: bool,
}

struct MysqlBuildRecipeRun {
    output: Output,
    record_json: Option<String>,
    bison_executable: String,
    cmake_log: String,
    openssl_build_log: String,
    openssl_prefix: String,
    validate_log: String,
    archive_exists: bool,
}

struct PostgresBuildRecipeRun {
    out_dir: String,
    output: Output,
    dependency_output: Option<Output>,
    record_json: Option<String>,
    configure_log: String,
    make_log: String,
    openssl_build_log: String,
    record_arguments_log: String,
    validate_log: String,
    deleted_rpaths_log: String,
    codesign_log: String,
    archive_entries: Vec<String>,
    archive_exists: bool,
}

struct PostgresBuildRecipeOptions {
    platform: &'static str,
    invalid_elf: bool,
    corrupt_openssl_bundle: bool,
    corrupt_postgres_source_cache: bool,
    corrupt_producer_contract: bool,
    install_mismatched_catalog: bool,
    mismatch_openssl_contract: bool,
    reuse_openssl_bundle: bool,
    use_producer_contract: bool,
}

impl Default for PostgresBuildRecipeOptions {
    fn default() -> Self {
        Self {
            platform: "darwin-arm64",
            invalid_elf: false,
            corrupt_openssl_bundle: false,
            corrupt_postgres_source_cache: false,
            corrupt_producer_contract: false,
            install_mismatched_catalog: false,
            mismatch_openssl_contract: false,
            reuse_openssl_bundle: false,
            use_producer_contract: false,
        }
    }
}

struct MysqlBuildRecipeOptions {
    track: &'static str,
    upstream_version: &'static str,
    install_broken_plugin_symlink: bool,
    install_broken_required_symlink: bool,
}

impl Default for MysqlBuildRecipeOptions {
    fn default() -> Self {
        Self {
            track: "8.4",
            upstream_version: "8.4.9",
            install_broken_plugin_symlink: false,
            install_broken_required_symlink: false,
        }
    }
}

#[derive(Clone, Copy)]
struct BackingBuildRecipe {
    resource: &'static str,
    track: &'static str,
    upstream_version: &'static str,
    artifact_version: &'static str,
    platform: &'static str,
    source_kind: BackingSourceKind,
    signed_files: &'static [&'static str],
}

#[derive(Clone, Copy)]
enum BackingSourceKind {
    Redis,
    TarGzBinary,
    ZipBinary,
}

struct BackingBuildRecipeRun {
    out_dir: String,
    output: Output,
    record_json: Option<String>,
    signed_files: Vec<String>,
    validate_log: String,
    archive_exists: bool,
}

struct BuildRecipeOptions<'a> {
    platform: &'a str,
    invalid_elf: bool,
    invalid_staticphp_checksum: bool,
    recipe_track: &'a str,
    php_version: &'a str,
    frankenphp_version: &'a str,
    lipo_archs: &'a str,
    macho_minos: &'a str,
    macho_libraries: &'a str,
    macho_rpaths: &'a str,
    extension_macho_libraries: &'a str,
    extension_macho_rpaths: &'a str,
    frankenphp_macho_libraries: &'a str,
    frankenphp_macho_rpaths: &'a str,
    validate_archive_failure_resource: &'a str,
    require_staticphp_php83_frankenphp_patch_context: bool,
    php_optional_extensions: &'a str,
}

struct RedisBuildRecipeOptions {
    validate_archive_failure: bool,
    include_fast_float_legal_header: bool,
}

struct BackingBuildRecipeOptions<'a> {
    lipo_archs: &'a str,
    macho_minos: &'a str,
    macho_libraries: &'a str,
    macho_rpaths: &'a str,
}

const PHP_83_AVX512_ORIGINAL_M4: &str = r#"dnl PHP_CHECK_AVX512_SUPPORTS
dnl
AC_DEFUN([PHP_CHECK_AVX512_SUPPORTS], [
  AC_MSG_CHECKING([for avx512 supports in compiler])
  save_CFLAGS="$CFLAGS"
  CFLAGS="-mavx512f -mavx512cd -mavx512vl -mavx512dq -mavx512bw $CFLAGS"

  AC_LINK_IFELSE([AC_LANG_SOURCE([[
    #include <immintrin.h>
      int main(void) {
        __m512i mask = _mm512_set1_epi32(0x1);
        char out[32];
        _mm512_storeu_si512(out, _mm512_shuffle_epi8(mask, mask));
        return 0;
    }]])], [
    have_avx512_supports=1
    AC_MSG_RESULT([yes])
  ], [
    have_avx512_supports=0
    AC_MSG_RESULT([no])
  ])

  CFLAGS="$save_CFLAGS"

  AC_DEFINE_UNQUOTED([PHP_HAVE_AVX512_SUPPORTS],
   [$have_avx512_supports], [Whether the compiler supports AVX512])
])

dnl PHP_CHECK_AVX512_VBMI_SUPPORTS
dnl
AC_DEFUN([PHP_CHECK_AVX512_VBMI_SUPPORTS], [
  AC_MSG_CHECKING([for avx512 vbmi supports in compiler])
  save_CFLAGS="$CFLAGS"
  CFLAGS="-mavx512f -mavx512cd -mavx512vl -mavx512dq -mavx512bw -mavx512vbmi $CFLAGS"
  AC_LINK_IFELSE([AC_LANG_SOURCE([[
    #include <immintrin.h>
      int main(void) {
        __m512i mask = _mm512_set1_epi32(0x1);
        char out[32];
        _mm512_storeu_si512(out, _mm512_permutexvar_epi8(mask, mask));
        return 0;
    }]])], [
    have_avx512_vbmi_supports=1
    AC_MSG_RESULT([yes])
  ], [
    have_avx512_vbmi_supports=0
    AC_MSG_RESULT([no])
  ])
  CFLAGS="$save_CFLAGS"
  AC_DEFINE_UNQUOTED([PHP_HAVE_AVX512_VBMI_SUPPORTS],
   [$have_avx512_vbmi_supports], [Whether the compiler supports AVX512 VBMI])
])
"#;

const PHP_83_PDO_PGSQL_ORIGINAL_M4: &str = r#"  AC_DEFINE(HAVE_PDO_PGSQL,1,[Whether to build PostgreSQL for PDO support or not])

  old_LIBS=$LIBS
  old_LDFLAGS=$LDFLAGS
  LDFLAGS="-L$PGSQL_LIBDIR $LDFLAGS"

"#;

const PHP_83_PGSQL_ORIGINAL_M4: &str = r#"
  AC_DEFINE(HAVE_PGSQL,1,[Whether to build PostgreSQL support or not])
  old_LIBS=$LIBS
  old_LDFLAGS=$LDFLAGS
  LDFLAGS="-L$PGSQL_LIBDIR $LDFLAGS"
  AC_CHECK_LIB(pq, PQlibVersion,, AC_MSG_ERROR([Unable to build the PostgreSQL extension: at least libpq 9.1 is required]))
"#;

impl BackingBuildRecipe {
    fn all() -> [Self; 4] {
        [
            Self {
                resource: "redis",
                track: "8.2",
                upstream_version: "8.2.1",
                artifact_version: "8.2.1-pv1",
                platform: "darwin-arm64",
                source_kind: BackingSourceKind::Redis,
                signed_files: &["redis-cli", "redis-server"],
            },
            Self {
                resource: "mailpit",
                track: "1",
                upstream_version: "1.30.1",
                artifact_version: "1.30.1-pv1",
                platform: "darwin-arm64",
                source_kind: BackingSourceKind::TarGzBinary,
                signed_files: &["mailpit"],
            },
            Self {
                resource: "caddy",
                track: "2",
                upstream_version: "2.11.4",
                artifact_version: "2.11.4-pv1",
                platform: "darwin-arm64",
                source_kind: BackingSourceKind::TarGzBinary,
                signed_files: &["caddy"],
            },
            Self {
                resource: "rustfs",
                track: "1",
                upstream_version: "1.0.0-beta.7",
                artifact_version: "1.0.0-beta.7-pv1",
                platform: "darwin-arm64",
                source_kind: BackingSourceKind::ZipBinary,
                signed_files: &["rustfs"],
            },
        ]
    }

    fn artifact_basename(self) -> String {
        format!(
            "{}-{}-{}",
            self.resource, self.artifact_version, self.platform
        )
    }
}

fn php_smoke_hook() -> camino::Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/php/smoke.sh")
}

fn caddy_smoke_hook() -> camino::Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/caddy/smoke.sh")
}

fn php_staticphp_avx512_patch() -> camino::Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/php/patches/staticphp/spc_fix_avx512_cache_before_80400.patch")
}

fn composer_smoke_hook() -> camino::Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/composer/smoke.sh")
}

fn mysql_smoke_hook() -> camino::Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes/mysql/smoke.sh")
}

fn postgres_smoke_hook() -> camino::Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/postgres/smoke.sh")
}

fn run_php_build_recipe_smoke() -> Result<BuildRecipeRun> {
    run_php_build_recipe_smoke_with_options(default_build_recipe_options())
}

fn default_redis_build_recipe_options() -> RedisBuildRecipeOptions {
    RedisBuildRecipeOptions {
        validate_archive_failure: false,
        include_fast_float_legal_header: true,
    }
}

fn run_redis_build_recipe_smoke(options: RedisBuildRecipeOptions) -> Result<RedisBuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_archive = tempdir.path().join("redis-source.tar.gz");
    let curl_log = tempdir.path().join("curl.log");
    let validate_log = tempdir.path().join("validate.log");
    let codesign_log = tempdir.path().join("codesign.log");

    create_dir_all(&fake_bin)?;
    write_redis_source_archive_with_options(
        &source_archive,
        options.include_fast_float_legal_header,
        false,
    )?;
    write_fake_redis_cargo(&fake_bin.join("cargo"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    write_fake_lipo(&fake_bin.join("lipo"))?;
    write_fake_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_make(&fake_bin.join("make"))?;
    write_fake_codesign(&fake_bin.join("codesign"))?;
    write_fake_cpu_tools(&fake_bin)?;
    write_fake_uname(&fake_bin.join("uname"))?;
    write_file(&curl_log, "")?;
    write_file(&validate_log, "")?;
    write_file(&codesign_log, "")?;

    let build_script = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/redis/build.sh");
    let output = StdCommand::new(build_script)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_ARTIFACT_OUT_DIR", &out_dir)
        .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
        .env("PV_BUILD_RUN_ID", "local-test")
        .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
        .env("PV_RECIPE_PLATFORM", "darwin-arm64")
        .env("PV_RECIPE_TRACK", "8.2")
        .env("PV_TEST_CURL_LOG", &curl_log)
        .env("PV_TEST_SOURCE_ARCHIVE", &source_archive)
        .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_archive)?)
        .env(
            "PV_TEST_VALIDATE_ARCHIVE_FAILURE",
            if options.validate_archive_failure {
                "1"
            } else {
                ""
            },
        )
        .env("PV_TEST_VALIDATE_LOG", &validate_log)
        .env("PV_TEST_CODESIGN_LOG", &codesign_log)
        .env("PV_TEST_LIPO_ARCHS", "arm64")
        .env("PV_TEST_MACHO_LIBRARIES", "")
        .env("PV_TEST_MACHO_MINOS", "13.0")
        .env("PV_TEST_MACHO_RPATHS", "")
        .output()?;

    let artifact_version = "8.2.7-pv1";
    let artifact_basename = "redis-8.2.7-pv1-darwin-arm64";
    let archive = out_dir.join(format!("{artifact_basename}.tar.gz"));
    let archive_exists = path_exists(&archive);
    let archive_entries = if archive_exists {
        archive_entries(&archive)?
    } else {
        Vec::new()
    };
    let record = record_dir
        .join("redis")
        .join("8.2")
        .join(artifact_version)
        .join("darwin-arm64")
        .join(format!("{artifact_basename}.json"));

    Ok(RedisBuildRecipeRun {
        output,
        record_json: read_optional_file(&record)?,
        validate_log: read_file(&validate_log)?,
        codesign_log: read_file(&codesign_log)?,
        archive_entries,
        archive_exists,
    })
}

fn run_mysql_build_recipe_smoke() -> Result<MysqlBuildRecipeRun> {
    run_mysql_build_recipe_smoke_with_options(MysqlBuildRecipeOptions::default())
}

fn run_postgres_smoke_fixture(
    platform: &str,
    invalid_elf: bool,
) -> Result<(String, String, String, String)> {
    let tempdir = tempdir()?;
    let artifact_root = tempdir.path().join("artifact");
    let artifact_bin = artifact_root.join("bin");
    let artifact_postgresql = artifact_root.join("lib/postgresql");
    let command_bin = tempdir.path().join("commands");
    let codesign_log = tempdir.path().join("codesign.log");
    let initdb_log = tempdir.path().join("initdb.log");
    let pg_ctl_log = tempdir.path().join("pg-ctl.log");
    let psql_log = tempdir.path().join("psql.log");
    let workspace_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let extension_catalog =
        workspace_root.join("release/artifacts/recipes/postgres/catalogs/17.txt");

    create_dir_all(&artifact_bin)?;
    create_dir_all(&artifact_postgresql)?;
    create_dir_all(&command_bin)?;
    write_executable(&artifact_bin.join("postgres"), "#!/bin/sh\nexit 0\n")?;
    write_fake_postgres_initdb(&artifact_bin.join("initdb"))?;
    write_fake_postgres_pg_ctl(&artifact_bin.join("pg_ctl"))?;
    write_fake_postgres_psql(&artifact_bin.join("psql"))?;
    write_executable(
        &artifact_bin.join("pg_dump"),
        r#"#!/bin/sh
set -eu
for argument do
  case "$argument" in
    --file=*) printf '%s\n' 'dump fixture' >"${argument#--file=}" ;;
  esac
done
"#,
    )?;
    write_executable(
        &artifact_bin.join("pg_restore"),
        r#"#!/bin/sh
set -eu
for archive do :; done
[ -s "$archive" ]
"#,
    )?;
    let target = TargetPlatform::new(platform)?;
    for library in target.openssl_library_names() {
        write_file(
            &artifact_root.join("lib").join(library),
            "library fixture\n",
        )?;
    }
    for module in ["pg_trgm", "pgcrypto", "sslinfo", "vector"] {
        write_file(
            &artifact_postgresql.join(format!("{module}{}", target.shared_library_suffix())),
            "module fixture\n",
        )?;
    }
    if platform.starts_with("linux-") {
        let source = tempdir.path().join("module.c");
        write_file(&source, "int fixture(void) { return 1; }\n")?;
        let output = StdCommand::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&source)
            .arg(if invalid_elf {
                "-Wl,-rpath,/tmp/pv/build/lib"
            } else {
                "-Wl,-rpath,$ORIGIN/.."
            })
            .arg("-o")
            .arg(artifact_postgresql.join("pg_trgm.so"))
            .output()?;
        assert!(
            output.status.success(),
            "smoke ELF compilation failed: {}",
            command_output_debug(&output)
        );
    } else {
        write_fake_codesign(&command_bin.join("codesign"))?;
        write_fake_macho_file(&command_bin.join("file"))?;
        write_fake_lipo(&command_bin.join("lipo"))?;
        write_fake_otool(&command_bin.join("otool"))?;
    }
    write_executable(&command_bin.join("sleep"), "#!/bin/sh\nexit 0\n")?;
    write_file(&codesign_log, "")?;
    write_file(&initdb_log, "")?;
    write_file(&pg_ctl_log, "")?;
    write_file(&psql_log, "")?;

    let output = StdCommand::new(postgres_smoke_hook())
        .arg(&artifact_root)
        .env(
            "PATH",
            format!("{command_bin}:/usr/bin:/bin:/usr/sbin:/sbin"),
        )
        .env("TMPDIR", tempdir.path())
        .env("PV_POSTGRES_EXTENSION_CATALOG", &extension_catalog)
        .env("PV_POSTGRES_PLATFORM", platform)
        .env(
            "PV_POSTGRES_DEPLOYMENT_TARGET",
            if platform.starts_with("linux-") {
                ""
            } else {
                "13.0"
            },
        )
        .env("PV_TEST_CODESIGN_LOG", &codesign_log)
        .env("PV_TEST_LIPO_ARCHS", "arm64")
        .env("PV_TEST_MACHO_LIBRARIES", "")
        .env("PV_TEST_MACHO_MINOS", "13.0")
        .env("PV_TEST_MACHO_RPATHS", "@loader_path/../lib")
        .env("PV_TEST_POSTGRES_INITDB_LOG", &initdb_log)
        .env("PV_TEST_POSTGRES_PG_CTL_LOG", &pg_ctl_log)
        .env("PV_TEST_POSTGRES_PSQL_LOG", &psql_log)
        .output()?;

    assert_eq!(
        output.status.success(),
        !invalid_elf,
        "Postgres smoke failed for {platform}, invalid_elf={invalid_elf}: {}",
        command_output_debug(&output)
    );
    let error = String::from_utf8(output.stderr)?;
    let error = if let Some(path) = error
        .lines()
        .find_map(|line| line.strip_prefix("Postgres smoke files retained at "))
    {
        error.replace(path, "<retained-smoke-files>")
    } else {
        error
    };
    Ok((
        read_file(&initdb_log)?,
        read_file(&pg_ctl_log)?,
        read_file(&psql_log)?,
        error.replace(artifact_root.as_str(), "<artifact>"),
    ))
}

fn run_postgres_build_recipe_smoke(
    install_mismatched_catalog: bool,
) -> Result<PostgresBuildRecipeRun> {
    run_postgres_build_recipe_smoke_with_options(PostgresBuildRecipeOptions {
        install_mismatched_catalog,
        ..PostgresBuildRecipeOptions::default()
    })
}

fn run_postgres_build_recipe_smoke_with_options(
    options: PostgresBuildRecipeOptions,
) -> Result<PostgresBuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_archive = tempdir.path().join("postgres-source.tar.gz");
    let openssl_source_archive = tempdir.path().join("openssl-source.tar.gz");
    let zlib_source_archive = tempdir.path().join("zlib-source.tar.gz");
    let pgvector_source_archive = tempdir.path().join("pgvector-source.tar.gz");
    let artifact_basename = format!("postgres-17.12-pv1-{}", options.platform);
    let dependency_bundle = tempdir.path().join("postgres-openssl-bundle.tar.gz");
    let dependency_prefix = tempdir.path().join("openssl-dependency");
    let dependency_work_dir = tempdir.path().join("dependency-work");
    let source_cache_dir = out_dir.join("sources");
    let compiler = if options.platform.starts_with("linux-") {
        Utf8PathBuf::from("/usr/bin/cc")
    } else {
        fake_bin.join("clang")
    };
    let curl_log = tempdir.path().join("curl.log");
    let configure_log = tempdir.path().join("configure.log");
    let make_log = tempdir.path().join("make.log");
    let openssl_build_log = tempdir.path().join("openssl-build.log");
    let validate_log = tempdir.path().join("validate.log");
    let codesign_log = tempdir.path().join("codesign.log");
    let install_name_log = tempdir.path().join("install-name.log");
    let deleted_rpaths_log = tempdir.path().join("deleted-rpaths.log");
    let removed_rpaths_log = tempdir.path().join("removed-rpaths.log");
    let record_arguments_log = tempdir.path().join("record-arguments.log");
    let workspace_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let extension_catalog_17 =
        workspace_root.join("release/artifacts/recipes/postgres/catalogs/17.txt");

    create_dir_all(&fake_bin)?;
    write_postgres_source_archive(&source_archive)?;
    write_openssl_source_archive(&openssl_source_archive)?;
    write_zlib_source_archive(&zlib_source_archive)?;
    write_pgvector_source_archive(&pgvector_source_archive)?;
    write_fake_backing_cargo(&fake_bin.join("cargo"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    if !options.platform.starts_with("linux-") {
        write_fake_install_name_tool(&fake_bin.join("install_name_tool"))?;
        write_fake_lipo(&fake_bin.join("lipo"))?;
        write_fake_otool(&fake_bin.join("otool"))?;
        write_fake_macho_file(&fake_bin.join("file"))?;
        write_fake_codesign(&fake_bin.join("codesign"))?;
        write_fake_compiler(&compiler)?;
        write_fake_uname(&fake_bin.join("uname"))?;
        write_fake_xcrun(&fake_bin.join("xcrun"))?;
        write_fake_xcodebuild(&fake_bin.join("xcodebuild"))?;
    }
    write_fake_postgres_make(&fake_bin.join("make"))?;
    write_fake_openssl_perl(&fake_bin.join("perl"))?;
    write_fake_postgres_shasum(&fake_bin.join("shasum"))?;
    write_executable(
        &fake_bin.join("sha256sum"),
        "#!/bin/sh\nexec \"${0%/*}/shasum\" -a 256 \"$@\"\n",
    )?;
    for log in [
        &curl_log,
        &configure_log,
        &make_log,
        &openssl_build_log,
        &validate_log,
        &codesign_log,
        &install_name_log,
        &deleted_rpaths_log,
        &removed_rpaths_log,
        &record_arguments_log,
    ] {
        write_file(log, "")?;
    }

    let dependency_script =
        workspace_root.join("release/artifacts/recipes/postgres/dependencies.sh");
    let dependency_output = if options.reuse_openssl_bundle {
        Some(
            StdCommand::new(&dependency_script)
                .arg("build")
                .arg(&dependency_bundle)
                .arg(&dependency_prefix)
                .env("CC", &compiler)
                .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
                .env("PV_BUILD_JOBS", "1")
                .env("PV_POSTGRES_DEPENDENCY_WORK_DIR", &dependency_work_dir)
                .env("PV_POSTGRES_SOURCE_CACHE_DIR", &source_cache_dir)
                .env("PV_RECIPE_PLATFORM", options.platform)
                .env("PV_TEST_COMPILER_PATH", &compiler)
                .env("PV_TEST_CURL_LOG", &curl_log)
                .env("PV_TEST_LIPO_ARCHS", "arm64")
                .env("PV_TEST_MACHO_LIBRARIES", "")
                .env("PV_TEST_MACHO_MINOS", "13.0")
                .env("PV_TEST_MACHO_RPATHS", "")
                .env("PV_TEST_OPENSSL_BUILD_LOG", &openssl_build_log)
                .env("PV_TEST_OPENSSL_BUILD_PREFIX", &dependency_prefix)
                .env("PV_TEST_OPENSSL_SOURCE_ARCHIVE", &openssl_source_archive)
                .output()?,
        )
    } else {
        None
    };
    if options.corrupt_openssl_bundle
        && let Some(output) = dependency_output.as_ref()
        && output.status.success()
    {
        remove_openssl_header_from_bundle(&dependency_bundle, &dependency_prefix, tempdir.path())?;
    }
    if options.corrupt_producer_contract {
        write_file(
            &dependency_work_dir.join("openssl-contract.txt"),
            "wrong contract\n",
        )?;
    }
    if options.corrupt_postgres_source_cache {
        create_dir_all(&source_cache_dir)?;
        write_file(
            &source_cache_dir.join("postgresql-17.12.tar.gz"),
            "corrupted source cache fixture",
        )?;
    }

    let build_script = workspace_root.join("release/artifacts/recipes/postgres/build.sh");
    let run_build = |track: &str,
                     upstream_version: &str,
                     extension_catalog: &Utf8Path,
                     install_mismatched_catalog: bool|
     -> Result<Output> {
        let build_artifact_basename =
            format!("postgres-{upstream_version}-pv1-{}", options.platform);
        let openssl_prefix = out_dir
            .join("work")
            .join(format!("postgres-{track}-{build_artifact_basename}"))
            .join("openssl-3.5.8");
        let mut command = StdCommand::new(&build_script);
        command
            .env("CC", &compiler)
            .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
            .env("PV_ARTIFACT_OUT_DIR", &out_dir)
            .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
            .env("PV_BUILD_JOBS", "1")
            .env("PV_BUILD_RUN_ID", "local-test")
            .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
            .env("PV_POSTGRES_SOURCE_CACHE_DIR", &source_cache_dir)
            .env("PV_RECIPE_PLATFORM", options.platform)
            .env("PV_RECIPE_TRACK", track)
            .env("PV_TEST_CODESIGN_LOG", &codesign_log)
            .env("PV_TEST_CODESIGN_REQUIRES_INSTALL_NAME", "1")
            .env("PV_TEST_CONFIGURE_LOG", &configure_log)
            .env("PV_TEST_CURL_LOG", &curl_log)
            .env("PV_TEST_DELETED_RPATH_LOG", &deleted_rpaths_log)
            .env("PV_TEST_INSTALL_NAME_LOG", &install_name_log)
            .env("PV_TEST_LIPO_ARCHS", "arm64")
            .env("PV_TEST_MACHO_LIBRARIES", "")
            .env("PV_TEST_MACHO_MINOS", "13.0")
            .env(
                "PV_TEST_MACHO_RPATHS",
                format!("{}/lib\n@loader_path/../lib", openssl_prefix),
            )
            .env("PV_TEST_MAKE_LOG", &make_log)
            .env("PV_TEST_OPENSSL_BUILD_LOG", &openssl_build_log)
            .env("PV_TEST_OPENSSL_BUILD_PREFIX", &openssl_prefix)
            .env("PV_TEST_COMPILER_PATH", &compiler)
            .env("PV_TEST_OPENSSL_SOURCE_ARCHIVE", &openssl_source_archive)
            .env("PV_TEST_POSTGRES_EXTENSION_CATALOG", extension_catalog)
            .env(
                "PV_TEST_POSTGRES_INSTALL_MISMATCHED_CATALOG",
                if install_mismatched_catalog { "1" } else { "" },
            )
            .env("PV_TEST_PV_BUILD_REVISION", "pv1")
            .env("PV_TEST_PGVECTOR_SOURCE_ARCHIVE", &pgvector_source_archive)
            .env("PV_TEST_RECORD_ARGUMENTS_LOG", &record_arguments_log)
            .env("PV_TEST_REMOVED_RPATHS_LOG", &removed_rpaths_log)
            .env(
                "PV_TEST_POSTGRES_INVALID_ELF",
                if options.invalid_elf { "1" } else { "" },
            )
            .env("PV_TEST_RESOURCE", "postgres")
            .env("PV_TEST_SOURCE_ARCHIVE", &source_archive)
            .env("PV_TEST_ZLIB_SOURCE_ARCHIVE", &zlib_source_archive)
            .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_archive)?)
            .env(
                "PV_TEST_USE_REAL_POSTGRES_SOURCE_HASH",
                if options.corrupt_postgres_source_cache {
                    "1"
                } else {
                    ""
                },
            )
            .env("PV_TEST_UPSTREAM_VERSION", upstream_version)
            .env("PV_TEST_VALIDATE_LOG", &validate_log);
        if options.reuse_openssl_bundle {
            command.env("PV_POSTGRES_OPENSSL_BUNDLE_ARCHIVE", &dependency_bundle);
        }
        if options.use_producer_contract {
            command.env(
                "PV_POSTGRES_OPENSSL_CONTRACT_FILE",
                dependency_work_dir.join("openssl-contract.txt"),
            );
        }
        if options.mismatch_openssl_contract {
            command.env("CFLAGS", "-O2");
        }
        Ok(command.output()?)
    };
    let output = run_build(
        "17",
        "17.12",
        &extension_catalog_17,
        options.install_mismatched_catalog,
    )?;

    let archive = out_dir.join(format!("{artifact_basename}.tar.gz"));
    let record = record_dir
        .join("postgres")
        .join("17")
        .join("17.12-pv1")
        .join(options.platform)
        .join(format!("{artifact_basename}.json"));
    let archive_exists = path_exists(&archive);
    let archive_entries = if archive_exists {
        archive_entries(&archive)?
    } else {
        Vec::new()
    };

    if options.platform.starts_with("linux-") && archive_exists {
        let relocated = tempdir.path().join("relocated");
        create_dir_all(&relocated)?;
        let output = StdCommand::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&relocated)
            .output()?;
        assert!(
            output.status.success(),
            "fixture extraction failed: {}",
            command_output_debug(&output)
        );
        let output = StdCommand::new("mv")
            .arg(out_dir.join("work"))
            .arg(tempdir.path().join("hidden-build"))
            .output()?;
        assert!(
            output.status.success(),
            "hiding build prefix failed: {}",
            command_output_debug(&output)
        );
        for relative in [
            "bin/postgres",
            "bin/pg_restore",
            "lib/postgresql/pgxs/src/test/regress/pg_regress",
        ] {
            let output = StdCommand::new(relocated.join(&artifact_basename).join(relative))
                .env_remove("LD_LIBRARY_PATH")
                .env_remove("LD_PRELOAD")
                .output()?;
            assert!(
                output.status.success(),
                "relocated {relative} failed: {}",
                command_output_debug(&output)
            );
        }
    }

    Ok(PostgresBuildRecipeRun {
        out_dir: out_dir.to_string(),
        output,
        dependency_output,
        record_json: read_optional_file(&record)?,
        configure_log: read_file(&configure_log)?,
        make_log: read_file(&make_log)?,
        openssl_build_log: read_file(&openssl_build_log)?,
        record_arguments_log: read_file(&record_arguments_log)?,
        validate_log: read_file(&validate_log)?,
        deleted_rpaths_log: read_file(&deleted_rpaths_log)?,
        codesign_log: read_file(&codesign_log)?,
        archive_entries,
        archive_exists,
    })
}

fn remove_openssl_header_from_bundle(
    bundle: &Utf8Path,
    build_prefix: &Utf8Path,
    temp_dir: &Utf8Path,
) -> Result<()> {
    let bundle_root_name = build_prefix
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("OpenSSL dependency prefix has no basename"))?;
    let extract_dir = temp_dir.join("corrupt-openssl-bundle");
    create_dir_all(&extract_dir)?;
    let extract_status = StdCommand::new("tar")
        .arg("-xzf")
        .arg(bundle)
        .arg("-C")
        .arg(&extract_dir)
        .status()?;
    if !extract_status.success() {
        anyhow::bail!("failed to extract reusable OpenSSL test bundle");
    }
    remove_file(
        &extract_dir
            .join(bundle_root_name)
            .join("include/openssl/ssl.h"),
    )?;
    let archive_status = StdCommand::new("tar")
        .arg("-czf")
        .arg(bundle)
        .arg("-C")
        .arg(&extract_dir)
        .arg(bundle_root_name)
        .status()?;
    if !archive_status.success() {
        anyhow::bail!("failed to rewrite reusable OpenSSL test bundle");
    }
    Ok(())
}

fn run_mysql_build_recipe_smoke_with_options(
    options: MysqlBuildRecipeOptions,
) -> Result<MysqlBuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_archive = tempdir.path().join("mysql-source.tar.gz");
    let openssl_source_archive = tempdir.path().join("openssl-source.tar.gz");
    let boost_source_gzip = tempdir.path().join("boost-source.tar.gz");
    let boost_source_archive = tempdir.path().join("boost-source.tar.bz2");
    let artifact_basename = format!("mysql-{}-pv1-darwin-arm64", options.upstream_version);
    let openssl_prefix = out_dir
        .join("work")
        .join(&artifact_basename)
        .join("openssl-3.5.7");
    let bison_prefix = tempdir.path().join("bison");
    let bison_executable = bison_prefix.join("bin/bison");
    let curl_log = tempdir.path().join("curl.log");
    let cmake_log = tempdir.path().join("cmake.log");
    let openssl_build_log = tempdir.path().join("openssl-build.log");
    let validate_log = tempdir.path().join("validate.log");
    let codesign_log = tempdir.path().join("codesign.log");

    create_dir_all(&fake_bin)?;
    write_source_archive(&source_archive, "mysql-source")?;
    write_openssl_source_archive(&openssl_source_archive)?;
    write_source_archive(&boost_source_gzip, "boost-source")?;
    let compressed = StdCommand::new("bash")
        .args([
            "-o",
            "pipefail",
            "-c",
            r#"gzip -dc "$1" | bzip2 > "$2""#,
            "boost-fixture",
        ])
        .arg(&boost_source_gzip)
        .arg(&boost_source_archive)
        .output()?;
    assert!(
        compressed.status.success(),
        "Boost fixture compression failed: {}",
        command_output_debug(&compressed)
    );
    write_fake_backing_cargo(&fake_bin.join("cargo"))?;
    write_fake_brew(&fake_bin.join("brew"))?;
    write_fake_mysql_cmake(&fake_bin.join("cmake"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    write_fake_install_name_tool(&fake_bin.join("install_name_tool"))?;
    write_fake_lipo(&fake_bin.join("lipo"))?;
    write_fake_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_codesign(&fake_bin.join("codesign"))?;
    write_fake_mysql_make(&fake_bin.join("make"))?;
    write_fake_openssl_perl(&fake_bin.join("perl"))?;
    write_fake_cpu_tools(&fake_bin)?;
    write_file(&curl_log, "")?;
    write_file(&cmake_log, "")?;
    write_file(&openssl_build_log, "")?;
    write_file(&validate_log, "")?;
    write_file(&codesign_log, "")?;

    let build_script = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/mysql/build.sh");
    let output = StdCommand::new(build_script)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_ARTIFACT_OUT_DIR", &out_dir)
        .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
        .env("PV_BUILD_RUN_ID", "local-test")
        .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
        .env("PV_RECIPE_PLATFORM", "darwin-arm64")
        .env("PV_RECIPE_TRACK", options.track)
        .env("PV_TEST_CMAKE_LOG", &cmake_log)
        .env("PV_TEST_CODESIGN_LOG", &codesign_log)
        .env("PV_TEST_CURL_LOG", &curl_log)
        .env("PV_TEST_OPENSSL_BUILD_LOG", &openssl_build_log)
        .env("PV_TEST_BISON_EXECUTABLE", &bison_executable)
        .env("PV_TEST_BISON_PREFIX", &bison_prefix)
        .env("PV_TEST_LIPO_ARCHS", "arm64")
        .env("PV_TEST_MACHO_LIBRARIES", "")
        .env("PV_TEST_MACHO_MINOS", "13.0")
        .env("PV_TEST_MACHO_RPATHS", "")
        .env(
            "PV_TEST_MYSQL_INSTALL_BROKEN_PLUGIN_SYMLINK",
            if options.install_broken_plugin_symlink {
                "1"
            } else {
                ""
            },
        )
        .env(
            "PV_TEST_MYSQL_INSTALL_BROKEN_REQUIRED_SYMLINK",
            if options.install_broken_required_symlink {
                "1"
            } else {
                ""
            },
        )
        .env(
            "PV_MYSQL_OPENSSL_SOURCE_URL",
            "https://sources.example.test/openssl.tar.gz",
        )
        .env(
            "PV_MYSQL_OPENSSL_SOURCE_SHA256",
            file_sha256(&openssl_source_archive)?,
        )
        .env(
            "PV_MYSQL_BOOST_SOURCE_URL",
            "https://sources.example.test/boost.tar.bz2",
        )
        .env(
            "PV_MYSQL_BOOST_SOURCE_SHA256",
            file_sha256(&boost_source_archive)?,
        )
        .env("PV_TEST_BOOST_SOURCE_ARCHIVE", &boost_source_archive)
        .env("PV_TEST_OPENSSL_PREFIX", &openssl_prefix)
        .env("PV_TEST_OPENSSL_SOURCE_ARCHIVE", &openssl_source_archive)
        .env("PV_TEST_RESOURCE", "mysql")
        .env("PV_TEST_SOURCE_ARCHIVE", &source_archive)
        .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_archive)?)
        .env("PV_TEST_UPSTREAM_VERSION", options.upstream_version)
        .env("PV_TEST_VALIDATE_LOG", &validate_log)
        .output()?;

    let artifact_version = format!("{}-pv1", options.upstream_version);
    let archive = out_dir.join(format!("{artifact_basename}.tar.gz"));
    let record = record_dir
        .join("mysql")
        .join(options.track)
        .join(&artifact_version)
        .join("darwin-arm64")
        .join(format!("{artifact_basename}.json"));

    Ok(MysqlBuildRecipeRun {
        output,
        record_json: read_optional_file(&record)?,
        bison_executable: bison_executable.to_string(),
        cmake_log: read_file(&cmake_log)?,
        openssl_build_log: read_file(&openssl_build_log)?,
        openssl_prefix: openssl_prefix.to_string(),
        validate_log: read_file(&validate_log)?,
        archive_exists: path_exists(&archive),
    })
}

fn default_backing_build_recipe_options() -> BackingBuildRecipeOptions<'static> {
    BackingBuildRecipeOptions {
        lipo_archs: "arm64",
        macho_minos: "13.0",
        macho_libraries: "",
        macho_rpaths: "",
    }
}

fn run_mailpit_build_recipe_smoke(
    options: BackingBuildRecipeOptions<'_>,
) -> Result<BackingBuildRecipeRun> {
    run_backing_build_recipe_smoke("mailpit", "1.30.1", "mailpit", "tar.gz", options)
}

fn run_rustfs_build_recipe_smoke(
    options: BackingBuildRecipeOptions<'_>,
) -> Result<BackingBuildRecipeRun> {
    run_backing_build_recipe_smoke("rustfs", "1.0.0-beta.7", "rustfs", "zip", options)
}

fn run_backing_build_recipe_smoke(
    resource: &str,
    upstream_version: &str,
    binary_name: &str,
    source_extension: &str,
    options: BackingBuildRecipeOptions<'_>,
) -> Result<BackingBuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_archive = tempdir
        .path()
        .join(format!("{resource}-source.{source_extension}"));
    let curl_log = tempdir.path().join("curl.log");
    let validate_log = tempdir.path().join("validate.log");
    let codesign_log = tempdir.path().join("codesign.log");

    create_dir_all(&fake_bin)?;
    match source_extension {
        "tar.gz" => write_single_binary_source_archive(&source_archive, binary_name)?,
        "zip" => write_file(&source_archive, "zip fixture\n")?,
        _ => anyhow::bail!("unsupported source extension: {source_extension}"),
    }
    write_fake_backing_cargo(&fake_bin.join("cargo"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    write_fake_lipo(&fake_bin.join("lipo"))?;
    write_fake_otool(&fake_bin.join("otool"))?;
    write_fake_macho_file(&fake_bin.join("file"))?;
    write_fake_codesign(&fake_bin.join("codesign"))?;
    write_fake_unzip(&fake_bin.join("unzip"))?;
    write_file(&curl_log, "")?;
    write_file(&validate_log, "")?;
    write_file(&codesign_log, "")?;

    let build_script = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../release/artifacts/recipes/{resource}/build.sh"
    ));
    let output = StdCommand::new(build_script)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_ARTIFACT_OUT_DIR", &out_dir)
        .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
        .env("PV_BUILD_RUN_ID", "local-test")
        .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
        .env("PV_RECIPE_PLATFORM", "darwin-arm64")
        .env("PV_RECIPE_TRACK", "1")
        .env("PV_TEST_BINARY_NAME", binary_name)
        .env("PV_TEST_CURL_LOG", &curl_log)
        .env("PV_TEST_CODESIGN_LOG", &codesign_log)
        .env("PV_TEST_RESOURCE", resource)
        .env("PV_TEST_SOURCE_ARCHIVE", &source_archive)
        .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_archive)?)
        .env("PV_TEST_UPSTREAM_VERSION", upstream_version)
        .env("PV_TEST_VALIDATE_LOG", &validate_log)
        .env("PV_TEST_LIPO_ARCHS", options.lipo_archs)
        .env("PV_TEST_MACHO_LIBRARIES", options.macho_libraries)
        .env("PV_TEST_MACHO_MINOS", options.macho_minos)
        .env("PV_TEST_MACHO_RPATHS", options.macho_rpaths)
        .output()?;

    let artifact_version = format!("{upstream_version}-pv1");
    let artifact_basename = format!("{resource}-{artifact_version}-darwin-arm64");
    let archive = out_dir.join(format!("{artifact_basename}.tar.gz"));
    let record = record_dir
        .join(resource)
        .join("1")
        .join(&artifact_version)
        .join("darwin-arm64")
        .join(format!("{artifact_basename}.json"));

    Ok(BackingBuildRecipeRun {
        out_dir: out_dir.to_string(),
        output,
        record_json: read_optional_file(&record)?,
        signed_files: codesigned_file_names(&read_file(&codesign_log)?),
        validate_log: read_file(&validate_log)?,
        archive_exists: path_exists(&archive),
    })
}

fn run_composer_build_recipe_smoke() -> Result<ComposerBuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_file = tempdir.path().join("composer.phar");
    let curl_log = tempdir.path().join("curl.log");
    let validate_log = tempdir.path().join("validate.log");

    create_dir_all(&fake_bin)?;
    write_file(&source_file, "composer fixture\n")?;
    write_fake_composer_cargo(&fake_bin.join("cargo"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    write_file(&curl_log, "")?;
    write_file(&validate_log, "")?;

    let build_script = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes/composer/build.sh");
    let output = StdCommand::new(build_script)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_ARTIFACT_OUT_DIR", &out_dir)
        .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
        .env("PV_BUILD_RUN_ID", "local-test")
        .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
        .env("PV_RECIPE_PLATFORM", "any")
        .env("PV_RECIPE_TRACK", "2")
        .env("PV_TEST_CURL_LOG", &curl_log)
        .env("PV_TEST_SOURCE_ARCHIVE", &source_file)
        .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_file)?)
        .env("PV_TEST_VALIDATE_LOG", &validate_log)
        .output()?;

    let artifact_version = "2.10.1-pv1";
    let platform_artifact_basename = "composer-2.10.1-pv1-any";
    let record = record_dir
        .join("composer")
        .join("2")
        .join(artifact_version)
        .join("any")
        .join(format!("{platform_artifact_basename}.json"));

    Ok(ComposerBuildRecipeRun {
        out_dir: out_dir.to_string(),
        output,
        record_json: read_optional_file(&record)?,
        curl_log: read_file(&curl_log)?,
        validate_log: read_file(&validate_log)?,
        platform_archive_exists: path_exists(
            &out_dir.join(format!("{platform_artifact_basename}.tar.gz")),
        ),
        legacy_archive_exists: path_exists(&out_dir.join("composer-2.10.1-pv1.tar.gz")),
    })
}

fn run_backing_build_recipe_payload_smoke(
    recipe: BackingBuildRecipe,
    invalid_elf_rpath: bool,
) -> Result<BackingBuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_archive = tempdir.path().join(format!("{}-source", recipe.resource));
    let curl_log = tempdir.path().join("curl.log");
    let sign_log = tempdir.path().join("codesign.log");
    let validate_log = tempdir.path().join("validate.log");

    create_dir_all(&fake_bin)?;
    write_backing_source_archive(&source_archive, recipe, invalid_elf_rpath)?;
    write_fake_backing_cargo(&fake_bin.join("cargo"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    write_fake_cpu_tools(&fake_bin)?;
    if !recipe.platform.starts_with("linux-") {
        write_fake_make(&fake_bin.join("make"))?;
        write_fake_codesign(&fake_bin.join("codesign"))?;
        write_fake_lipo(&fake_bin.join("lipo"))?;
        write_fake_otool(&fake_bin.join("otool"))?;
        write_fake_macho_file(&fake_bin.join("file"))?;
        write_fake_uname(&fake_bin.join("uname"))?;
        write_fake_unzip(&fake_bin.join("unzip"))?;
    }
    write_file(&curl_log, "")?;
    write_file(&sign_log, "")?;
    write_file(&validate_log, "")?;

    let build_script = Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../release/artifacts/recipes")
        .join(recipe.resource)
        .join("build.sh");
    let output = StdCommand::new(build_script)
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_ARTIFACT_OUT_DIR", &out_dir)
        .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
        .env("PV_BUILD_RUN_ID", "local-test")
        .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
        .env("PV_RECIPE_PLATFORM", recipe.platform)
        .env("PV_RECIPE_TRACK", recipe.track)
        .env("PV_TEST_ARTIFACT_VERSION", recipe.artifact_version)
        .env("PV_TEST_CODESIGN_LOG", &sign_log)
        .env("PV_TEST_CURL_LOG", &curl_log)
        .env("PV_TEST_LIPO_ARCHS", "arm64")
        .env("PV_TEST_MACHO_LIBRARIES", "")
        .env("PV_TEST_MACHO_MINOS", "13.0")
        .env("PV_TEST_MACHO_RPATHS", "")
        .env("PV_TEST_RESOURCE", recipe.resource)
        .env("PV_TEST_SOURCE_ARCHIVE", &source_archive)
        .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_archive)?)
        .env("PV_TEST_UPSTREAM_VERSION", recipe.upstream_version)
        .env("PV_TEST_VALIDATE_LOG", &validate_log)
        .output()?;

    let artifact_basename = recipe.artifact_basename();
    let archive = out_dir.join(format!("{artifact_basename}.tar.gz"));
    let record = record_dir
        .join(recipe.resource)
        .join(recipe.track)
        .join(recipe.artifact_version)
        .join(recipe.platform)
        .join(format!("{artifact_basename}.json"));

    Ok(BackingBuildRecipeRun {
        out_dir: out_dir.to_string(),
        output,
        record_json: read_optional_file(&record)?,
        signed_files: codesigned_file_names(&read_file(&sign_log)?),
        validate_log: read_file(&validate_log)?,
        archive_exists: path_exists(&archive),
    })
}

fn default_build_recipe_options() -> BuildRecipeOptions<'static> {
    BuildRecipeOptions {
        platform: "darwin-arm64",
        invalid_elf: false,
        invalid_staticphp_checksum: false,
        recipe_track: "8.4",
        php_version: "8.4.20",
        frankenphp_version: "1.12.3",
        lipo_archs: "arm64",
        macho_minos: "13.0",
        macho_libraries: "",
        macho_rpaths: "",
        extension_macho_libraries: "",
        extension_macho_rpaths: "",
        frankenphp_macho_libraries: "",
        frankenphp_macho_rpaths: "",
        validate_archive_failure_resource: "",
        require_staticphp_php83_frankenphp_patch_context: false,
        php_optional_extensions: "redis,xdebug",
    }
}

fn run_php_build_recipe_smoke_with_options(
    options: BuildRecipeOptions<'_>,
) -> Result<BuildRecipeRun> {
    let tempdir = tempdir()?;
    let fake_bin = tempdir.path().join("bin");
    let out_dir = tempdir.path().join("out");
    let record_dir = tempdir.path().join("records");
    let source_archive = tempdir.path().join("source.tar.gz");
    let php_source_archive = tempdir.path().join("php-source.tar.gz");
    let rar_source_archive = tempdir.path().join("php-rar-source.tar.gz");
    let spc_archive = tempdir.path().join("staticphp.tar.gz");
    let curl_log = tempdir.path().join("curl.log");
    let spc_log = tempdir.path().join("spc.log");
    let validate_log = tempdir.path().join("validate.log");
    let deleted_rpath_log = tempdir.path().join("deleted-rpaths.log");
    let install_name_log = tempdir.path().join("install-name.log");
    let removed_rpaths_log = tempdir.path().join("removed-rpaths.log");

    create_dir_all(&fake_bin)?;
    if options.platform.starts_with("linux-") {
        write_single_file_archive(
            &source_archive,
            "frankenphp-source/types.h",
            b"void __hash_update_string__(void);\n",
        )?;
    } else {
        write_source_archive(&source_archive, "frankenphp-source")?;
    }
    if options.require_staticphp_php83_frankenphp_patch_context {
        write_php_source_archive(&php_source_archive)?;
    } else {
        write_source_archive(&php_source_archive, "php-source")?;
    }
    write_rar_source_archive(&rar_source_archive)?;
    write_fake_cargo(&fake_bin.join("cargo"))?;
    write_fake_curl(&fake_bin.join("curl"))?;
    if !options.platform.starts_with("linux-") {
        write_fake_install_name_tool(&fake_bin.join("install_name_tool"))?;
        write_fake_lipo(&fake_bin.join("lipo"))?;
        write_fake_otool(&fake_bin.join("otool"))?;
        write_fake_macho_file(&fake_bin.join("file"))?;
        write_fake_pkg_config(&fake_bin.join("pkg-config"))?;
    }
    let spc = tempdir.path().join("spc");
    write_fake_spc(&spc)?;
    write_single_file_archive(&spc_archive, "spc", &read_bytes(&spc)?)?;
    write_file(&curl_log, "")?;
    write_file(&deleted_rpath_log, "")?;
    write_file(&install_name_log, "")?;
    write_file(&removed_rpaths_log, "")?;
    write_file(&spc_log, "")?;
    write_file(&validate_log, "")?;

    let recipes = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts/recipes");
    let fixture_recipes = tempdir.path().join("release/artifacts/recipes");
    create_dir_all(&fixture_recipes)?;
    let copy = StdCommand::new("cp")
        .arg("-R")
        .arg(recipes.join("common.sh"))
        .arg(recipes.join("php"))
        .arg(&fixture_recipes)
        .output()?;
    assert!(copy.status.success(), "{}", command_output_debug(&copy));
    let spc_checksum = if options.invalid_staticphp_checksum {
        "0".repeat(64)
    } else {
        file_sha256(&spc_archive)?
    };
    let libtiff_checksum = file_sha256(&source_archive)?;
    let fixture_recipe = fixture_recipes.join("php");
    write_file(
        &fixture_recipe.join("staticphp.env"),
        &format!(
            "PV_STATICPHP_VERSION=0.0.0\n\
             PV_STATICPHP_MACOS_AARCH64_SHA256={spc_checksum}\n\
             PV_STATICPHP_MACOS_X86_64_SHA256={spc_checksum}\n\
             PV_STATICPHP_LINUX_AARCH64_SHA256={spc_checksum}\n\
             PV_STATICPHP_LINUX_X86_64_SHA256={spc_checksum}\n\
             PV_STATICPHP_LIBTIFF_SOURCE_URL=https://sources.example.test/tiff-4.7.2.tar.xz\n\
             PV_STATICPHP_LIBTIFF_SOURCE_SHA256={libtiff_checksum}\n"
        ),
    )?;
    let build_script = fixture_recipe.join("build.sh");
    let mut command = StdCommand::new(build_script);
    command
        .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
        .env("PV_ARTIFACT_OUT_DIR", &out_dir)
        .env("PV_ARTIFACT_RECORD_DIR", &record_dir)
        .env("PV_BUILD_RUN_ID", "local-test")
        .env("PV_COMMIT", "0123456789abcdef0123456789abcdef01234567")
        .env("PV_RECIPE_PLATFORM", options.platform)
        .env(
            "PV_TEST_PHP_INVALID_ELF",
            if options.invalid_elf { "1" } else { "" },
        )
        .env("PV_BUILD_JOBS", "2")
        .env("PV_RECIPE_TRACK", options.recipe_track)
        .env("PV_TEST_FRANKENPHP_VERSION", options.frankenphp_version)
        .env(
            "PV_TEST_FRANKENPHP_MACHO_LIBRARIES",
            options.frankenphp_macho_libraries,
        )
        .env(
            "PV_TEST_FRANKENPHP_MACHO_RPATHS",
            options.frankenphp_macho_rpaths,
        )
        .env("PV_TEST_LIPO_ARCHS", options.lipo_archs)
        .env("PV_TEST_MACHO_LIBRARIES", options.macho_libraries)
        .env("PV_TEST_MACHO_MINOS", options.macho_minos)
        .env("PV_TEST_MACHO_RPATHS", options.macho_rpaths)
        .env(
            "PV_TEST_EXTENSION_MACHO_LIBRARIES",
            options.extension_macho_libraries,
        )
        .env(
            "PV_TEST_EXTENSION_MACHO_RPATHS",
            options.extension_macho_rpaths,
        )
        .env(
            "PV_TEST_STATICPHP_BUILDROOT_LIB",
            out_dir
                .join("work")
                .join(format!(
                    "php-pair-{}-{}",
                    options.recipe_track, options.platform
                ))
                .join("staticphp")
                .join("buildroot")
                .join("lib"),
        )
        .env("PV_TEST_CURL_LOG", &curl_log)
        .env("PV_TEST_DELETED_RPATH_LOG", &deleted_rpath_log)
        .env("PV_TEST_INSTALL_NAME_LOG", &install_name_log)
        .env("PV_TEST_PHP_SOURCE_ARCHIVE", &php_source_archive)
        .env(
            "PV_TEST_PHP_SOURCE_SHA256",
            file_sha256(&php_source_archive)?,
        )
        .env("PV_TEST_RAR_SOURCE_ARCHIVE", &rar_source_archive)
        .env("PV_TEST_SPC_ARCHIVE", &spc_archive)
        .env(
            "PV_TEST_RAR_SOURCE_SHA256",
            file_sha256(&rar_source_archive)?,
        )
        .env("PV_TEST_PHP_VERSION", options.php_version)
        .env(
            "PV_TEST_PHP_OPTIONAL_EXTENSIONS",
            options.php_optional_extensions,
        )
        .env("PV_TEST_REMOVED_RPATHS_LOG", &removed_rpaths_log)
        .env(
            "PV_TEST_REQUIRE_STATICPHP_PHP83_FRANKENPHP_PATCH_CONTEXT",
            if options.require_staticphp_php83_frankenphp_patch_context {
                "1"
            } else {
                ""
            },
        )
        .env("PV_TEST_SOURCE_ARCHIVE", &source_archive)
        .env("PV_TEST_SOURCE_SHA256", file_sha256(&source_archive)?)
        .env(
            "PV_TEST_STATICPHP_PHP83_AVX512_PATCH",
            php_staticphp_avx512_patch(),
        )
        .env(
            "PV_TEST_VALIDATE_ARCHIVE_FAILURE_RESOURCE",
            options.validate_archive_failure_resource,
        )
        .env("PV_TEST_VALIDATE_LOG", &validate_log)
        .env("PV_TEST_SPC_LOG", &spc_log);
    if options.platform.starts_with("linux-") {
        command
            .env("SPC_LIBC", "musl")
            .env("SPC_TARGET", "native-native-musl");
    }
    let output = command.output()?;

    let php_artifact_version = format!("{}-pv1", options.php_version);
    let php_artifact_basename = format!("php-{php_artifact_version}-{}", options.platform);
    let php_archive = out_dir.join(format!("{php_artifact_basename}.tar.gz"));
    let php_record = record_dir
        .join("php")
        .join(options.recipe_track)
        .join(&php_artifact_version)
        .join(options.platform)
        .join(format!("{php_artifact_basename}.json"));
    let php_notice = out_dir
        .join("work")
        .join(format!(
            "php-pair-{}-{}",
            options.recipe_track, options.platform
        ))
        .join(&php_artifact_basename)
        .join("NOTICE");

    let frankenphp_artifact_version = format!(
        "{}-frankenphp{}-pv1",
        options.php_version, options.frankenphp_version
    );
    let frankenphp_artifact_basename = format!(
        "frankenphp-{frankenphp_artifact_version}-{}",
        options.platform
    );
    let frankenphp_archive = out_dir.join(format!("{frankenphp_artifact_basename}.tar.gz"));
    let frankenphp_record = record_dir
        .join("frankenphp")
        .join(options.recipe_track)
        .join(&frankenphp_artifact_version)
        .join(options.platform)
        .join(format!("{frankenphp_artifact_basename}.json"));
    let frankenphp_notice = out_dir
        .join("work")
        .join(format!(
            "php-pair-{}-{}",
            options.recipe_track, options.platform
        ))
        .join(&frankenphp_artifact_basename)
        .join("NOTICE");

    let php_record_json = read_optional_file(&php_record)?;
    let frankenphp_record_json = read_optional_file(&frankenphp_record)?;
    let php_notice = read_optional_file(&php_notice)?;
    let frankenphp_notice = read_optional_file(&frankenphp_notice)?;

    if options.platform.starts_with("linux-") && output.status.success() {
        let relocated = tempdir.path().join("relocated");
        create_dir_all(&relocated)?;
        for archive in [&php_archive, &frankenphp_archive] {
            let extraction = StdCommand::new("tar")
                .arg("-xzf")
                .arg(archive)
                .arg("-C")
                .arg(&relocated)
                .output()?;
            assert!(
                extraction.status.success(),
                "{}",
                command_output_debug(&extraction)
            );
        }
        let hidden = StdCommand::new("mv")
            .arg(out_dir.join("work"))
            .arg(tempdir.path().join("hidden-build"))
            .output()?;
        assert!(hidden.status.success(), "{}", command_output_debug(&hidden));
        for (artifact, binary) in [
            (&php_artifact_basename, "php"),
            (&frankenphp_artifact_basename, "frankenphp"),
        ] {
            let root = relocated.join(artifact);
            for extension in ["redis", "xdebug"] {
                let loaded = StdCommand::new(root.join("bin").join(binary))
                    .arg(
                        root.join("lib/php/extensions")
                            .join(format!("{extension}.so")),
                    )
                    .env_remove("LD_LIBRARY_PATH")
                    .env_remove("LD_PRELOAD")
                    .output()?;
                assert!(
                    loaded.status.success(),
                    "{binary} could not load {extension}: {}",
                    command_output_debug(&loaded)
                );
            }
        }
    }

    Ok(BuildRecipeRun {
        out_dir: out_dir.to_string(),
        output,
        php_record_json,
        frankenphp_record_json,
        php_notice,
        frankenphp_notice,
        spc_log: read_file(&spc_log)?,
        curl_log: read_file(&curl_log)?,
        validate_log: read_file(&validate_log)?,
        deleted_rpath_log: read_file(&deleted_rpath_log)?,
        removed_rpaths_log: read_file(&removed_rpaths_log)?,
        php_archive_exists: path_exists(&php_archive),
        frankenphp_archive_exists: path_exists(&frankenphp_archive),
    })
}

fn command_output_summary(output: &Output) -> (bool, Option<i32>, String, String) {
    (
        output.status.success(),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn build_recipe_output_summary(run: &BuildRecipeRun) -> (bool, Option<i32>, String, String) {
    let (success, code, stdout, stderr) = command_output_summary(&run.output);
    (
        success,
        code,
        stdout.replace(&run.out_dir, "<out>"),
        stderr.replace(&run.out_dir, "<out>"),
    )
}

fn build_recipe_record_provenance(record_json: Option<&str>) -> Result<Value> {
    let record_json =
        record_json.ok_or_else(|| anyhow::anyhow!("build recipe did not produce a record"))?;
    let record: Value = serde_json::from_str(record_json)?;
    record
        .get("provenance")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("build recipe record did not contain provenance"))
}

fn build_recipe_record_php_extension_names(record_json: Option<&str>) -> Result<Vec<String>> {
    let record_json =
        record_json.ok_or_else(|| anyhow::anyhow!("build recipe did not produce a record"))?;
    let record: Value = serde_json::from_str(record_json)?;
    let mut names = record
        .get("php_extensions")
        .and_then(Value::as_array)
        .into_iter()
        .flat_map(|extensions| extensions.iter())
        .filter_map(|extension| {
            extension
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    names.sort();
    Ok(names)
}

fn mysql_record_source_inputs(run: &MysqlBuildRecipeRun) -> Result<Value> {
    Ok(build_recipe_record_provenance(run.record_json.as_deref())?
        .get("source_inputs")
        .cloned()
        .unwrap_or(Value::Array(Vec::new())))
}

fn build_recipe_notice_source_lines(notice: Option<&str>) -> Result<Vec<&str>> {
    let notice = notice.ok_or_else(|| anyhow::anyhow!("build recipe did not produce NOTICE"))?;
    Ok(notice
        .lines()
        .filter(|line| line.contains("source"))
        .collect())
}

fn command_output_debug(output: &Output) -> String {
    format!("{:#?}", command_output_summary(output))
}

fn write_fake_cargo(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

php_version=${PV_TEST_PHP_VERSION:-8.4.20}
frankenphp_version=${PV_TEST_FRANKENPHP_VERSION:-1.12.3}

if [ "$#" -ge 5 ] && [ "$1" = "run" ] && [ "$2" = "-p" ] && [ "$3" = "pv-release" ] && [ "$4" = "--" ]; then
  case "$5" in
    print-recipe-env)
      resource=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --resource)
            shift
            resource=${1:-}
            ;;
        esac
        shift
      done
      case "$resource" in
        php)
          upstream_version=$php_version
          artifact_version=$php_version-pv1
          source_url=https://sources.example.test/php.tar.gz
          source_sha256=$PV_TEST_PHP_SOURCE_SHA256
          php_source_env=
          ;;
        frankenphp)
          upstream_version=$php_version-frankenphp$frankenphp_version
          artifact_version=$php_version-frankenphp$frankenphp_version-pv1
          source_url=https://sources.example.test/frankenphp.tar.gz
          source_sha256=$PV_TEST_SOURCE_SHA256
          php_source_env="PV_PHP_SOURCE_URL=https://sources.example.test/php.tar.gz
PV_PHP_SOURCE_SHA256=$PV_TEST_PHP_SOURCE_SHA256"
          ;;
        *) exit 77 ;;
      esac
      cat <<EOF
PV_RESOURCE=$resource
PV_TRACK=$PV_RECIPE_TRACK
PV_PLATFORM=$PV_RECIPE_PLATFORM
PV_PHP_VERSION=$php_version
PV_UPSTREAM_VERSION=$upstream_version
PV_ARTIFACT_VERSION=$artifact_version
PV_SOURCE_URL=$source_url
PV_SOURCE_SHA256=$source_sha256
$php_source_env
PV_RAR_SOURCE_REVISION=0123456789abcdef0123456789abcdef01234567
PV_RAR_SOURCE_URL=https://sources.example.test/php-rar.tar.gz
PV_RAR_SOURCE_SHA256=$PV_TEST_RAR_SOURCE_SHA256
PV_EXPECTED_EXTENSIONS=json
PV_DEFAULT_EXTENSIONS=json
PV_OPTIONAL_EXTENSIONS=${PV_TEST_PHP_OPTIONAL_EXTENSIONS:-redis,xdebug}
PV_BUILD_EXTENSIONS=json
PV_DEPLOYMENT_TARGET=13.0
PV_PV_BUILD_REVISION=pv1
PV_MINIMUM_PV_VERSION=0.1.0
EOF
      ;;
    write-release-record)
      record=
      object_key=
      source_url=
      source_sha256=
      recipe=
      pv_commit=
      build_run_id=
      source_inputs_json=
      source_input_count=0
      php_extensions_json=
      php_extension_count=0
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --record)
            shift
            record=${1:-}
            ;;
          --object-key)
            shift
            object_key=${1:-}
            ;;
          --source-url)
            shift
            source_url=${1:-}
            ;;
          --source-sha256)
            shift
            source_sha256=${1:-}
            ;;
          --recipe)
            shift
            recipe=${1:-}
            ;;
          --pv-commit)
            shift
            pv_commit=${1:-}
            ;;
          --build-run-id)
            shift
            build_run_id=${1:-}
            ;;
          --php-extension)
            shift
            extension_name=${1:-}
            shift
            extension_load_kind=${1:-}
            shift
            extension_path=${1:-}
            extension_json="    {\"name\": \"$extension_name\", \"load_kind\": \"$extension_load_kind\", \"path\": \"$extension_path\"}"
            if [ "$php_extension_count" -eq 0 ]; then
              php_extensions_json=$extension_json
            else
              php_extensions_json="$php_extensions_json,
$extension_json"
            fi
            php_extension_count=$((php_extension_count + 1))
            ;;
          --source-input)
            shift
            input_name=${1:-}
            shift
            input_url=${1:-}
            shift
            input_sha256=${1:-}
            input_json="      {\"name\": \"$input_name\", \"source_url\": \"$input_url\", \"source_sha256\": \"$input_sha256\"}"
            if [ "$source_input_count" -eq 0 ]; then
              source_inputs_json=$input_json
            else
              source_inputs_json="$source_inputs_json,
$input_json"
            fi
            source_input_count=$((source_input_count + 1))
            ;;
        esac
        shift
      done
      mkdir -p "$(dirname "$record")"
      {
        printf '{\n  "object_key": "%s",\n' "$object_key"
        if [ "$php_extension_count" -gt 0 ]; then
          printf '  "php_extensions": [\n%s\n  ],\n' "$php_extensions_json"
        fi
        printf '  "provenance": {\n'
        printf '    "source_url": "%s",\n' "$source_url"
        printf '    "source_sha256": "%s",\n' "$source_sha256"
        if [ "$source_input_count" -gt 0 ]; then
          printf '    "source_inputs": [\n%s\n    ],\n' "$source_inputs_json"
        fi
        printf '    "recipe": "%s",\n' "$recipe"
        printf '    "pv_commit": "%s",\n' "$pv_commit"
        printf '    "build_run_id": "%s"\n' "$build_run_id"
        printf '  }\n}\n'
      } >"$record"
      ;;
    validate-archive)
      archive=
      record=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --archive)
            shift
            archive=${1:-}
            ;;
          --record)
            shift
            record=${1:-}
            ;;
        esac
        shift
      done
      archive_basename=${archive##*/}
      record_basename=${record##*/}
      printf 'archive=%s record=%s upstream=%s php=%s expected=%s deployment=%s\n' \
        "$archive_basename" \
        "$record_basename" \
        "$PV_UPSTREAM_VERSION" \
        "$PV_PHP_VERSION" \
        "$PV_EXPECTED_EXTENSIONS" \
        "$PV_DEPLOYMENT_TARGET" >>"$PV_TEST_VALIDATE_LOG"
      case "$archive_basename" in
        "$PV_TEST_VALIDATE_ARCHIVE_FAILURE_RESOURCE"-*)
          printf 'validate-archive failed for %s\n' "$archive_basename" >&2
          exit 79
          ;;
      esac
      exit 0
      ;;
    *) exit 77 ;;
  esac
else
  exit 77
fi
"#,
    )
}

fn write_fake_redis_cargo(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

json_array() {
  first=true
  printf '['
  for value in "$@"; do
    if [ "$first" = true ]; then
      first=false
    else
      printf ', '
    fi
    printf '"%s"' "$value"
  done
  printf ']'
}

if [ "$#" -ge 5 ] && [ "$1" = "run" ] && [ "$2" = "-p" ] && [ "$3" = "pv-release" ] && [ "$4" = "--" ]; then
  case "$5" in
    print-recipe-env)
      cat <<EOF
PV_RESOURCE=redis
PV_TRACK=$PV_RECIPE_TRACK
PV_PLATFORM=$PV_RECIPE_PLATFORM
PV_UPSTREAM_VERSION=8.2.7
PV_ARTIFACT_VERSION=8.2.7-pv1
PV_SOURCE_URL=https://sources.example.test/redis.tar.gz
PV_SOURCE_SHA256=$PV_TEST_SOURCE_SHA256
PV_PV_BUILD_REVISION=pv1
PV_MINIMUM_PV_VERSION=0.1.0
EOF
      ;;
    write-release-record)
      record=
      object_key=
      source_url=
      source_sha256=
      recipe=
      pv_commit=
      build_run_id=
      license_files=
      notice_files=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --record)
            shift
            record=${1:-}
            ;;
          --object-key)
            shift
            object_key=${1:-}
            ;;
          --source-url)
            shift
            source_url=${1:-}
            ;;
          --source-sha256)
            shift
            source_sha256=${1:-}
            ;;
          --recipe)
            shift
            recipe=${1:-}
            ;;
          --pv-commit)
            shift
            pv_commit=${1:-}
            ;;
          --build-run-id)
            shift
            build_run_id=${1:-}
            ;;
          --license-file)
            shift
            license_files="${license_files}${license_files:+
}${1:-}"
            ;;
          --notice-file)
            shift
            notice_files="${notice_files}${notice_files:+
}${1:-}"
            ;;
        esac
        shift
      done
      [ -n "$license_files" ] || license_files=LICENSE
      [ -n "$notice_files" ] || notice_files=NOTICE
      set -- $license_files
      license_json=$(json_array "$@")
      set -- $notice_files
      notice_json=$(json_array "$@")
      mkdir -p "$(dirname "$record")"
      {
        printf '{\n'
        printf '  "object_key": "%s",\n' "$object_key"
        printf '  "license_files": %s,\n' "$license_json"
        printf '  "notice_files": %s,\n' "$notice_json"
        printf '  "provenance": {\n'
        printf '    "source_url": "%s",\n' "$source_url"
        printf '    "source_sha256": "%s",\n' "$source_sha256"
        printf '    "recipe": "%s",\n' "$recipe"
        printf '    "pv_commit": "%s",\n' "$pv_commit"
        printf '    "build_run_id": "%s"\n' "$build_run_id"
        printf '  }\n}\n'
      } >"$record"
      ;;
    validate-archive)
      archive=
      record=
      smoke_hook=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --archive)
            shift
            archive=${1:-}
            ;;
          --record)
            shift
            record=${1:-}
            ;;
          --smoke-hook)
            shift
            smoke_hook=${1:-}
            ;;
        esac
        shift
      done
      printf 'archive=%s record=%s smoke=%s\n' \
        "${archive##*/}" \
        "${record##*/}" \
        "${smoke_hook##*/}" >>"$PV_TEST_VALIDATE_LOG"
      if [ -n "$PV_TEST_VALIDATE_ARCHIVE_FAILURE" ]; then
        printf 'validate-archive failed for %s\n' "${archive##*/}" >&2
        exit 79
      fi
      ;;
    *) exit 77 ;;
  esac
else
  exit 77
fi
"#,
    )
}

fn write_fake_backing_cargo(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

pv_build_revision=${PV_TEST_PV_BUILD_REVISION:-pv1}

if [ "$#" -ge 5 ] && [ "$1" = "run" ] && [ "$2" = "-p" ] && [ "$3" = "pv-release" ] && [ "$4" = "--" ]; then
  case "$5" in
    print-recipe-env)
      cat <<EOF
PV_RESOURCE=$PV_TEST_RESOURCE
PV_TRACK=$PV_RECIPE_TRACK
PV_PLATFORM=$PV_RECIPE_PLATFORM
PV_UPSTREAM_VERSION=$PV_TEST_UPSTREAM_VERSION
PV_ARTIFACT_VERSION=$PV_TEST_UPSTREAM_VERSION-$pv_build_revision
PV_SOURCE_URL=https://sources.example.test/$PV_TEST_RESOURCE
PV_SOURCE_SHA256=$PV_TEST_SOURCE_SHA256
PV_PV_BUILD_REVISION=$pv_build_revision
PV_MINIMUM_PV_VERSION=0.1.0
EOF
      ;;
    write-release-record)
      if [ -n "${PV_TEST_RECORD_ARGUMENTS_LOG:-}" ]; then
        printf 'argv=' >"$PV_TEST_RECORD_ARGUMENTS_LOG"
        for argument in "$@"; do
          printf '[%s]' "$argument" >>"$PV_TEST_RECORD_ARGUMENTS_LOG"
        done
        printf '\n' >>"$PV_TEST_RECORD_ARGUMENTS_LOG"
      fi
      record=
      object_key=
      source_url=
      source_sha256=
      recipe=
      pv_commit=
      build_run_id=
      source_inputs_json=
      source_input_count=0
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --record)
            shift
            record=${1:-}
            ;;
          --object-key)
            shift
            object_key=${1:-}
            ;;
          --source-url)
            shift
            source_url=${1:-}
            ;;
          --source-sha256)
            shift
            source_sha256=${1:-}
            ;;
          --recipe)
            shift
            recipe=${1:-}
            ;;
          --pv-commit)
            shift
            pv_commit=${1:-}
            ;;
          --build-run-id)
            shift
            build_run_id=${1:-}
            ;;
          --source-input)
            shift
            input_name=${1:-}
            shift
            input_url=${1:-}
            shift
            input_sha256=${1:-}
            input_json="      {\"name\": \"$input_name\", \"source_url\": \"$input_url\", \"source_sha256\": \"$input_sha256\"}"
            if [ "$source_input_count" -eq 0 ]; then
              source_inputs_json=$input_json
            else
              source_inputs_json="$source_inputs_json,
$input_json"
            fi
            source_input_count=$((source_input_count + 1))
            ;;
        esac
        shift
      done
      mkdir -p "$(dirname "$record")"
      {
        printf '{\n  "object_key": "%s",\n  "provenance": {\n' "$object_key"
        printf '    "source_url": "%s",\n' "$source_url"
        printf '    "source_sha256": "%s",\n' "$source_sha256"
        if [ "$source_input_count" -gt 0 ]; then
          printf '    "source_inputs": [\n%s\n    ],\n' "$source_inputs_json"
        fi
        printf '    "recipe": "%s",\n' "$recipe"
        printf '    "pv_commit": "%s",\n' "$pv_commit"
        printf '    "build_run_id": "%s"\n' "$build_run_id"
        printf '  }\n}\n'
      } >"$record"
      ;;
    validate-archive)
      archive=
      record=
      smoke_hook=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --archive)
            shift
            archive=${1:-}
            ;;
          --record)
            shift
            record=${1:-}
            ;;
          --smoke-hook)
            shift
            smoke_hook=${1:-}
            ;;
        esac
        shift
      done
      printf 'archive=%s record=%s smoke=%s\n' \
        "${archive##*/}" \
        "${record##*/}" \
        "${smoke_hook##*/}" >>"$PV_TEST_VALIDATE_LOG"
      ;;
    *) exit 77 ;;
  esac
else
  exit 77
fi
"#,
    )
}

fn write_fake_composer_cargo(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

if [ "$#" -ge 5 ] && [ "$1" = "run" ] && [ "$2" = "-p" ] && [ "$3" = "pv-release" ] && [ "$4" = "--" ]; then
  case "$5" in
    print-recipe-env)
      cat <<EOF
PV_RESOURCE=composer
PV_TRACK=2
PV_PLATFORM=any
PV_UPSTREAM_VERSION=2.10.1
PV_ARTIFACT_VERSION=2.10.1-pv1
PV_SOURCE_URL=https://sources.example.test/composer.phar
PV_SOURCE_SHA256=$PV_TEST_SOURCE_SHA256
PV_MINIMUM_PV_VERSION=0.1.0
PV_PV_BUILD_REVISION=pv1
EOF
      ;;
    write-release-record)
      record=
      object_key=
      source_url=
      source_sha256=
      recipe=
      pv_commit=
      build_run_id=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --record)
            shift
            record=${1:-}
            ;;
          --object-key)
            shift
            object_key=${1:-}
            ;;
          --source-url)
            shift
            source_url=${1:-}
            ;;
          --source-sha256)
            shift
            source_sha256=${1:-}
            ;;
          --recipe)
            shift
            recipe=${1:-}
            ;;
          --pv-commit)
            shift
            pv_commit=${1:-}
            ;;
          --build-run-id)
            shift
            build_run_id=${1:-}
            ;;
        esac
        shift
      done
      mkdir -p "$(dirname "$record")"
      cat >"$record" <<EOF
{
  "object_key": "$object_key",
  "provenance": {
    "source_url": "$source_url",
    "source_sha256": "$source_sha256",
    "recipe": "$recipe",
    "pv_commit": "$pv_commit",
    "build_run_id": "$build_run_id"
  }
}
EOF
      ;;
    validate-archive)
      archive=
      record=
      smoke_hook=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --archive)
            shift
            archive=${1:-}
            ;;
          --record)
            shift
            record=${1:-}
            ;;
          --smoke-hook)
            shift
            smoke_hook=${1:-}
            ;;
        esac
        shift
      done
      printf 'archive=%s record=%s smoke=%s\n' \
        "${archive##*/}" \
        "${record##*/}" \
        "${smoke_hook##*/}" >>"$PV_TEST_VALIDATE_LOG"
      ;;
    *) exit 77 ;;
  esac
else
  exit 77
fi
"#,
    )
}

fn write_fake_curl(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

output=
url=
printf 'argv=' >>"$PV_TEST_CURL_LOG"
for arg in "$@"; do
  printf '[%s]' "$arg" >>"$PV_TEST_CURL_LOG"
done
printf '\n' >>"$PV_TEST_CURL_LOG"
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o)
      shift
      output=$1
      ;;
    -*)
      ;;
    *)
      url=$1
      ;;
  esac
  shift
done

[ -n "$output" ] || exit 78
case "$url" in
  https://github.com/crazywhalecc/static-php-cli/releases/download/0.0.0/spc-*.tar.gz)
    cp "$PV_TEST_SPC_ARCHIVE" "$output"
    ;;
  https://sources.example.test/php.tar.gz)
    cp "$PV_TEST_PHP_SOURCE_ARCHIVE" "$output"
    ;;
  https://sources.example.test/php-rar.tar.gz)
    cp "$PV_TEST_RAR_SOURCE_ARCHIVE" "$output"
    ;;
  https://sources.example.test/openssl.tar.gz)
    cp "$PV_TEST_OPENSSL_SOURCE_ARCHIVE" "$output"
    ;;
  https://github.com/openssl/openssl/releases/download/openssl-3.5.8/openssl-3.5.8.tar.gz)
    cp "$PV_TEST_OPENSSL_SOURCE_ARCHIVE" "$output"
    ;;
  https://zlib.net/fossils/zlib-1.4.tar.gz)
    cp "$PV_TEST_ZLIB_SOURCE_ARCHIVE" "$output"
    ;;
  https://codeload.github.com/pgvector/pgvector/tar.gz/refs/tags/v0.8.7)
    cp "$PV_TEST_PGVECTOR_SOURCE_ARCHIVE" "$output"
    ;;
  https://sources.example.test/boost.tar.bz2)
    cp "$PV_TEST_BOOST_SOURCE_ARCHIVE" "$output"
    ;;
  *)
    cp "$PV_TEST_SOURCE_ARCHIVE" "$output"
    ;;
esac
"#,
    )
}

fn write_fake_brew(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

case "${1:-}" in
  --prefix)
    case "${2:-}" in
      bison)
        printf '%s\n' "$PV_TEST_BISON_PREFIX"
        ;;
      openssl@3)
        printf '%s\n' "$PV_TEST_OPENSSL_PREFIX"
        ;;
      *)
        exit 78
        ;;
    esac
    ;;
  install)
    case "${2:-}" in
      bison)
        mkdir -p "$PV_TEST_BISON_PREFIX/bin"
        printf '#!/bin/sh\n' >"$PV_TEST_BISON_EXECUTABLE"
        chmod 755 "$PV_TEST_BISON_EXECUTABLE"
        ;;
      openssl@3)
        mkdir -p "$PV_TEST_OPENSSL_PREFIX/include/openssl"
        printf '%s\n' 'openssl fixture' >"$PV_TEST_OPENSSL_PREFIX/include/openssl/ssl.h"
        ;;
      *)
        exit 78
        ;;
    esac
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_caddy(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

log=${PV_TEST_CADDY_LOG:?}
state=${PV_TEST_CADDY_STATE:?}

read_config_path() {
  config=
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --config)
        shift
        config=${1:-}
        ;;
    esac
    shift
  done
  [ -n "$config" ] || exit 78
  printf '%s' "$config"
}

case "${1:-}" in
  version)
    printf '%s\n' 'version' >>"$log"
    printf '%s\n' 'Caddy v2.11.4'
    ;;
  validate)
    shift
    config=$(read_config_path "$@")
    printf 'validate %s\n' "$config" >>"$log"
    if grep -F 'definitely_not_a_caddyfile_directive' "$config" >/dev/null; then
      exit 1
    fi
    ;;
  run)
    shift
    config=$(read_config_path "$@")
    health=$(awk -F '"' '/respond @health/ { print $2; exit }' "$config")
    printf 'run %s health=%s\n' "$config" "$health" >>"$log"
    printf 'pid=%s\nhealth=%s\n' "$$" "$health" >"$state"
    trap 'exit 0' TERM INT
    while :; do
      sleep 1
    done
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_caddy_curl(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

request_log=${PV_TEST_CADDY_CURL_LOG:?}
state=${PV_TEST_CADDY_STATE:?}
method=GET
data_file=
output_file=
write_format=
fail=0
url=

while [ "$#" -gt 0 ]; do
  case "$1" in
    --fail)
      fail=1
      ;;
    --silent | --show-error | --insecure)
      ;;
    -X)
      shift
      method=${1:-}
      ;;
    -H)
      shift
      ;;
    --data-binary)
      shift
      data_file=${1#@}
      ;;
    -o)
      shift
      output_file=${1:-}
      ;;
    -w)
      shift
      write_format=${1:-}
      ;;
    *)
      url=$1
      ;;
  esac
  shift
done

[ -n "$url" ] || exit 2
[ -f "$state" ] || exit 28
pid=$(sed -n 's/^pid=//p' "$state")
[ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || exit 28

scheme=${url%%://*}
url_path=${url#*://}
path=/${url_path#*/}
printf '%s %s %s %s\n' "$method" "$scheme" "$path" "$data_file" >>"$request_log"

status=200
body=
case "$method $path" in
  'GET /config/')
    body='{"apps":{}}'
    ;;
  'GET /health')
    body=$(sed -n 's/^health=//p' "$state")
    ;;
  'GET /proxy/check')
    body=backend-v1
    ;;
  'POST /load')
    [ -n "$data_file" ] || exit 2
    if grep -F 'definitely_not_a_caddyfile_directive' "$data_file" >/dev/null; then
      status=400
      body=invalid
    else
      health=$(awk -F '"' '/respond @health/ { print $2; exit }' "$data_file")
      current_pid=$(sed -n 's/^pid=//p' "$state")
      temporary_state="$state.$$"
      printf 'pid=%s\nhealth=%s\n' "$current_pid" "$health" >"$temporary_state"
      mv "$temporary_state" "$state"
    fi
    ;;
  *)
    status=404
    body=not-found
    ;;
esac

if [ -n "$output_file" ]; then
  printf '%s' "$body" >"$output_file"
elif [ -z "$write_format" ]; then
  printf '%s' "$body"
fi
if [ -n "$write_format" ]; then
  printf '%s' "$status"
fi
if [ "$fail" -eq 1 ] && [ "$status" -ge 400 ]; then
  exit 22
fi
"#,
    )
}

fn write_fake_mysql_server(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

for arg in "$@"; do
  case "$arg" in
    --initialize-insecure)
      exit 0
      ;;
  esac
done

exit 0
"#,
    )
}

fn write_fake_mysqladmin_requires_tcp(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

protocol=
command=
for arg in "$@"; do
  case "$arg" in
    --protocol=*)
      protocol=${arg#--protocol=}
      ;;
    ping | shutdown)
      command=$arg
      ;;
  esac
done

[ "$protocol" = "tcp" ] || exit 70
case "$command" in
  ping | shutdown) exit 0 ;;
  *) exit 78 ;;
esac
"#,
    )
}

fn write_fake_mysql_requires_tcp(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

protocol=
host=
port=
for arg in "$@"; do
  case "$arg" in
    --protocol=*)
      protocol=${arg#--protocol=}
      ;;
    --host=*)
      host=${arg#--host=}
      ;;
    --port=*)
      port=${arg#--port=}
      ;;
  esac
done

[ "$protocol" = "tcp" ] || exit 70
[ "$host" = "127.0.0.1" ] || exit 71
[ -n "$port" ] || exit 72
printf '%s\n' 1
"#,
    )
}

fn write_fake_lipo(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

[ "${1:-}" = "-archs" ] || exit 78
binary=${2:-}
archs=$PV_TEST_LIPO_ARCHS
case "$binary" in
  */lib/php/extensions/*.so)
    archs=${PV_TEST_EXTENSION_LIPO_ARCHS:-arm64}
    ;;
  */bin/frankenphp)
    archs=${PV_TEST_FRANKENPHP_LIPO_ARCHS:-arm64}
    ;;
esac
printf '%s\n' "$archs"
"#,
    )
}

fn write_fake_otool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

binary=${2:-}
macho_libraries=${PV_TEST_MACHO_LIBRARIES:-}
macho_minos=${PV_TEST_MACHO_MINOS:-}
macho_rpaths=${PV_TEST_MACHO_RPATHS:-}
case "$binary" in
  */lib/php/extensions/*.so)
    macho_minos=${PV_TEST_EXTENSION_MACHO_MINOS:-13.0}
    if [ "${PV_TEST_EXTENSION_MACHO_LIBRARIES+x}" = x ]; then
      macho_libraries=$PV_TEST_EXTENSION_MACHO_LIBRARIES
    fi
    if [ "${PV_TEST_EXTENSION_MACHO_RPATHS+x}" = x ]; then
      macho_rpaths=$PV_TEST_EXTENSION_MACHO_RPATHS
    fi
    ;;
  */bin/frankenphp)
    macho_minos=${PV_TEST_FRANKENPHP_MACHO_MINOS:-13.0}
    if [ "${PV_TEST_FRANKENPHP_MACHO_LIBRARIES+x}" = x ]; then
      macho_libraries=$PV_TEST_FRANKENPHP_MACHO_LIBRARIES
    fi
    if [ "${PV_TEST_FRANKENPHP_MACHO_RPATHS+x}" = x ]; then
      macho_rpaths=$PV_TEST_FRANKENPHP_MACHO_RPATHS
    fi
    ;;
esac

case "${1:-}" in
  -D)
    printf '%s:\n' "$binary"
    case "$binary" in
      */lib/libssl.3.dylib | */lib/libcrypto.3.dylib)
        if [ -n "${PV_TEST_OPENSSL_BUILD_PREFIX:-}" ]; then
          printf '%s/lib/%s\n' "$PV_TEST_OPENSSL_BUILD_PREFIX" "${binary##*/}"
        fi
        ;;
    esac
    ;;
  -L)
    printf '%s:\n' "$binary"
    if [ -n "$macho_libraries" ]; then
      printf '%s\n' "$macho_libraries"
    fi
    ;;
  -l)
    cat <<EOF
Load command 1
      cmd LC_BUILD_VERSION
  cmdsize 32
 platform MACOS
    minos $macho_minos
      sdk 15.0
EOF
    if [ -n "$macho_rpaths" ]; then
      load_command=2
      printf '%s\n' "$macho_rpaths" | while IFS= read -r macho_rpath; do
        if [ "$macho_rpath" = "__PV_TEST_STATICPHP_BUILDROOT_LIB__" ]; then
          macho_rpath=$PV_TEST_STATICPHP_BUILDROOT_LIB
        fi
        if [ -n "${PV_TEST_REMOVED_RPATHS_LOG:-}" ] \
          && grep -Fqx "$binary|$macho_rpath" "$PV_TEST_REMOVED_RPATHS_LOG"; then
          continue
        fi
        cat <<EOF
Load command $load_command
          cmd LC_RPATH
      cmdsize 32
         path $macho_rpath (offset 12)
EOF
        load_command=$((load_command + 1))
      done
    fi
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_macho_file(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

file_path=${2:-}
case "$file_path" in
  *.a) printf '%s\n' 'current ar archive' ;;
  */README | *.h | *.pc | *.txt) printf '%s\n' 'ASCII text' ;;
  *) printf '%s\n' 'Mach-O 64-bit dynamically linked shared library' ;;
esac
"#,
    )
}

fn write_fake_make(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

build_dir=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -C)
      shift
      build_dir=${1:-}
      ;;
  esac
  shift
done

[ -n "$build_dir" ] || exit 78
mkdir -p "$build_dir/src"
cat >"$build_dir/src/redis-server" <<'EOF'
redis-server fixture
EOF
cat >"$build_dir/src/redis-cli" <<'EOF'
redis-cli fixture
EOF
chmod 755 "$build_dir/src/redis-server" "$build_dir/src/redis-cli"
"#,
    )
}

fn write_fake_mysql_make(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

printf 'make=' >>"$PV_TEST_OPENSSL_BUILD_LOG"
for arg in "$@"; do
  printf '[%s]' "$arg" >>"$PV_TEST_OPENSSL_BUILD_LOG"
done
printf '\n' >>"$PV_TEST_OPENSSL_BUILD_LOG"

[ -f .pv-openssl-prefix ] || exit 78
case "${1:-}" in
  install_sw)
    openssl_prefix=$(cat .pv-openssl-prefix)
    mkdir -p "$openssl_prefix/include/openssl" "$openssl_prefix/lib"
    printf '%s\n' 'openssl fixture' >"$openssl_prefix/include/openssl/ssl.h"
    printf '%s\n' 'libssl fixture' >"$openssl_prefix/lib/libssl.3.dylib"
    printf '%s\n' 'libcrypto fixture' >"$openssl_prefix/lib/libcrypto.3.dylib"
    ;;
  -j)
    [ -n "${2:-}" ] || exit 78
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_postgres_make(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

if [ -f .pv-openssl-prefix ]; then
  printf 'make=' >>"$PV_TEST_OPENSSL_BUILD_LOG"
  for argument in "$@"; do
    printf '[%s]' "$argument" >>"$PV_TEST_OPENSSL_BUILD_LOG"
  done
  printf '\n' >>"$PV_TEST_OPENSSL_BUILD_LOG"
  case "${1:-}" in
    install_sw)
      openssl_prefix=$(cat .pv-openssl-prefix)
      mkdir -p "$openssl_prefix/include/openssl" "$openssl_prefix/lib"
      printf '%s\n' 'openssl fixture' >"$openssl_prefix/include/openssl/ssl.h"
      case "$PV_RECIPE_PLATFORM" in
        linux-*)
          printf '%s\n' 'int crypto_fixture(void) { return 2; }' > crypto.c
          printf '%s\n' 'int crypto_fixture(void); int ssl_fixture(void) { return crypto_fixture() + 1; }' > ssl.c
          cc -shared -fPIC crypto.c -Wl,-soname,libcrypto.so.3 -o "$openssl_prefix/lib/libcrypto.so.3"
          cc -shared -fPIC ssl.c -L"$openssl_prefix/lib" -l:libcrypto.so.3 -Wl,-soname,libssl.so.3 -o "$openssl_prefix/lib/libssl.so.3"
          ;;
        *)
          printf '%s\n' 'libssl fixture' >"$openssl_prefix/lib/libssl.3.dylib"
          printf '%s\n' 'libcrypto fixture' >"$openssl_prefix/lib/libcrypto.3.dylib"
          ;;
      esac
      ;;
    -j)
      [ -n "${2:-}" ] || exit 78
      ;;
    *)
      exit 78
      ;;
  esac
  exit 0
fi

if [ -f .pv-zlib-configured ]; then
  [ "$3" = libz.a ] || exit 78
  : >libz.a
  exit 0
fi

if [ -f vector.control ]; then
  case "$1" in -j) shift 2 ;; esac
  pg_config=${1#PG_CONFIG=}
  [ -x "$pg_config" ] && [ "$2" = OPTFLAGS= ] || exit 78
  if [ "${3:-}" = install ]; then
    install_prefix=${pg_config%/bin/pg_config}
    cp vector.control "$install_prefix/share/extension/"
    case "$PV_RECIPE_PLATFORM" in
      linux-*) cp "$install_prefix/lib/postgresql/pgcrypto.so" "$install_prefix/lib/postgresql/vector.so" ;;
      *) cp "$install_prefix/lib/postgresql/pgcrypto.dylib" "$install_prefix/lib/postgresql/vector.dylib" ;;
    esac
  fi
  exit 0
fi

printf 'make=' >>"$PV_TEST_MAKE_LOG"
for argument in "$@"; do
  printf '[%s]' "$argument" >>"$PV_TEST_MAKE_LOG"
done
printf '\n' >>"$PV_TEST_MAKE_LOG"

[ -f .pv-postgres-prefix ] || exit 78
install_prefix=$(cat .pv-postgres-prefix)
case "${1:-}" in
  -j)
    [ "${3:-}" = world-bin ] || exit 78
    [ "$#" -eq 4 ] || exit 78
    [ "${4:-}" = "pkglibdir=$install_prefix/lib/postgresql" ] || exit 78
    ;;
  install-world-bin)
    [ "$#" -eq 2 ] || exit 78
    [ "${2:-}" = "pkglibdir=$install_prefix/lib/postgresql" ] || exit 78
    mkdir -p \
      "$install_prefix/bin" \
      "$install_prefix/lib/postgresql/pgxs/src/test/regress" \
      "$install_prefix/share/extension"
    for binary in postgres initdb pg_ctl psql pg_dump pg_restore pg_config; do
      printf '%s fixture\n' "$binary" >"$install_prefix/bin/$binary"
      chmod 755 "$install_prefix/bin/$binary"
    done
    printf '%s\n' 'postgres catalog fixture' >"$install_prefix/share/postgres.bki"
    printf '%s\n' 'static archive fixture' >"$install_prefix/lib/libpgcommon.a"
    printf '%s\n' 'pg_regress fixture' >"$install_prefix/lib/postgresql/pgxs/src/test/regress/pg_regress"
    chmod 755 "$install_prefix/lib/postgresql/pgxs/src/test/regress/pg_regress"
    for extension in pg_trgm pgcrypto sslinfo; do
      printf '%s fixture\n' "$extension" >"$install_prefix/lib/postgresql/$extension.dylib"
    done
    case "$PV_RECIPE_PLATFORM" in
      linux-*)
        openssl_prefix=$PV_TEST_OPENSSL_BUILD_PREFIX
        printf '%s\n' 'int ssl_fixture(void); int pq_fixture(void) { return ssl_fixture(); }' > pq.c
        cc -shared -fPIC pq.c -L"$openssl_prefix/lib" -l:libssl.so.3 -Wl,-soname,libpq.so.5 -Wl,-rpath,/tmp/pv/build/lib -o "$install_prefix/lib/libpq.so.5.17"
        ln -s libpq.so.5.17 "$install_prefix/lib/libpq.so.5"
        ln -s libpq.so.5 "$install_prefix/lib/libpq.so"
        printf '%s\n' 'int pq_fixture(void); int main(void) { return pq_fixture() != 3; }' > main.c
        for relative in bin/postgres bin/initdb bin/pg_ctl bin/psql bin/pg_dump bin/pg_restore bin/pg_config lib/postgresql/pgxs/src/test/regress/pg_regress; do
          cc main.c -L"$install_prefix/lib" -l:libpq.so.5 -L"$openssl_prefix/lib" -l:libssl.so.3 -l:libcrypto.so.3 -Wl,-rpath,/tmp/pv/build/lib -o "$install_prefix/$relative"
        done
        rm "$install_prefix/lib/postgresql/"*.dylib
        printf '%s\n' 'int pg_fixture(void) { return 1; }' > module.c
        for extension in pg_trgm pgcrypto sslinfo; do
          cc -shared -fPIC module.c -o "$install_prefix/lib/postgresql/$extension.so"
        done
        if [ -n "${PV_TEST_POSTGRES_INVALID_ELF:-}" ]; then
          printf '%s\n' 'GLIBC_2.36 { global: pg_fixture; local: *; };' > newer.map
          cc -shared -fPIC module.c -Wl,--version-script=newer.map -o "$install_prefix/lib/postgresql/pg_trgm.so"
        fi
        ;;
    esac
    while IFS= read -r extension; do
      [ "$extension" != vector ] || continue
      if [ -n "${PV_TEST_POSTGRES_INSTALL_MISMATCHED_CATALOG:-}" ] && [ "$extension" = unaccent ]; then
        continue
      fi
      printf '%s control fixture\n' "$extension" >"$install_prefix/share/extension/$extension.control"
    done <"$PV_TEST_POSTGRES_EXTENSION_CATALOG"
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_postgres_shasum(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

file_path=${3:-}
case "${file_path##*/}" in
  openssl-3.5.8.tar.gz | openssl-3.5.8.tar.gz.tmp.*)
    checksum=a8f84a39918ec6415ce765d9b429d313ba97b8143169c172e734b9514464f5b2
    ;;
  zlib-1.4.tar.gz | zlib-1.4.tar.gz.tmp.*)
    checksum=02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584
    ;;
  pgvector-0.8.7.tar.gz | pgvector-0.8.7.tar.gz.tmp.*)
    checksum=cac0b10c360f05b2d521200105ba3697e773d4cd3731f5a915a7e37ebe0bea85
    ;;
  postgresql-17.12.tar.gz | postgresql-17.12.tar.gz.tmp.* | postgresql-18.7.tar.gz | postgresql-18.7.tar.gz.tmp.*)
    if [ -n "${PV_TEST_USE_REAL_POSTGRES_SOURCE_HASH:-}" ]; then
      exec /usr/bin/shasum "$@"
    fi
    checksum=$PV_TEST_SOURCE_SHA256
    ;;
  *)
    exec /usr/bin/shasum "$@"
    ;;
esac
printf '%s  %s\n' "$checksum" "$file_path"
"#,
    )
}

fn write_fake_openssl_perl(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

configure_script=${1:-}
shift || true
[ "${configure_script##*/}" = "Configure" ] || exit 78

configure_target=${1:-}
shift || true
prefix=
openssl_dir=
for arg in "$@"; do
  case "$arg" in
    --prefix=*)
      prefix=${arg#--prefix=}
      ;;
    --openssldir=*)
      openssl_dir=${arg#--openssldir=}
      ;;
  esac
done

[ -n "$configure_target" ] || exit 78
[ -n "$prefix" ] || exit 78
[ -n "$openssl_dir" ] || exit 78
case "$PV_RECIPE_PLATFORM" in
  linux-*)
    [ -z "${MACOSX_DEPLOYMENT_TARGET:-}" ] || exit 79
    case " $* " in *' --libdir=lib '*) ;; *) exit 79 ;; esac
    ;;
  *) [ "$MACOSX_DEPLOYMENT_TARGET" = "13.0" ] || exit 79 ;;
esac

printf 'configure-target=%s deployment=%s prefix=%s openssldir=%s ldflags=%s\n' \
  "$configure_target" \
  "${MACOSX_DEPLOYMENT_TARGET:-}" \
  "$prefix" \
  "$openssl_dir" \
  "${LDFLAGS:-}" >>"$PV_TEST_OPENSSL_BUILD_LOG"
printf '%s\n' "$prefix" >.pv-openssl-prefix
"#,
    )
}

fn write_fake_postgres_initdb(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

printf 'argv=' >"$PV_TEST_POSTGRES_INITDB_LOG"
data_dir=
while [ "$#" -gt 0 ]; do
  printf '[%s]' "$1" >>"$PV_TEST_POSTGRES_INITDB_LOG"
  case "$1" in
    -D)
      shift
      data_dir=${1:-}
      printf '[%s]' "$data_dir" >>"$PV_TEST_POSTGRES_INITDB_LOG"
      ;;
  esac
  shift
done
printf '\n' >>"$PV_TEST_POSTGRES_INITDB_LOG"

[ -n "$data_dir" ] || exit 78
mkdir -p "$data_dir"
"#,
    )
}

fn write_fake_postgres_pg_ctl(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

data_dir=
action=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -D)
      shift
      data_dir=${1:-}
      ;;
    start | stop)
      action=$1
      ;;
  esac
  shift
done

[ -n "$data_dir" ] || exit 78
[ -n "$action" ] || exit 78
printf 'action=%s' "$action" >>"$PV_TEST_POSTGRES_PG_CTL_LOG"
if [ "$action" = start ]; then
  printf ' config=' >>"$PV_TEST_POSTGRES_PG_CTL_LOG"
  while IFS= read -r line; do
    printf '[%s]' "$line" >>"$PV_TEST_POSTGRES_PG_CTL_LOG"
  done <"$data_dir/postgresql.conf"
fi
printf '\n' >>"$PV_TEST_POSTGRES_PG_CTL_LOG"
"#,
    )
}

fn write_fake_postgres_psql(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

host=
port=
user=
database=
sql=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h)
      shift
      host=${1:-}
      ;;
    -p)
      shift
      port=${1:-}
      ;;
    -U)
      shift
      user=${1:-}
      ;;
    -d)
      shift
      database=${1:-}
      ;;
    -v)
      shift
      ;;
    -c)
      shift
      sql=${1:-}
      ;;
  esac
  shift
done

[ "$host" = 127.0.0.1 ] || exit 78
case "$port" in '' | *[!0-9]*) exit 78 ;; esac
[ "$user" = pv_root ] || exit 78
[ -n "$database" ] || exit 78
[ "${PGPASSWORD:-}" = pv_local_password ] || exit 78

case "$sql" in
  "DROP DATABASE \"$database\"")
    exit 79
    ;;
  'SELECT 1')
    printf '%s\n' 1
    ;;
  "SELECT value = 'compressed round trip' FROM restore_smoke")
    printf '%s\n' t
    ;;
  *'EXPLAIN (COSTS OFF) SELECT id FROM vector_smoke'*)
    printf '%s\n' '  ->  Index Scan using vector_smoke_hnsw on vector_smoke'
    ;;
  *'SELECT (SELECT id FROM vector_smoke'*)
    printf '%s\n' t
    ;;
  'COPY (SELECT name FROM pg_available_extensions ORDER BY name) TO STDOUT')
    cat "$PV_POSTGRES_EXTENSION_CATALOG"
    ;;
  'COPY (SELECT extname FROM pg_extension ORDER BY extname) TO STDOUT')
    printf '%s\n' plpgsql
    ;;
  CREATE\ EXTENSION* | *gin_trgm_ops* | *'FROM trgm_smoke'* | *"digest('pv', 'sha256')"* | *'NOT ssl_is_used()'*)
    printf '%s\n' "$sql" >>"$PV_TEST_POSTGRES_PSQL_LOG"
    case "$sql" in
      SELECT*) printf '%s\n' t ;;
    esac
    ;;
  *)
    ;;
esac
"#,
    )
}

fn write_fake_mysql_cmake(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

printf 'argv=' >>"$PV_TEST_CMAKE_LOG"
for arg in "$@"; do
  printf '[%s]' "$arg" >>"$PV_TEST_CMAKE_LOG"
done
printf '\n' >>"$PV_TEST_CMAKE_LOG"

case "${1:-}" in
  -S)
    build_dir=
    install_dir=
    bison_executable=
    with_ssl=
    while [ "$#" -gt 0 ]; do
      case "$1" in
        -B)
          shift
          build_dir=${1:-}
          ;;
        -DCMAKE_INSTALL_PREFIX=*)
          install_dir=${1#-DCMAKE_INSTALL_PREFIX=}
          ;;
        -DBISON_EXECUTABLE=*)
          bison_executable=${1#-DBISON_EXECUTABLE=}
          ;;
        -DWITH_SSL=*)
          with_ssl=${1#-DWITH_SSL=}
          ;;
      esac
      shift
    done
    [ -n "$build_dir" ] || exit 78
    [ -n "$install_dir" ] || exit 78
    [ "$bison_executable" = "$PV_TEST_BISON_EXECUTABLE" ] || exit 81
    [ "$with_ssl" = "$PV_TEST_OPENSSL_PREFIX" ] || exit 82
    mkdir -p "$build_dir"
    printf '%s\n' "$install_dir" >"$build_dir/install-prefix"
    ;;
  --build)
    [ -n "${2:-}" ] || exit 78
    ;;
  --install)
    build_dir=${2:-}
    [ -n "$build_dir" ] || exit 78
    install_dir=$(cat "$build_dir/install-prefix")
    mkdir -p "$install_dir/bin" "$install_dir/lib"
    for binary in mysqld mysql mysqladmin; do
      printf '%s fixture\n' "$binary" >"$install_dir/bin/$binary"
      chmod 755 "$install_dir/bin/$binary"
    done
    if [ -n "${PV_TEST_MYSQL_INSTALL_BROKEN_PLUGIN_SYMLINK:-}" ]; then
      mkdir -p "$install_dir/lib/plugin"
      ln -s ../../lib/libfido2.1.dylib "$install_dir/lib/plugin/authentication_fido_client.so"
    fi
    if [ -n "${PV_TEST_MYSQL_INSTALL_BROKEN_REQUIRED_SYMLINK:-}" ]; then
      ln -s missing-libmysqlclient.dylib "$install_dir/lib/libmysqlclient-required.dylib"
    fi
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_cpu_tools(directory: &Utf8Path) -> Result<()> {
    write_executable(
        &directory.join("nproc"),
        "#!/bin/sh\n[ \"$#\" -eq 0 ] || exit 78\nprintf '%s\\n' 1\n",
    )?;
    write_executable(
        &directory.join("sysctl"),
        r#"#!/bin/sh
set -eu

[ "${1:-}" = "-n" ] || exit 78
[ "${2:-}" = "hw.ncpu" ] || exit 78
printf '%s\n' 1
"#,
    )
}

fn write_fake_compiler(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

[ "${1:-}" = "--version" ] || exit 78
printf '%s\n' 'Apple clang version 17.0.0 (clang-1700.0.13.5)'
"#,
    )
}

fn write_fake_uname(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

case "${1:-}" in
  -s) printf '%s\n' Darwin ;;
  -m) printf '%s\n' "${PV_TEST_UNAME_ARCH:-arm64}" ;;
  *) exit 78 ;;
esac
"#,
    )
}

fn write_fake_xcrun(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

case "$*" in
  '--sdk macosx --show-sdk-version') printf '%s\n' '15.5' ;;
  '--sdk macosx --show-sdk-path') printf '%s\n' '/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX15.5.sdk' ;;
  '--find clang') printf '%s\n' "$PV_TEST_COMPILER_PATH" ;;
  *) exit 78 ;;
esac
"#,
    )
}

fn write_fake_xcodebuild(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

[ "${1:-}" = "-version" ] || exit 78
printf '%s\n' 'Xcode 16.4'
printf '%s\n' 'Build version 16F6'
"#,
    )
}

fn write_fake_unzip(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

extract_dir=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -d)
      shift
      extract_dir=${1:-}
      ;;
  esac
  shift
done

[ -n "$extract_dir" ] || exit 78
mkdir -p "$extract_dir"
cat >"$extract_dir/rustfs" <<'EOF'
rustfs fixture
EOF
chmod 755 "$extract_dir/rustfs"
"#,
    )
}

fn write_fake_signing_otool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

[ "${1:-}" = "-L" ] || exit 78
case "${2##*/}" in
  mysql | mysqladmin | libmysqlclient.dylib)
    printf '%s:\n' "$2"
    ;;
  *)
    exit 1
    ;;
esac
"#,
    )
}

fn write_fake_install_name_otool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

mode=${1:-}
binary=${2:-}

case "$mode" in
  -D)
    printf '%s:\n' "$binary"
    case "$binary" in
      */lib/libmysqlclient.dylib)
        printf '%s/lib/libmysqlclient.dylib\n' "$PV_TEST_INSTALL_DIR"
        ;;
      */lib/libssl.3.dylib)
        printf '%s/lib/libssl.3.dylib\n' "$PV_TEST_OPENSSL_PREFIX"
        ;;
    esac
    ;;
  -L)
    case "$binary" in
      */bin/mysql | */lib/libmysqlclient.dylib | */lib/libssl.3.dylib | */lib/plugin/auth.so | */lib/postgresql/extension.so)
        printf '%s:\n' "$binary"
        printf '\t%s/lib/libmysqlclient.dylib (compatibility version 1.0.0, current version 1.0.0)\n' "$PV_TEST_INSTALL_DIR"
        printf '\t%s/lib/libssl.3.dylib (compatibility version 3.0.0, current version 3.6.2)\n' "$PV_TEST_OPENSSL_PREFIX"
        ;;
      *)
        exit 1
        ;;
    esac
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_install_name_tool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

printf 'argv=' >>"$PV_TEST_INSTALL_NAME_LOG"
for arg in "$@"; do
  printf '[%s]' "$arg" >>"$PV_TEST_INSTALL_NAME_LOG"
done
printf '\n' >>"$PV_TEST_INSTALL_NAME_LOG"

if [ "${1:-}" = "-delete_rpath" ]; then
  printf '%s\n' "${2:-}" >>"$PV_TEST_DELETED_RPATH_LOG"
  printf '%s|%s\n' "${3:-}" "${2:-}" >>"$PV_TEST_REMOVED_RPATHS_LOG"
fi
"#,
    )
}

fn write_fake_rewrite_failure_otool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

mode=${1:-}
binary=${2:-}

case "$mode" in
  -D)
    printf '%s:\n' "$binary"
    printf '%s/lib/%s\n' "$PV_TEST_INSTALL_DIR" "${binary##*/}"
    ;;
  -L)
    printf '%s:\n' "$binary"
    ;;
  *)
    exit 78
    ;;
esac
"#,
    )
}

fn write_fake_first_call_failing_install_name_tool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

count=$(cat "$PV_TEST_INSTALL_NAME_COUNT")
count=$((count + 1))
printf '%s\n' "$count" >"$PV_TEST_INSTALL_NAME_COUNT"
[ "$count" -ne 1 ] || exit 71
exit 0
"#,
    )
}

fn write_fake_pkg_config(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

exit 0
"#,
    )
}

fn write_fake_spc(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

printf 'pwd=%s\n' "$(pwd)" >>"$PV_TEST_SPC_LOG"
printf 'spc-cflags=%s\n' "${CFLAGS:-}" >>"$PV_TEST_SPC_LOG"
printf 'spc-cxxflags=%s\n' "${CXXFLAGS:-}" >>"$PV_TEST_SPC_LOG"
printf 'spc-php-extra-ldflags=%s\n' "${SPC_CMD_VAR_PHP_MAKE_EXTRA_LDFLAGS:-}" >>"$PV_TEST_SPC_LOG"
printf 'spc-frankenphp-ldflags=%s\n' "${frankenphp_LDFLAGS:-}" >>"$PV_TEST_SPC_LOG"
if [ -n "${PKG_CONFIG:-}" ]; then
  printf 'spc-pkg-config=%s\n' "$PKG_CONFIG" >>"$PV_TEST_SPC_LOG"
fi
if [ -n "${PKG_CONFIG_LIBDIR:-}" ]; then
  printf 'spc-pkg-config-libdir=%s\n' "$PKG_CONFIG_LIBDIR" >>"$PV_TEST_SPC_LOG"
fi
printf 'argv=' >>"$PV_TEST_SPC_LOG"
for arg in "$@"; do
  printf '[%s]' "$arg" >>"$PV_TEST_SPC_LOG"
done
printf '\n' >>"$PV_TEST_SPC_LOG"

[ "${1:-}" = "build:php" ] || {
  printf 'unexpected spc command: %s\n' "${1:-}" >&2
  exit 78
}

php_source_dir=
frankenphp_source_dir=
rar_source_dir=
previous_arg=
for arg in "$@"; do
  if [ "$previous_arg" = "--dl-custom-local" ]; then
    source_name=${arg%%:*}
    source_dir=${arg#*:}
    [ -L "source/$source_name" ] || exit 87
    [ "$(readlink "source/$source_name")" = "$source_dir" ] || exit 88
    case "$source_name" in
      php-src) php_source_dir=$source_dir ;;
      frankenphp) frankenphp_source_dir=$source_dir ;;
      ext-rar) rar_source_dir=$source_dir ;;
    esac
  fi
  previous_arg=$arg
done

if [ -n "${PV_TEST_REQUIRE_STATICPHP_PHP83_FRANKENPHP_PATCH_CONTEXT:-}" ]; then
  [ -n "$php_source_dir" ] || exit 89
  [ -n "$frankenphp_source_dir" ] || exit 79
  [ -f "$frankenphp_source_dir/build/php.m4" ] || exit 80
  patch --dry-run -R -d "$frankenphp_source_dir" -p1 \
    <"$PV_TEST_STATICPHP_PHP83_AVX512_PATCH" >/dev/null || exit 81
  for extension in pdo_pgsql pgsql; do
    grep -F -x '  LIBS="-lpgcommon -lpgport $LIBS"' \
      "$php_source_dir/ext/$extension/config.m4" >/dev/null || exit 90
  done
fi

case " $* " in
  *" --build-shared="*xdebug*)
    [ -n "$php_source_dir" ] || exit 82
    [ -L "$php_source_dir/m4" ] || exit 83
    [ "$(readlink "$php_source_dir/m4")" = "ext/xdebug/m4" ] || exit 84
    ;;
esac

case " $* " in
  *" --build-shared="*rar*)
    [ -n "$rar_source_dir" ] || exit 85
    grep -F -x 'extra_cxxflags="-std=c++11 -Wall $cxxflags_null"' "$rar_source_dir/config.m4" >/dev/null || exit 86
    ;;
esac

mkdir -p buildroot/bin
built_target=
case " $* " in
  *" --build-cli "*)
    printf '%s\n' '#!/bin/sh' >buildroot/bin/php
    built_target=1
    ;;
esac
case " $* " in
  *" --build-frankenphp "*)
    printf '%s\n' '#!/bin/sh' >buildroot/bin/frankenphp
    built_target=1
    ;;
esac
[ -n "$built_target" ] || {
  printf '%s\n' 'missing StaticPHP build target flag' >&2
  exit 78
}
for arg in "$@"; do
  case "$arg" in
    --build-shared=*)
      mkdir -p buildroot/lib/php/extensions
      old_ifs=$IFS
      IFS=,
      for extension in ${arg#--build-shared=}; do
        [ -n "$extension" ] || continue
        printf '%s\n' "$extension module" >"buildroot/lib/php/extensions/$extension.so"
      done
      IFS=$old_ifs
      ;;
  esac
done

case "$PV_RECIPE_PLATFORM" in
  linux-*)
    printf 'spc-libc=%s\nspc-target=%s\nspc-concurrency=%s\n' \
      "${SPC_LIBC:-}" "${SPC_TARGET:-}" "${SPC_CONCURRENCY:-}" >>"$PV_TEST_SPC_LOG"
    [ "${SPC_LIBC:-}" = glibc ] || exit 91
    [ -z "${SPC_TARGET:-}" ] || exit 92
    [ "${SPC_CONCURRENCY:-}" = 2 ] || exit 93
    [ -z "${MACOSX_DEPLOYMENT_TARGET:-}" ] || exit 94
    mkdir -p buildroot/include/webp
    printf '%s\n' '/* libwebp has no FrankenPHP helper declarations. */' >buildroot/include/webp/types.h
    printf '%s\n' '#include "types.h"' 'void *helper = (void *)__hash_update_string__;' | \
      cc ${frankenphp_CFLAGS:-} -I"$PWD/buildroot/include/webp" -Werror -x c -fsyntax-only -
    cat >sapi.c <<'C'
#include <dlfcn.h>
#include <stdio.h>
int pv_fixture_api(void) { return 42; }
int main(int argc, char **argv) {
    if (argc != 2) return 1;
    void *module = dlopen(argv[1], RTLD_NOW);
    if (!module) { fprintf(stderr, "%s\n", dlerror()); return 2; }
    int (*entry)(void) = dlsym(module, "module_entry");
    int result = entry && entry() == 42 ? 0 : 3;
    dlclose(module);
    return result;
}
C
    for binary in php frankenphp; do
      [ -f "buildroot/bin/$binary" ] || continue
      case "$binary" in
        php) linker_flags=$SPC_CMD_VAR_PHP_MAKE_EXTRA_LDFLAGS ;;
        frankenphp) linker_flags=$frankenphp_LDFLAGS ;;
      esac
      cc sapi.c $linker_flags -ldl -o "buildroot/bin/$binary"
    done
    printf '%s\n' 'extern int pv_fixture_api(void);' \
      'int module_entry(void) { return pv_fixture_api(); }' >module.c
    for module in buildroot/lib/php/extensions/*.so; do
      [ -f "$module" ] || continue
      if [ "${PV_TEST_PHP_INVALID_ELF:-}" = 1 ] && [ "${module##*/}" = redis.so ]; then
        printf '%s\n' 'GLIBC_2.36 { global: module_entry; local: *; };' >newer.map
        cc -shared -fPIC module.c -Wl,--version-script=newer.map -o "$module"
      else
        cc -shared -fPIC module.c -Wl,-rpath,"$PWD/buildroot/lib" -o "$module"
      fi
    done
    ;;
esac
"#,
    )
}

fn write_fake_codesign(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu
last_argument=
printf 'argv=' >>"$PV_TEST_CODESIGN_LOG"
for arg in "$@"; do
  printf '[%s]' "$arg" >>"$PV_TEST_CODESIGN_LOG"
  last_argument=$arg
done
printf '\n' >>"$PV_TEST_CODESIGN_LOG"

case "${PV_TEST_CODESIGN_REQUIRES_INSTALL_NAME:-}:$last_argument" in
  1:*/openssl-3.5.8/lib/libssl.3.dylib | 1:*/openssl-3.5.8/lib/libcrypto.3.dylib)
    grep -F "[$last_argument]" "$PV_TEST_INSTALL_NAME_LOG" >/dev/null || exit 79
    ;;
esac
"#,
    )
}

fn write_fake_first_call_failing_codesign(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu

count=$(cat "$PV_TEST_CODESIGN_COUNT")
count=$((count + 1))
printf '%s\n' "$count" >"$PV_TEST_CODESIGN_COUNT"
[ "$count" -ne 1 ] || exit 71
exit 0
"#,
    )
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_source_archive(path: &Utf8Path, top_level_dir: &str) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    let content = b"source fixture";
    let mut header = Header::new_gnu();
    header.set_path(format!("{top_level_dir}/README.md"))?;
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append(&header, content as &[u8])?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_php_source_archive(path: &Utf8Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    append_archive_file(
        &mut builder,
        "php-source/build/php.m4",
        PHP_83_AVX512_ORIGINAL_M4.as_bytes(),
    )?;
    append_archive_file(
        &mut builder,
        "php-source/ext/pdo_pgsql/config.m4",
        PHP_83_PDO_PGSQL_ORIGINAL_M4.as_bytes(),
    )?;
    append_archive_file(
        &mut builder,
        "php-source/ext/pgsql/config.m4",
        PHP_83_PGSQL_ORIGINAL_M4.as_bytes(),
    )?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_rar_source_archive(path: &Utf8Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    append_archive_file(
        &mut builder,
        "php-rar-source/config.m4",
        b"extra_cxxflags=\"-Wall $cxxflags_null\"\n",
    )?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_zlib_source_archive(path: &Utf8Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    append_archive_file(&mut builder, "zlib-source/LICENSE", b"zlib fixture\n")?;
    append_archive_executable(
        &mut builder,
        "zlib-source/configure",
        br#"#!/bin/sh
set -eu
[ "$1" = --static ] || exit 78
case " $CFLAGS " in *' -fPIC '*) ;; *) exit 78 ;; esac
: >.pv-zlib-configured
"#,
    )?;
    builder.into_inner()?.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_pgvector_source_archive(path: &Utf8Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    append_archive_file(
        &mut builder,
        "pgvector-source/LICENSE",
        b"pgvector fixture\n",
    )?;
    append_archive_file(
        &mut builder,
        "pgvector-source/vector.control",
        b"vector control fixture\n",
    )?;
    builder.into_inner()?.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_postgres_source_archive(path: &Utf8Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);

    append_archive_executable(
        &mut builder,
        "postgres-source/configure",
        br#"#!/bin/sh
set -eu

printf 'argv=' >"$PV_TEST_CONFIGURE_LOG"
prefix=
with_ssl=false
with_includes=false
with_libraries=false
disable_rpath=false
for argument in "$@"; do
  printf '[%s]' "$argument" >>"$PV_TEST_CONFIGURE_LOG"
  case "$argument" in
    --prefix=*) prefix=${argument#--prefix=} ;;
    --with-ssl=openssl) with_ssl=true ;;
    --with-includes=*) with_includes=true ;;
    --with-libraries=*) with_libraries=true ;;
    --disable-rpath) disable_rpath=true ;;
  esac
done
printf '\n' >>"$PV_TEST_CONFIGURE_LOG"

[ -n "$prefix" ] || exit 78
[ "$with_ssl" = true ] || exit 78
[ "$with_includes" = true ] || exit 78
[ "$with_libraries" = true ] || exit 78
case "$PV_RECIPE_PLATFORM" in
  linux-*)
    [ "$disable_rpath" = true ] || exit 79
    case "${CFLAGS:-} ${LDFLAGS:-}" in *-mmacosx*) exit 79 ;; esac
    ;;
esac
printf '%s\n' "$prefix" >.pv-postgres-prefix
"#,
    )?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_openssl_source_archive(path: &Utf8Path) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);

    append_archive_file(
        &mut builder,
        "openssl-source/Configure",
        b"openssl configure\n",
    )?;
    append_archive_file(
        &mut builder,
        "openssl-source/LICENSE.txt",
        b"OpenSSL fixture license\n",
    )?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

fn write_backing_source_archive(
    path: &Utf8Path,
    recipe: BackingBuildRecipe,
    invalid_elf_rpath: bool,
) -> Result<()> {
    if matches!(recipe.source_kind, BackingSourceKind::Redis) {
        return write_redis_source_archive_with_options(path, true, invalid_elf_rpath);
    }
    if recipe.platform.starts_with("linux-") {
        let source = path.with_extension("c");
        let binary = path.with_extension("elf");
        write_file(&source, "int main(void) { return 0; }\n")?;
        let mut command = StdCommand::new("cc");
        command.arg(&source).arg("-o").arg(&binary);
        if invalid_elf_rpath {
            command.arg("-Wl,-rpath,/tmp/build/lib");
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "ELF compilation failed: {}",
            command_output_debug(&output)
        );
        if matches!(recipe.source_kind, BackingSourceKind::ZipBinary) {
            let output = StdCommand::new("python3")
                .args([
                    "-c",
                    "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1], 'w') as archive:\n    archive.write(sys.argv[2], sys.argv[3])",
                ])
                .arg(path)
                .arg(&binary)
                .arg(recipe.resource)
                .output()?;
            assert!(
                output.status.success(),
                "ZIP creation failed: {}",
                command_output_debug(&output)
            );
            return Ok(());
        }
        return write_single_file_archive(path, recipe.resource, &read_bytes(&binary)?);
    }
    if matches!(recipe.source_kind, BackingSourceKind::ZipBinary) {
        write_file(path, "zip fixture\n")
    } else {
        write_single_file_archive(path, recipe.resource, b"binary fixture")
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_single_file_archive(path: &Utf8Path, entry_path: &str, content: &[u8]) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    let mut header = Header::new_gnu();
    header.set_path(entry_path)?;
    header.set_size(content.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append(&header, content)?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_single_binary_source_archive(path: &Utf8Path, binary_name: &str) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    append_archive_file(&mut builder, binary_name, b"#!/bin/sh\n")?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests create source tarball fixtures directly"
)]
fn write_redis_source_archive_with_options(
    path: &Utf8Path,
    include_fast_float_legal_header: bool,
    invalid_elf_rpath: bool,
) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);

    append_archive_file(
        &mut builder,
        "redis-source/src/fixture.c",
        b"int main(void) { return 0; }\n",
    )?;
    let linker_flags = if invalid_elf_rpath {
        "-Wl,-rpath,/tmp/build/lib"
    } else {
        ""
    };
    let makefile = format!(
        "all:\n\ttest \"$(BUILD_TLS)\" = no\n\t$(CC) src/fixture.c -o src/redis-server {linker_flags}\n\t$(CC) src/fixture.c -o src/redis-cli\n"
    );
    append_archive_file(&mut builder, "redis-source/Makefile", makefile.as_bytes())?;

    append_archive_file(
        &mut builder,
        "redis-source/src/redis-server",
        b"redis-server\n",
    )?;
    append_archive_file(&mut builder, "redis-source/src/redis-cli", b"redis-cli\n")?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/hiredis/COPYING",
        b"hiredis license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/lua/COPYRIGHT",
        b"lua license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/hdr_histogram/LICENSE.txt",
        b"hdr histogram bsd license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/hdr_histogram/COPYING.txt",
        b"hdr histogram cc0 license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/fpconv/LICENSE.txt",
        b"fpconv license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/src/fast_float_strtod.c",
        if include_fast_float_legal_header {
            b"/*\nfast_float notice\n*/\n".as_slice()
        } else {
            b"double fast_float_strtod(void) { return 0.0; }\n".as_slice()
        },
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/linenoise/README.markdown",
        b"linenoise notice\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/jemalloc/COPYING",
        b"jemalloc license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/tre/LICENSE",
        b"tre license\n",
    )?;
    append_archive_file(
        &mut builder,
        "redis-source/deps/xxhash/LICENSE",
        b"xxhash license\n",
    )?;

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(())
}

fn append_archive_file<W: std::io::Write>(
    builder: &mut Builder<W>,
    path: &str,
    content: &[u8],
) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_path(path)?;
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append(&header, content)?;
    Ok(())
}

fn append_archive_executable<W: std::io::Write>(
    builder: &mut Builder<W>,
    path: &str,
    content: &[u8],
) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_path(path)?;
    header.set_size(content.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append(&header, content)?;
    Ok(())
}

#[expect(
    clippy::disallowed_types,
    reason = "release tooling tests inspect archive contents"
)]
fn archive_entries(path: &Utf8Path) -> Result<Vec<String>> {
    let file = std::fs::File::open(path)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut entries = Vec::new();

    for entry in archive.entries()? {
        let entry = entry?;
        entries.push(entry.path()?.to_string_lossy().into_owned());
    }

    Ok(entries)
}

#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests read local source archives and compiled fixture payloads"
)]
fn read_bytes(path: &Utf8Path) -> Result<Vec<u8>> {
    Ok(std::fs::read(path)?)
}

fn file_sha256(path: &Utf8Path) -> Result<String> {
    let bytes = read_bytes(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);

    Ok(HEXLOWER.encode(&hasher.finalize()))
}

fn codesigned_file_names(sign_log: &str) -> Vec<String> {
    let mut file_names = Vec::new();
    for line in sign_log.lines() {
        if let Some((_prefix, path)) = line.rsplit_once('[') {
            let path = path.trim_end_matches(']');
            if let Some(file_name) = Utf8Path::new(path).file_name() {
                file_names.push(file_name.to_string());
            }
        }
    }
    file_names.sort();
    file_names
}

#[derive(Debug, PartialEq, Eq)]
struct ErrorSummary {
    kind: &'static str,
    path: String,
    reason: String,
}

impl From<ReleaseError> for ErrorSummary {
    fn from(error: ReleaseError) -> Self {
        match error {
            ReleaseError::SmokeHookFailed { hook, status } => Self {
                kind: "SmokeHookFailed",
                path: file_name(&hook),
                reason: status,
            },
            ReleaseError::SmokeHookTimedOut { hook, timeout } => Self {
                kind: "SmokeHookTimedOut",
                path: file_name(&hook),
                reason: timeout,
            },
            error => Self {
                kind: "Other",
                path: String::new(),
                reason: error.to_string(),
            },
        }
    }
}

fn file_name(path: &str) -> String {
    match Utf8Path::new(path).file_name() {
        Some(file_name) => file_name.to_string(),
        None => path.to_string(),
    }
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests create executable smoke hook fixtures"
)]
fn write_executable(path: &Utf8Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests create executable smoke hook fixtures"
)]
fn write_executable(path: &Utf8Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests create smoke hook fixture directories"
)]
fn create_dir_all(path: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests create and inspect smoke hook fixtures"
)]
fn write_file(path: &Utf8Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests corrupt a reusable dependency fixture"
)]
fn remove_file(path: &Utf8Path) -> Result<()> {
    std::fs::remove_file(path)?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests create and inspect smoke hook fixtures"
)]
fn read_file(path: &Utf8Path) -> Result<String> {
    Ok(std::fs::read_to_string(path)?)
}

#[expect(
    clippy::disallowed_methods,
    reason = "release tooling tests inspect optional smoke hook outputs"
)]
fn read_optional_file(path: &Utf8Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn path_exists(path: &Utf8Path) -> bool {
    path.exists()
}
