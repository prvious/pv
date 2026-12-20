use std::io;
use std::process::ExitCode;

use camino::Utf8Path;
use platform::windows::shell;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use state::{PvPaths, UpdateLock, app_release, fs};

use super::{current_executable, path_io_error, pv_paths};
use crate::args::SetupArgs;
use crate::error::ExecuteResult;
use crate::helper_release::HelperReleaseMetadata;
use crate::output::{CommandContext, Line};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    version: String,
    sha256: String,
    size: u64,
    helper_size: u64,
    helper: HelperReleaseMetadata,
}

fn verify(path: &Utf8Path, size: u64, digest: &str) -> io::Result<()> {
    let bytes = pv_fs::read_bytes(path).map_err(path_io_error)?;
    if size == 0 || bytes.len() as u64 != size || format!("{:x}", Sha256::digest(bytes)) != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("release size or checksum mismatch for {path}"),
        ));
    }
    Ok(())
}

fn install(paths: &PvPaths, source: &Utf8Path) -> ExecuteResult<()> {
    let _update = UpdateLock::acquire(paths)?;
    let helper = source.with_file_name("pv-helper.exe");
    let manifest = source.with_file_name("pv-helper.json");
    let bundle: Bundle = serde_json::from_str(&fs::read_to_string(&manifest)?)?;
    if bundle.version != env!("CARGO_PKG_VERSION")
        || bundle.helper.version != platform::PRIVILEGED_HELPER_VERSION
        || bundle.helper.protocol_version != platform::HELPER_PROTOCOL_VERSION
    {
        return Err(io::Error::other(
            "The Windows bundle does not match this PV release. Extract the complete ZIP again.",
        )
        .into());
    }
    verify(source, bundle.size, &bundle.sha256)?;
    verify(&helper, bundle.helper_size, &bundle.helper.sha256)?;
    let version = &bundle.version;
    let binary = paths.app_release_binary(version);
    if let Some(active) = app_release::active_version(paths)? {
        if active != *version {
            return Err(io::Error::other(
                "PV is already installed. Run pv update from the installed release.",
            )
            .into());
        }
        verify(&binary, bundle.size, &bundle.sha256)?;
        verify(
            &paths.app_release_helper(version),
            bundle.helper_size,
            &bundle.helper.sha256,
        )?;
        return Ok(());
    }
    app_release::install_binary(paths, version, source)?;
    let candidate = app_release::install_helper(paths, version, &helper)?;
    // Check the staged bytes too. Extraction directories are user-writable.
    for file in ["pv.exe", "php.exe", "composer.exe"] {
        verify(&binary.with_file_name(file), bundle.size, &bundle.sha256)?;
    }
    verify(&candidate, bundle.helper_size, &bundle.helper.sha256)?;
    bundle.helper.write(&candidate)?;
    app_release::activate(paths, version)?;
    Ok(())
}

/// Both the download script and manual ZIP use the executable in the bundle.
/// Once activated, rerun setup through the junction so the extracted files
/// can be discarded even if system integration fails.
pub(in crate::commands) fn bootstrap(
    args: &SetupArgs,
    context: &mut CommandContext<'_>,
) -> ExecuteResult<Option<ExitCode>> {
    let source = current_executable(context.environment)?;
    let paths = pv_paths(context.environment)?;
    let active = paths.active_pv_binary();
    if let Some(current) = fs::file_identity(&active)?
        && fs::file_identity(&source)? == Some(current)
    {
        return Ok(args.no_setup.then_some(ExitCode::SUCCESS));
    }
    fs::ensure_layout(&paths)?;
    install(&paths, &source)?;
    context
        .out
        .success(Line::field("Installed PV: ", &active))?;
    if args.no_setup {
        return Ok(Some(ExitCode::SUCCESS));
    }
    let mut command = vec!["setup".to_owned()];
    for (enabled, flag) in [
        (args.yes, "--yes"),
        (args.non_interactive, "--non-interactive"),
        (args.no_path, "--no-path"),
    ] {
        if enabled {
            command.push(flag.to_owned());
        }
    }
    if !args.no_path {
        // The installed process will see the extracted pv.exe as its parent.
        let selected = match args.shell {
            Some(shell) => shell.name().to_owned(),
            None => shell::discover(None)?.shell,
        };
        command.extend(["--shell".to_owned(), selected]);
    }
    context.out.follow_up(format!(
        "To retry setup in PowerShell, run & '{}' {}",
        active.as_str().replace('\'', "''"),
        command.join(" ")
    ))?;
    context
        .environment
        .exec(active.as_std_path(), &command, &[])
        .map(Some)
        .map_err(Into::into)
}
