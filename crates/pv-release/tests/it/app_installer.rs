use crate::{
    StdCommand, assert_command_success, digest_and_size, run_pv_release, sha256, write_executable,
    write_file,
};
use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::assert_snapshot;
use serde_json::json;
use std::process::Output;

const APP_VERSION: &str = "0.9.0";
const STAGING_BASE_URL: &str = "https://artifacts-staging.pv.prvious.dev";
const AMD64_BINARY: &str = "#!/bin/sh\nprintf '%s\\n' pv-amd64-fixture\n";
const DARWIN: &[&str] = &["darwin-arm64", "darwin-amd64"];

#[test]
fn linux_installer_selects_native_assets_and_installs_the_app_helper_pair() -> Result<()> {
    let mut summaries = Vec::new();
    for (machine, libc) in [
        ("x86_64", "glibc 2.35"),
        ("aarch64", "glibc 2.100"),
        ("arm64", "glibc 3.0"),
    ] {
        let mut fixture = InstallerFixture::for_host("Linux", machine, libc, true)?;
        let output = fixture.command.output()?;
        assert_command_success(&output, machine)?;
        fixture.assert_installed(fake_pv_binary())?;
        let checksum_log = fs_err::read_to_string(&fixture.checksum_log)?;
        let checksum_tools = checksum_log
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect::<Vec<_>>();
        summaries.push(format!(
            "machine={machine} libc={libc}\nchecksum_tools={checksum_tools:?}\nstderr:\n{}\n{}",
            normalize_output(&String::from_utf8(output.stderr)?, &fixture),
            fixture.command_logs()?
        ));
    }
    assert_snapshot!(summaries.join("\n\n"));
    Ok(())
}

#[test]
fn linux_installer_refuses_incompatible_hosts_before_download_or_installation() -> Result<()> {
    let mut summaries = Vec::new();
    for (name, os, machine, libc, systemd) in [
        ("missing glibc", "Linux", "x86_64", "", true),
        ("musl", "Linux", "aarch64", "musl 1.2.5", true),
        ("old glibc", "Linux", "x86_64", "glibc 2.34", true),
        ("single-digit minor", "Linux", "x86_64", "glibc 2.9", true),
        ("no systemd", "Linux", "aarch64", "glibc 2.35", false),
        ("unsupported CPU", "Linux", "riscv64", "glibc 2.35", true),
        ("unsupported OS", "FreeBSD", "x86_64", "glibc 2.35", true),
    ] {
        let mut fixture = InstallerFixture::for_host(os, machine, libc, systemd)?;
        let output = fixture.command.output()?;
        assert!(
            !output.status.success(),
            "{name}: {}",
            command_output_summary(&output)
        );
        assert!(!fixture.home.join(".pv").exists());
        assert!(!fixture.curl_log.exists());
        assert!(!fixture.checksum_log.exists());
        assert!(!fixture.pv_log.exists());
        summaries.push(format!(
            "{name}:\n{}",
            normalize_output(&command_output_summary(&output), &fixture)
        ));
    }
    assert_snapshot!(summaries.join("\n\n"));
    Ok(())
}

#[test]
fn installer_no_setup_installs_release_binaries_metadata_and_symlink() -> Result<()> {
    let mut reports = Vec::new();
    for (machine, translated, binary) in [
        ("arm64", "0", fake_pv_binary()),
        ("x86_64", "0", AMD64_BINARY),
        ("x86_64", "1", fake_pv_binary()),
    ] {
        let mut fixture = InstallerFixture::new()?;
        let output = fixture
            .command
            .arg("--no-setup")
            .env("PV_TEST_UNAME_MACHINE", machine)
            .env("PV_TEST_SYSCTL_TRANSLATED", translated)
            .output()?;
        assert_command_success(&output, machine)?;
        fixture.assert_installed(binary)?;
        assert!(!fixture.pv_log.exists());
        for profile in [".zprofile", ".bash_profile", ".config/fish/config.fish"] {
            assert!(!fixture.home.join(profile).exists());
        }
        reports.push(format!(
            "machine={machine} translated={translated}\n{}",
            fixture.command_logs()?
        ));
    }
    assert_snapshot!(reports.join("\n\n"));
    Ok(())
}

#[test]
fn installer_default_mode_without_a_controlling_terminal_stops_before_download() -> Result<()> {
    // Start Bash in a new session so /dev/tty cannot prompt the test runner.
    let mut command = StdCommand::new("/usr/bin/env");
    command.args([
        "python3",
        "-c",
        r#"import os
import sys

child_process_id = os.fork()
if child_process_id:
    _, status = os.waitpid(child_process_id, 0)
    sys.exit(os.waitstatus_to_exitcode(status))

os.setsid()
os.execv(sys.argv[1], sys.argv[1:])"#,
        "/bin/bash",
    ]);
    let mut fixture = InstallerFixture::prepare(command, DARWIN)?;
    let output = fixture.command.output()?;

    assert!(
        !output.status.success(),
        "installer should require explicit consent without a controlling terminal: {}",
        command_output_summary(&output)
    );
    assert!(!fixture.release_binary().exists());
    assert!(!fixture.active_binary().exists());

    assert!(!fixture.curl_log.exists());
    assert!(!fixture.checksum_log.exists());
    assert!(!fixture.pv_log.exists());
    assert_snapshot!(normalize_output(&command_output_summary(&output), &fixture));

    Ok(())
}

#[test]
fn installer_delegates_setup_flags_and_shell_profiles_to_pv_setup() -> Result<()> {
    let original_profile = "export BEFORE=1\n# >>> PV ENV\nexport SHOULD_STAY=1\n";
    let mut setup_calls = Vec::new();

    for flags in [
        &["--yes"][..],
        &["--yes", "--no-path"],
        &["--non-interactive"],
    ] {
        let mut fixture = InstallerFixture::new()?;
        let profile = fixture.home.join(".zprofile");
        write_file(&profile, original_profile)?;
        let output = fixture
            .command
            .args(flags)
            .env("SHELL", "/bin/zsh")
            .output()?;
        assert_command_success(&output, &flags.join(" "))?;
        fixture.assert_installed(fake_pv_binary())?;
        assert_eq!(fs_err::read_to_string(&profile)?, original_profile);
        let pv_calls = fs_err::read_to_string(&fixture.pv_log)?;
        setup_calls.push(format!("{}: {}", flags.join(" "), pv_calls.trim()));
    }

    assert_snapshot!(setup_calls.join("\n"), @"
    --yes: setup --yes
    --yes --no-path: setup --yes --no-path
    --non-interactive: setup --yes --non-interactive
    ");

    Ok(())
}

#[test]
fn installer_checksum_mismatch_deletes_bad_download_and_does_not_install() -> Result<()> {
    let mut reports = Vec::new();
    for failure in ["app_mismatch", "helper_mismatch"] {
        let mut fixture = InstallerFixture::new()?;
        let output = fixture
            .command
            .arg("--no-setup")
            .env("PV_TEST_CHECKSUM_MODE", failure)
            .output()?;
        assert!(!output.status.success(), "{failure}");
        assert!(!fixture.release_binary().exists());
        assert!(!fixture.release_helper().exists());
        assert!(!fixture.active_binary().exists());
        assert!(!fixture.pv_log.exists());
        assert_download_outputs_were_removed(&fixture.curl_log)?;
        reports.push(format!(
            "{failure}\n{}\n{}",
            normalize_output(&command_output_summary(&output), &fixture),
            fixture.command_logs()?
        ));
    }
    assert_snapshot!(reports.join("\n\n"));
    Ok(())
}

struct InstallerFixture {
    tempdir: Utf8TempDir,
    command: StdCommand,
    home: Utf8PathBuf,
    curl_log: Utf8PathBuf,
    checksum_log: Utf8PathBuf,
    pv_log: Utf8PathBuf,
}

impl InstallerFixture {
    fn new() -> Result<Self> {
        Self::prepare(StdCommand::new("/bin/bash"), DARWIN)
    }

    fn for_host(os: &str, machine: &str, libc: &str, systemd: bool) -> Result<Self> {
        let mut fixture = Self::prepare(
            StdCommand::new("/bin/bash"),
            &["darwin-arm64", "darwin-amd64", "linux-amd64", "linux-arm64"],
        )?;
        if systemd {
            fs_err::create_dir_all(fixture.tempdir.path().join("systemd"))?;
        }
        fixture
            .command
            .arg("--yes")
            .env("PV_TEST_UNAME_OS", os)
            .env("PV_TEST_UNAME_MACHINE", machine)
            .env("PV_TEST_GLIBC", libc)
            .env("PV_TEST_SYSCTL_TRANSLATED", "1")
            .env("SHELL", "/bin/bash");
        Ok(fixture)
    }

    fn prepare(mut command: StdCommand, platforms: &[&str]) -> Result<Self> {
        let tempdir = tempdir()?;
        let root = tempdir.path();
        let records = root.join("records");
        let installer = root.join("install.sh");
        for platform in platforms {
            let binary = if *platform == "darwin-amd64" {
                AMD64_BINARY
            } else {
                fake_pv_binary()
            };
            write_app_record(&records, platform, binary)?;
        }
        let output = run_pv_release([
            "generate-app-installer",
            "--records",
            records.as_str(),
            "--output",
            installer.as_str(),
            "--base-url",
            STAGING_BASE_URL,
        ])?;
        assert_command_success(&output, "generate-app-installer")?;
        // Point the installer's host check at this fixture's systemd directory.
        let script = fs_err::read_to_string(&installer)?
            .replace("/run/systemd/system", root.join("systemd").as_str());
        write_executable(&installer, &script)?;

        let home = root.join("home");
        let fake_bin = root.join("fake-bin");
        let curl_log = root.join("curl.log");
        let checksum_log = root.join("checksum.log");
        let pv_log = root.join("pv.log");
        let download_source = root.join("fake-download/pv");
        let amd64_download_source = root.join("fake-download/pv-amd64");
        let helper_download_source = root.join("fake-download/pv-helper");

        fs_err::create_dir_all(&home)?;
        write_executable(&download_source, fake_pv_binary())?;
        write_executable(&amd64_download_source, AMD64_BINARY)?;
        write_executable(&helper_download_source, fake_helper_binary())?;
        write_fake_curl(&fake_bin.join("curl"))?;
        write_fake_checksum_tool(&fake_bin.join("shasum"))?;
        write_fake_checksum_tool(&fake_bin.join("sha256sum"))?;
        write_fake_uname(&fake_bin.join("uname"))?;
        write_fake_sysctl(&fake_bin.join("sysctl"))?;
        write_executable(
            &fake_bin.join("getconf"),
            "#!/bin/sh\n[ \"$*\" = GNU_LIBC_VERSION ] || exit 2\n[ -n \"${PV_TEST_GLIBC:-}\" ] || exit 1\nprintf '%s\\n' \"$PV_TEST_GLIBC\"\n",
        )?;

        command
            .arg(installer)
            .env("HOME", &home)
            .env("PATH", format!("{fake_bin}:/usr/bin:/bin:/usr/sbin:/sbin"))
            .env("SHELL", "/bin/pv-unsupported-shell")
            .env("PV_TEST_CURL_LOG", &curl_log)
            .env("PV_TEST_CHECKSUM_LOG", &checksum_log)
            .env("PV_TEST_PV_LOG", &pv_log)
            .env("PV_TEST_DOWNLOAD_SOURCE", download_source)
            .env("PV_TEST_AMD64_DOWNLOAD_SOURCE", amd64_download_source)
            .env("PV_TEST_HELPER_DOWNLOAD_SOURCE", helper_download_source)
            .env("PV_TEST_ARM64_SHA256", sha256(fake_pv_binary().as_bytes()))
            .env("PV_TEST_AMD64_SHA256", sha256(AMD64_BINARY.as_bytes()))
            .env("PV_TEST_HELPER_SHA256", helper_sha256())
            .env("PV_TEST_CHECKSUM_MODE", "match")
            .env("PV_TEST_UNAME_OS", "Darwin")
            .env("PV_TEST_UNAME_MACHINE", "arm64")
            .env("PV_TEST_SYSCTL_TRANSLATED", "0");
        Ok(Self {
            tempdir,
            command,
            home,
            curl_log,
            checksum_log,
            pv_log,
        })
    }

    fn assert_installed(&self, binary: &str) -> Result<()> {
        assert_eq!(fs_err::read_to_string(self.release_binary())?, binary);
        assert_eq!(
            fs_err::read_to_string(self.release_helper())?,
            fake_helper_binary()
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs_err::read(
                self.release_helper_metadata()
            )?)?,
            json!({"version":"1.0.0", "protocol_version":1, "sha256":helper_sha256()})
        );
        assert_eq!(
            fs_err::read_link(self.active_binary())?,
            Utf8PathBuf::from(format!("releases/{APP_VERSION}/pv"))
        );
        Ok(())
    }

    fn release_binary(&self) -> Utf8PathBuf {
        self.home.join(format!(".pv/bin/releases/{APP_VERSION}/pv"))
    }

    fn release_helper(&self) -> Utf8PathBuf {
        self.home
            .join(format!(".pv/bin/releases/{APP_VERSION}/pv-helper"))
    }

    fn release_helper_metadata(&self) -> Utf8PathBuf {
        self.home
            .join(format!(".pv/bin/releases/{APP_VERSION}/pv-helper.json"))
    }

    fn active_binary(&self) -> Utf8PathBuf {
        self.home.join(".pv/bin/pv")
    }

    fn command_logs(&self) -> Result<String> {
        let logs = format!(
            "curl:\n{}\n\nchecksum:\n{}\n\npv:\n{}",
            normalize_log_file(&self.curl_log, self)?,
            normalize_log_file(&self.checksum_log, self)?,
            normalize_log_file(&self.pv_log, self)?
        );
        Ok(logs)
    }
}

fn write_app_record(records: &Utf8Path, platform: &str, binary: &str) -> Result<()> {
    let (sha256, size) = digest_and_size(binary.as_bytes());
    let object_key = format!("pv/{APP_VERSION}/pv-{platform}");
    let helper_object_key = format!("pv/{APP_VERSION}/pv-helper-1.0.0-{platform}");
    let (helper_sha256, helper_size) = digest_and_size(fake_helper_binary().as_bytes());
    let record = json!({
        "schema_version": 2,
        "channel": "stable",
        "version": APP_VERSION,
        "minimum_pv_version": "0.1.0",
        "published_at": "2026-06-13T12:00:00Z",
        "platform": platform,
        "object_key": object_key,
        "sha256": sha256,
        "size": size,
        "helper": {
            "version": "1.0.0",
            "protocol_version": 1,
            "object_key": helper_object_key,
            "sha256": helper_sha256,
            "size": helper_size,
        },
        "provenance": {
            "source_url": "https://github.com/prvious/pv/archive/refs/tags/v0.9.0.tar.gz",
            "source_sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "recipe": ".github/workflows/app-release.yml",
            "pv_commit": "0123456789abcdef0123456789abcdef01234567",
            "build_run_id": "installer-contract-test",
        },
    });
    let json = format!("{}\n", serde_json::to_string_pretty(&record)?);
    write_file(
        &records.join(format!("pv-{APP_VERSION}-{platform}.json")),
        json,
    )
}

fn command_output_summary(output: &Output) -> String {
    format!(
        "code={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn fake_pv_binary() -> &'static str {
    r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >>"$PV_TEST_PV_LOG"
case "${1:-}" in
  setup)
    exit 0
    ;;
  env)
    printf '%s\n' 'export PATH="$HOME/.pv/bin:$PATH"'
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#
}

fn fake_helper_binary() -> &'static str {
    "#!/bin/sh\nprintf '%s\\n' pv-helper-fixture\n"
}

fn helper_sha256() -> String {
    sha256(fake_helper_binary().as_bytes())
}

/// Exercise the exact staged installer against the local artifacts it advertises.
pub(super) fn assert_staged_installer(
    stage: &Utf8Path,
    base_url: &str,
    helper: &str,
) -> Result<()> {
    let tempdir = tempdir()?;
    let tools = tempdir.path();
    write_fake_curl(&tools.join("curl"))?;
    write_fake_uname(&tools.join("uname"))?;
    write_fake_sysctl(&tools.join("sysctl"))?;
    for (machine, platform) in [("arm64", "darwin-arm64"), ("x86_64", "darwin-amd64")] {
        let home = tools.join(platform);
        let curl_log = home.join("curl.log");
        let app_key = format!("pv/0.2.0/pv-{platform}");
        let helper_key = format!("pv/0.2.0/pv-helper-{helper}-{platform}");
        let output = StdCommand::new("/bin/bash")
            .arg(stage.join("install.sh"))
            .arg("--no-setup")
            .env_clear()
            .env("HOME", &home)
            .env("PATH", format!("{tools}:/usr/bin:/bin"))
            .env("PV_TEST_UNAME_MACHINE", machine)
            .env("PV_TEST_CURL_LOG", &curl_log)
            .env("PV_TEST_DOWNLOAD_SOURCE", stage.join(&app_key))
            .env("PV_TEST_AMD64_DOWNLOAD_SOURCE", stage.join(&app_key))
            .env("PV_TEST_HELPER_DOWNLOAD_SOURCE", stage.join(&helper_key))
            .output()?;
        assert_command_success(&output, platform)?;
        let downloads = fs_err::read_to_string(curl_log)?;
        let urls: Vec<_> = downloads
            .lines()
            .filter_map(|line| line.strip_prefix("url="))
            .collect();
        assert_eq!(
            urls,
            [
                format!("{base_url}/{app_key}"),
                format!("{base_url}/{helper_key}")
            ]
        );
        let release = home.join(".pv/bin/releases/0.2.0");
        let helper_bytes = fs_err::read(stage.join(helper_key))?;
        assert_eq!(
            fs_err::read(home.join(".pv/bin/pv"))?,
            fs_err::read(stage.join(app_key))?
        );
        assert_eq!(fs_err::read(release.join("pv-helper"))?, helper_bytes);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs_err::read(
                release.join("pv-helper.json")
            )?)?,
            json!({"version":helper, "protocol_version":1, "sha256":sha256(&helper_bytes)})
        );
    }
    Ok(())
}

fn write_fake_curl(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu
url=
output=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o|--output)
      shift
      output=${1:-}
      ;;
    -o*)
      output=${1#-o}
      ;;
    --output=*)
      output=${1#--output=}
      ;;
    -*)
      ;;
    *)
      url=$1
      ;;
  esac
  shift
done
{
  printf 'url=%s\n' "$url"
  printf 'output=%s\n' "$output"
} >>"$PV_TEST_CURL_LOG"
if [ -n "$output" ]; then
  mkdir -p "$(dirname "$output")"
  case "$url" in
    *pv-helper-*)
      cp "$PV_TEST_HELPER_DOWNLOAD_SOURCE" "$output"
      ;;
    *darwin-amd64)
      cp "$PV_TEST_AMD64_DOWNLOAD_SOURCE" "$output"
      ;;
    *)
      cp "$PV_TEST_DOWNLOAD_SOURCE" "$output"
      ;;
  esac
else
  cat "$PV_TEST_DOWNLOAD_SOURCE"
fi
"#,
    )
}

fn write_fake_checksum_tool(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu
target=
for arg in "$@"; do
  case "$arg" in
    -*)
      ;;
    *)
      target=$arg
      ;;
  esac
done
case "${PV_TEST_CHECKSUM_MODE:-match}" in
  app_mismatch)
    sha=0000000000000000000000000000000000000000000000000000000000000000
    ;;
  *)
    if grep -q pv-helper-fixture "$target"; then
      if [ "${PV_TEST_CHECKSUM_MODE:-match}" = helper_mismatch ]; then
        sha=0000000000000000000000000000000000000000000000000000000000000000
      else
        sha=$PV_TEST_HELPER_SHA256
      fi
    elif grep -q pv-amd64-fixture "$target"; then
      sha=$PV_TEST_AMD64_SHA256
    else
      sha=$PV_TEST_ARM64_SHA256
    fi
    ;;
esac
printf '%s  %s\n' "$sha" "$target"
printf 'tool=%s target=%s sha=%s\n' "${0##*/}" "$target" "$sha" >>"$PV_TEST_CHECKSUM_LOG"
"#,
    )
}

fn write_fake_uname(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu
case "${1:-}" in
  -s)
    printf '%s\n' "${PV_TEST_UNAME_OS:-Darwin}"
    ;;
  -m)
    printf '%s\n' "${PV_TEST_UNAME_MACHINE:-arm64}"
    ;;
  *)
    printf '%s\n' Darwin
    ;;
esac
"#,
    )
}

fn write_fake_sysctl(path: &Utf8Path) -> Result<()> {
    write_executable(
        path,
        r#"#!/bin/sh
set -eu
case "$*" in
  *sysctl.proc_translated*)
    printf '%s\n' "${PV_TEST_SYSCTL_TRANSLATED:-0}"
    ;;
  *)
    exit 1
    ;;
esac
"#,
    )
}

fn normalize_log_file(path: &Utf8Path, fixture: &InstallerFixture) -> Result<String> {
    if !path.exists() {
        return Ok("<missing>".to_string());
    }

    let log = fs_err::read_to_string(path)?;
    Ok(log
        .lines()
        .map(|line| normalize_log_line(line, fixture))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn normalize_output(output: &str, fixture: &InstallerFixture) -> String {
    output
        .replace(&sha256(fake_pv_binary().as_bytes()), "<arm64-sha256>")
        .replace(&sha256(AMD64_BINARY.as_bytes()), "<amd64-sha256>")
        .replace(&helper_sha256(), "<helper-sha256>")
        .replace(fixture.tempdir.path().as_str(), "<tmp>")
}

fn normalize_log_line(line: &str, fixture: &InstallerFixture) -> String {
    let line = normalize_output(line, fixture);
    if line.starts_with("output=") {
        return "output=<download>".to_string();
    }

    if line.starts_with("tool=") && line.contains(" target=") {
        let checksum_tool = line
            .split_once(' ')
            .map(|(_, rest)| rest)
            .unwrap_or(line.as_str());
        let Some((_, sha)) = checksum_tool.split_once(" sha=") else {
            return line;
        };
        return format!("tool=<checksum-tool> target=<download> sha={sha}");
    }

    line
}

fn assert_download_outputs_were_removed(curl_log: &Utf8Path) -> Result<()> {
    let log = fs_err::read_to_string(curl_log)?;
    for line in log.lines() {
        let Some(output) = line.strip_prefix("output=") else {
            continue;
        };
        if output.is_empty() {
            return Err(anyhow::anyhow!(
                "fake curl was not given an output path, so cleanup cannot be verified"
            ));
        }
        if Utf8Path::new(output).exists() {
            return Err(anyhow::anyhow!(
                "bad download was left behind at `{output}`"
            ));
        }
    }

    Ok(())
}
