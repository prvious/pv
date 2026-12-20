#![cfg(windows)]

#[path = "windows/host.rs"]
mod host;
#[path = "windows/link.rs"]
mod link;

use std::process::Command;

use anyhow::Result;
use assert_cmd::cargo::cargo_bin;
use camino::Utf8Path;
use platform::windows::shell;
use state::app_release;
use state::testing::initialized_home;

#[test]
fn a_local_ca_file_alone_does_not_make_php_trust_it() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let root = platform::generate_local_ca()?;
    state::fs::write_sensitive_file(&paths.ca_certificate(), &root.certificate_pem)?;
    let public = paths.config().join("php/public.pem");
    state::fs::write_sensitive_file(&public, "public roots")?;
    resources::windows_php::refresh_ca_bundle(&paths)?;
    assert_eq!(
        state::fs::read_to_string(&resources::windows_php::ca_bundle(&paths))?,
        "public roots"
    );
    Ok(())
}

#[test]
fn activation_moves_the_launchers_to_the_front_exactly_once() -> Result<()> {
    let (_directory, paths) = initialized_home()?;
    let binary = Utf8Path::from_path(cargo_bin!("pv")).unwrap();
    app_release::install_binary(&paths, "1.0.0", binary)?;
    app_release::activate(&paths, "1.0.0")?;
    for name in ["powershell", "pwsh", "bash"] {
        let profile = shell::discover(Some(name))?;
        let mut command = Command::new(profile.executable);
        command
            .env("USERPROFILE", paths.home())
            .env("HOME", paths.home());
        if name == "bash" {
            command.args(["--noprofile", "--norc", "-c", r#"
                set -e
                bin="$(cygpath -u "$USERPROFILE")/.pv/bin/current"
                export PATH="$PATH:$bin"
                source "$bin/env.sh"
                first="$PATH"
                source "$bin/env.sh"
                [[ "$first" == "$PATH" && "$(command -v php)" == "$bin/php"* && "$(command -v composer)" == "$bin/composer"* ]]
            "#]);
        } else {
            command.args(["-NoProfile", "-NonInteractive", "-Command", r#"
                $ErrorActionPreference = 'Stop'
                $bin = Join-Path $env:USERPROFILE '.pv\bin\current'
                $env:Path += ";$bin"
                $activate = [ScriptBlock]::Create([IO.File]::ReadAllText((Join-Path $bin 'env.ps1')))
                & $activate
                $first = $env:Path
                & $activate
                if ($first -ne $env:Path -or $first.Split(';')[0] -ne $bin) { exit 1 }
                foreach ($name in 'php', 'composer') {
                    if ((Get-Command $name).Source -ne (Join-Path $bin "$name.exe")) { exit 2 }
                }
            "#]);
        }
        let output = command.output()?;
        assert!(output.status.success(), "{name}: {output:?}");
    }
    Ok(())
}
