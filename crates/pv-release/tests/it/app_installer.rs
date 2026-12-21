use crate::app_release_records::app_record;
use crate::{assert_command_success, run_pv_release, sha256, write_executable, write_file};
use anyhow::{Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::assert_snapshot;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

const APP_VERSION: &str = "0.9.0";
const STAGING_BASE_URL: &str = "https://artifacts-staging.pv.prvious.dev";
const PV_BINARY: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >>"$PV_TEST_PV_LOG"
"#;
const HELPER_BINARY: &str = "#!/bin/sh\nprintf '%s\\n' pv-helper-fixture\n";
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
        fixture.assert_installed(PV_BINARY)?;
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
        ("unpublished platform", "Darwin", "arm64", "", true),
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
        ("arm64", "0", PV_BINARY),
        ("x86_64", "0", AMD64_BINARY),
        ("x86_64", "1", PV_BINARY),
    ] {
        let mut fixture = InstallerFixture::new()?;
        // Reinstalling without setup must leave existing profiles on the pv env fallback.
        for name in ["env.sh", "env.fish"] {
            write_file(
                &fixture.home.join(".pv/bin").join(name),
                "previous installation",
            )?;
        }
        let output = fixture
            .command
            .arg("--no-setup")
            .env("PV_TEST_UNAME_MACHINE", machine)
            .env("PV_TEST_SYSCTL_TRANSLATED", translated)
            .output()?;
        assert_command_success(&output, machine)?;
        fixture.assert_installed(binary)?;
        for name in ["env.sh", "env.fish"] {
            assert!(!fixture.home.join(".pv/bin").join(name).exists());
        }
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
    let mut command = Command::new("/usr/bin/env");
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
    fixture.assert_not_installed();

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
        fixture.assert_installed(PV_BINARY)?;
        assert_eq!(fs_err::read_to_string(&profile)?, original_profile);
        let pv_calls = fs_err::read_to_string(&fixture.pv_log)?;
        setup_calls.push(format!("{}: {}", flags.join(" "), pv_calls.trim()));
    }

    assert_snapshot!(setup_calls.join("\n"), @"
    --yes: setup --yes --channel stable
    --yes --no-path: setup --yes --channel stable --no-path
    --non-interactive: setup --yes --channel stable --non-interactive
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
        fixture.assert_not_installed();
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

#[test]
fn installer_uses_the_selected_channel_and_leaves_newer_copies_alone() -> Result<()> {
    let mut fixture = InstallerFixture::new()?;
    let root = fixture.tempdir.path();
    let stable = root.join("stable.json");
    let beta = root.join("beta.json");
    let manifest = run_pv_release([
        "generate-app-manifest",
        "--records",
        root.join("records").as_str(),
        "--output",
        stable.as_str(),
        "--base-url",
        STAGING_BASE_URL,
    ])?;
    assert_command_success(&manifest, "stable manifest")?;
    let mut next: serde_json::Value = serde_json::from_str(&fs_err::read_to_string(&stable)?)?;
    next["channel"] = json!("beta");
    next["version"] = json!("0.10.0");
    for asset in next["assets"].as_array_mut().unwrap() {
        for field in ["/url", "/helper/url"] {
            let url = asset.pointer_mut(field).unwrap();
            *url = json!(url.as_str().unwrap().replace("0.9.0", "0.10.0"));
        }
    }
    write_file(&beta, next.to_string())?;
    let installer = run_pv_release([
        "generate-channel-installer",
        "--beta",
        beta.as_str(),
        "--stable",
        stable.as_str(),
        "--output",
        root.join("install.sh").as_str(),
    ])?;
    assert_command_success(&installer, "combined installer")?;
    let mut stable_install = Command::new("/bin/bash");
    stable_install
        .arg(root.join("install.sh"))
        .arg("--yes")
        .env_clear();
    for (key, value) in fixture.command.get_envs() {
        stable_install.env(key, value.unwrap());
    }
    let installed = fixture
        .command
        .args(["--channel", "beta", "--yes"])
        .output()?;
    assert_command_success(&installed, "install beta")?;
    assert_eq!(
        fs_err::read_to_string(&fixture.pv_log)?.trim(),
        "setup --yes --channel beta"
    );
    let before = fs_err::read_to_string(&fixture.curl_log)?;
    assert!(before.contains("/pv/0.10.0/"));
    let stable = stable_install.output()?;
    assert!(!stable.status.success());
    assert_snapshot!(String::from_utf8(stable.stderr)?, @"pv installer: PV 0.10.0 is newer than stable (0.9.0). Use pv update --channel stable to switch without downgrading.");
    assert_eq!(fs_err::read_to_string(&fixture.curl_log)?, before);
    assert_eq!(
        fs_err::read_link(fixture.home.join(".pv/bin/pv"))?,
        std::path::Path::new("releases/0.10.0/pv")
    );
    Ok(())
}

struct InstallerFixture {
    tempdir: Utf8TempDir,
    command: Command,
    home: Utf8PathBuf,
    curl_log: Utf8PathBuf,
    checksum_log: Utf8PathBuf,
    pv_log: Utf8PathBuf,
}

impl InstallerFixture {
    fn new() -> Result<Self> {
        Self::prepare(Command::new("/bin/bash"), DARWIN)
    }

    fn for_host(os: &str, machine: &str, libc: &str, systemd: bool) -> Result<Self> {
        let mut fixture =
            Self::prepare(Command::new("/bin/bash"), &["linux-amd64", "linux-arm64"])?;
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

    fn prepare(mut command: Command, platforms: &[&str]) -> Result<Self> {
        let tempdir = tempdir()?;
        let root = tempdir.path();
        let records = root.join("records");
        let installer = root.join("install.sh");
        let assets = root.join("assets");
        for platform in platforms {
            let binary = if *platform == "darwin-amd64" {
                AMD64_BINARY
            } else {
                PV_BINARY
            };
            write_file(&assets.join(format!("pv-{platform}")), binary)?;
            write_file(
                &assets.join(format!("pv-helper-1.0.0-{platform}")),
                HELPER_BINARY,
            )?;
            let record = app_record(
                APP_VERSION,
                platform,
                binary.as_bytes(),
                ("1.0.0", 1, HELPER_BINARY.as_bytes()),
            );
            write_file(
                &records.join(format!("pv-{APP_VERSION}-{platform}.json")),
                record.to_string(),
            )?;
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
        fs_err::create_dir_all(&home)?;
        write_installer_tools(&fake_bin)?;
        for name in ["shasum", "sha256sum"] {
            write_executable(&fake_bin.join(name), CHECKSUM_TOOL)?;
        }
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
            .env("PV_TEST_ASSETS", assets)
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
        assert_installation(
            &self.home,
            APP_VERSION,
            binary.as_bytes(),
            "1.0.0",
            HELPER_BINARY.as_bytes(),
        )
    }

    fn assert_not_installed(&self) {
        let bin = self.home.join(".pv/bin");
        assert!(!bin.join(format!("releases/{APP_VERSION}")).exists());
        assert!(!bin.join("pv").is_symlink() && !bin.join("pv").exists());
    }

    fn command_logs(&self) -> Result<String> {
        Ok(format!(
            "curl:\n{}\n\nchecksum:\n{}\n\npv:\n{}",
            normalize_log_file(&self.curl_log, self)?,
            normalize_log_file(&self.checksum_log, self)?,
            normalize_log_file(&self.pv_log, self)?
        ))
    }
}

fn command_output_summary(output: &Output) -> String {
    format!(
        "code={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_installation(
    home: &Utf8Path,
    version: &str,
    binary: &[u8],
    helper_version: &str,
    helper: &[u8],
) -> Result<()> {
    let bin = home.join(".pv/bin");
    let relative = Utf8Path::new("releases").join(version);
    assert_eq!(fs_err::read_link(bin.join("pv"))?, relative.join("pv"));
    let release = bin.join(relative);
    for (name, bytes) in [("pv", binary), ("pv-helper", helper)] {
        let path = release.join(name);
        assert_eq!(fs_err::read(&path)?, bytes);
        assert_ne!(fs_err::metadata(path)?.permissions().mode() & 0o100, 0);
    }
    let metadata = fs_err::read(release.join("pv-helper.json"))?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&metadata)?,
        json!({"version":helper_version, "protocol_version":1, "sha256":sha256(helper)})
    );
    Ok(())
}

/// Exercise the exact staged installer against the local artifacts it advertises.
pub(super) fn assert_staged_installer(
    stage: &Utf8Path,
    base_url: &str,
    helper: &str,
) -> Result<()> {
    let tempdir = tempdir()?;
    let tools = tempdir.path();
    write_installer_tools(tools)?;
    for (machine, platform) in [("arm64", "darwin-arm64"), ("x86_64", "darwin-amd64")] {
        let home = tools.join(platform);
        let curl_log = home.join("curl.log");
        let app_key = format!("pv/0.2.0/pv-{platform}");
        let helper_key = format!("pv/0.2.0/pv-helper-{helper}-{platform}");
        let mut install = Command::new("/bin/bash");
        install
            .arg(stage.join("install"))
            .arg("--no-setup")
            .env_clear()
            .env("HOME", &home)
            .env("PATH", format!("{tools}:/usr/bin:/bin"))
            .env("PV_TEST_UNAME_MACHINE", machine)
            .env("PV_TEST_CURL_LOG", &curl_log)
            .env("PV_TEST_ASSETS", stage.join("pv/0.2.0"));
        // Before the first promotion a default install must never pick up beta.
        assert!(!install.output()?.status.success());
        assert!(!curl_log.exists());
        let output = install.args(["--channel", "beta"]).output()?;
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
        assert_installation(
            &home,
            "0.2.0",
            &fs_err::read(stage.join(app_key))?,
            helper,
            &fs_err::read(stage.join(helper_key))?,
        )?;
    }
    Ok(())
}

fn write_installer_tools(tools: &Utf8Path) -> Result<()> {
    write_executable(
        &tools.join("curl"),
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o|--output) shift; output=$1 ;;
    -o*) output=${1#-o} ;;
    --output=*) output=${1#--output=} ;;
    https://*) url=$1 ;;
  esac
  shift
done
printf 'url=%s\noutput=%s\n' "$url" "$output" >>"$PV_TEST_CURL_LOG"
cp "$PV_TEST_ASSETS/${url##*/}" "$output"
"#,
    )?;
    write_executable(
        &tools.join("uname"),
        r#"#!/bin/sh
case "$1" in
  -s) echo "${PV_TEST_UNAME_OS:-Darwin}" ;;
  -m) echo "${PV_TEST_UNAME_MACHINE:-arm64}" ;;
  *) exit 1 ;;
esac
"#,
    )?;
    write_executable(
        &tools.join("sysctl"),
        r#"#!/bin/sh
case "$*" in
  *sysctl.proc_translated*) echo "${PV_TEST_SYSCTL_TRANSLATED:-0}" ;;
  *) exit 1 ;;
esac
"#,
    )
}

// Log which tool the installer selects. Hash the downloaded bytes with the host tool.
const CHECKSUM_TOOL: &str = r#"#!/bin/sh
set -eu
PATH=/usr/bin:/bin
if [ "$1" = -a ]; then shift 2; fi
target=$1
if [ "$PV_TEST_CHECKSUM_MODE" = app_mismatch ] ||
   { [ "$PV_TEST_CHECKSUM_MODE" = helper_mismatch ] && grep -q pv-helper-fixture "$target"; }; then
  sha=$(printf '%064d' 0)
elif command -v sha256sum >/dev/null; then
  sha=$(sha256sum "$target")
else
  sha=$(shasum -a 256 "$target")
fi
sha=${sha%% *}
printf '%s  %s\n' "$sha" "$target"
printf 'tool=%s target=%s sha=%s\n' "${0##*/}" "$target" "$sha" >>"$PV_TEST_CHECKSUM_LOG"
"#;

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
        .replace(&sha256(PV_BINARY.as_bytes()), "<arm64-sha256>")
        .replace(&sha256(AMD64_BINARY.as_bytes()), "<amd64-sha256>")
        .replace(&sha256(HELPER_BINARY.as_bytes()), "<helper-sha256>")
        .replace(fixture.tempdir.path().as_str(), "<tmp>")
}

fn normalize_log_line(line: &str, fixture: &InstallerFixture) -> String {
    let line = normalize_output(line, fixture);
    if line.starts_with("output=") {
        return "output=<download>".to_string();
    }

    if line.starts_with("tool=")
        && line.contains(" target=")
        && let Some((_, sha)) = line.rsplit_once(" sha=")
    {
        return format!("tool=<checksum-tool> target=<download> sha={sha}");
    }

    line
}

fn assert_download_outputs_were_removed(curl_log: &Utf8Path) -> Result<()> {
    let log = fs_err::read_to_string(curl_log)?;
    for output in log.lines().filter_map(|line| line.strip_prefix("output=")) {
        ensure!(!output.is_empty(), "fake curl received no output path");
        ensure!(
            !Utf8Path::new(output).exists(),
            "bad download was left behind at `{output}`"
        );
    }
    Ok(())
}
