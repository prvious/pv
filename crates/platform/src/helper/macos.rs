use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::UnixListener;
use std::time::Duration;

use camino::Utf8Path;
use serde::{Deserialize, Serialize};

use super::{
    HELPER_LAUNCH_DAEMON_PATH, HELPER_LIFECYCLE_PROBE, PrivilegedHelperInstallOutcome,
    PrivilegedHelperMetadata, PrivilegedHelperStatus, connect_helper, installation_error,
    owner_ca_certificate_path, parse_helper_lifecycle_response, read_frame, read_root_owned_text,
    record_failure, require_identity, require_matching_helper_owner, run_sudo, sha256_file,
    stage_helper_file, validate_fingerprint, validate_helper_identity,
    validate_regular_file_owned_by, validate_root_owned_regular_file, validate_staged_executable,
};
use crate::ca::{certificate_der_from_pem, certificate_pem, is_pv_ca_metadata};
use crate::clock::{self, Deadline, Limit};
use crate::trust::openssl;
use crate::{LocalCaMetadata, NativeSystemTrustInspector, OPENSSL_CA_DIRECTORY, PlatformError};

pub const HELPER_EXECUTABLE_PATH: &str = "/Library/PrivilegedHelperTools/com.prvious.pv.helper";
pub const HELPER_METADATA_PATH: &str = "/Library/Application Support/PV/helper.json";
pub const HELPER_SOCKET_PATH: &str = "/var/run/com.prvious.pv.helper.sock";
const HELPER_SOCKET_NAME: &str = "Control";
const HELPER_LABEL: &str = "com.prvious.pv.helper";
const HELPER_STANDARD_ERROR_PATH: &str = "/var/log/com.prvious.pv.helper.err.log";
const HELPER_SUPPORT_DIRECTORY: &str = "/Library/Application Support/PV";
const HELPER_CA_CANDIDATE_PATH: &str = "/Library/Application Support/PV/ca.pem";
const HELPER_EXECUTABLE_CANDIDATE_PATH: &str =
    "/Library/PrivilegedHelperTools/.com.prvious.pv.helper.candidate";
const HELPER_METADATA_CANDIDATE_PATH: &str =
    "/Library/Application Support/PV/.helper.json.candidate";
const HELPER_PLIST_CANDIDATE_PATH: &str =
    "/Library/LaunchDaemons/.com.prvious.pv.helper.candidate.plist";
const HELPER_EXECUTABLE_ROLLBACK_PATH: &str =
    "/Library/PrivilegedHelperTools/.com.prvious.pv.helper.rollback";
const HELPER_LIFECYCLE_LOCK_PATH: &str =
    "/Library/PrivilegedHelperTools/.com.prvious.pv.helper.lifecycle.lock";
const HELPER_METADATA_ROLLBACK_PATH: &str = "/Library/Application Support/PV/.helper.json.rollback";
const HELPER_PLIST_ROLLBACK_PATH: &str =
    "/Library/LaunchDaemons/.com.prvious.pv.helper.rollback.plist";
const HELPER_PLIST_MARKER: &str = "<!-- Managed by PV -->";

/// How long PV waits for launchd to create the helper's control socket after bootstrap.
const HELPER_SOCKET_WAIT: Limit = Limit::new("helper socket", Duration::from_secs(5));

struct HelperBackup {
    path: &'static str,
    rollback: &'static str,
    mode: u32,
    existed: bool,
}

#[expect(
    clippy::disallowed_types,
    reason = "machine-wide helper lifecycle lock guard owns the OS-locked file handle"
)]
struct MachineHelperLifecycleLock {
    _file: std::fs::File,
}

pub fn remove_privileged_helper() -> Result<(), PlatformError> {
    let owner_uid = rustix::process::getuid().as_raw();
    if owner_uid == 0 {
        return Err(installation_error(
            "helper removal must be requested by the supported non-root account",
        ));
    }
    if !installed_helper_artifacts_present()? {
        return Ok(());
    }
    let _machine_lifecycle_lock = acquire_machine_helper_lifecycle_lock()?;
    validate_existing_helper_owner(owner_uid)?;
    validate_helper_support_directory_for_removal()?;
    bootout_helper_if_loaded()?;
    run_sudo(&[
        "/bin/rm",
        "-f",
        HELPER_EXECUTABLE_PATH,
        HELPER_LAUNCH_DAEMON_PATH,
        HELPER_SOCKET_PATH,
        HELPER_STANDARD_ERROR_PATH,
        HELPER_EXECUTABLE_CANDIDATE_PATH,
        HELPER_PLIST_CANDIDATE_PATH,
        HELPER_EXECUTABLE_ROLLBACK_PATH,
        HELPER_PLIST_ROLLBACK_PATH,
    ])?;
    run_sudo(&["/bin/rm", "-rf", HELPER_SUPPORT_DIRECTORY])
}

pub fn install_privileged_helper(
    candidate_path: &Utf8Path,
    prepared_directory: &Utf8Path,
    expected_sha256: &str,
    helper_version: &str,
    protocol_version: u32,
) -> Result<PrivilegedHelperInstallOutcome, PlatformError> {
    validate_helper_candidate(candidate_path, expected_sha256)?;
    validate_helper_identity(helper_version, protocol_version)?;
    let owner_uid = rustix::process::getuid().as_raw();
    let owner_gid = rustix::process::getgid().as_raw();
    if owner_uid == 0 {
        return Err(installation_error(
            "helper installation must be requested by the supported non-root account",
        ));
    }
    let _machine_lifecycle_lock = acquire_machine_helper_lifecycle_lock()?;
    validate_existing_helper_owner(owner_uid)?;

    let metadata = PrivilegedHelperMetadata {
        owner_uid,
        helper_version: helper_version.to_string(),
        protocol_version,
    };
    let prepared_metadata_path = prepared_directory.join("helper.json");
    let prepared_plist_path = prepared_directory.join("com.prvious.pv.helper.plist");
    let metadata_json = format!("{}\n", serde_json::to_string_pretty(&metadata)?);
    state::fs::write_sensitive_file(&prepared_metadata_path, &metadata_json)
        .map_err(|error| installation_error(error.to_string()))?;
    let plist = render_launch_daemon_plist(owner_uid, owner_gid)?;
    state::fs::write_sensitive_file(&prepared_plist_path, &plist)
        .map_err(|error| installation_error(error.to_string()))?;

    run_sudo(&[
        "/usr/bin/install",
        "-d",
        "-o",
        "root",
        "-g",
        "wheel",
        "-m",
        "0755",
        "/Library/PrivilegedHelperTools",
        "/Library/LaunchDaemons",
        HELPER_SUPPORT_DIRECTORY,
    ])?;
    for (mode, source, candidate) in [
        ("0755", candidate_path, HELPER_EXECUTABLE_CANDIDATE_PATH),
        (
            "0644",
            &prepared_metadata_path,
            HELPER_METADATA_CANDIDATE_PATH,
        ),
        ("0644", &prepared_plist_path, HELPER_PLIST_CANDIDATE_PATH),
    ] {
        stage_helper_file(source, candidate, mode)?;
    }
    validate_root_staged_helper(expected_sha256, &metadata_json, &plist)?;
    let backups = inspect_helper_backups()?;
    let previous =
        helper_is_loaded()?.then(|| probe_helper_lifecycle(Utf8Path::new(HELPER_SOCKET_PATH)));
    bootout_helper_if_loaded()?;
    let install_result = (|| {
        for file in &backups {
            if file.existed {
                run_sudo(&["/bin/mv", file.path, file.rollback])?;
            }
        }
        move_helper_candidates_into_place()?;
        bootstrap_helper()?;
        let status = wait_for_helper_lifecycle(Utf8Path::new(HELPER_SOCKET_PATH))?;
        require_identity(&status, owner_uid, helper_version, protocol_version)?;
        Ok(status)
    })();
    match install_result {
        Ok(status) => Ok(PrivilegedHelperInstallOutcome {
            status,
            cleanup_warning: clear_helper_transaction_files().err().map(|error| {
                format!(
                    "installed privileged helper but could not remove lifecycle transaction files: {error}"
                )
            }),
        }),
        Err(error) => Err(rollback_helper_installation(&backups, previous, error)),
    }
}

fn acquire_machine_helper_lifecycle_lock() -> Result<MachineHelperLifecycleLock, PlatformError> {
    run_sudo(&[
        "/usr/bin/install",
        "-d",
        "-o",
        "root",
        "-g",
        "wheel",
        "-m",
        "0755",
        "/Library/PrivilegedHelperTools",
    ])?;
    run_sudo(&["/usr/bin/touch", HELPER_LIFECYCLE_LOCK_PATH])?;
    run_sudo(&["/usr/sbin/chown", "root:wheel", HELPER_LIFECYCLE_LOCK_PATH])?;
    run_sudo(&["/bin/chmod", "0644", HELPER_LIFECYCLE_LOCK_PATH])?;
    validate_root_owned_regular_file(Utf8Path::new(HELPER_LIFECYCLE_LOCK_PATH), 0o644)?;
    lock_machine_helper_lifecycle_file(Utf8Path::new(HELPER_LIFECYCLE_LOCK_PATH))
}

#[expect(
    clippy::disallowed_types,
    reason = "machine-wide helper lifecycle coordination opens and owns a fixed root-owned lock file"
)]
fn lock_machine_helper_lifecycle_file(
    path: &Utf8Path,
) -> Result<MachineHelperLifecycleLock, PlatformError> {
    let file = std::fs::File::open(path).map_err(|error| {
        installation_error(format!(
            "could not open machine-wide helper lifecycle lock {path}: {error}"
        ))
    })?;
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(MachineHelperLifecycleLock { _file: file }),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Err(installation_error(
            "another privileged-helper lifecycle operation is already in progress",
        )),
        Err(error) => Err(installation_error(format!(
            "could not lock machine-wide helper lifecycle file {path}: {error}"
        ))),
    }
}

fn inspect_helper_backups() -> Result<Vec<HelperBackup>, PlatformError> {
    let files = [
        (
            HELPER_EXECUTABLE_PATH,
            HELPER_EXECUTABLE_ROLLBACK_PATH,
            0o755,
        ),
        (HELPER_METADATA_PATH, HELPER_METADATA_ROLLBACK_PATH, 0o644),
        (HELPER_LAUNCH_DAEMON_PATH, HELPER_PLIST_ROLLBACK_PATH, 0o644),
    ];
    for (_, rollback, mode) in files {
        if root_owned_regular_file_present(Utf8Path::new(rollback), mode)? {
            return Err(installation_error(format!(
                "retained privileged-helper rollback file requires administrator recovery before retrying: {rollback}"
            )));
        }
    }
    files
        .into_iter()
        .map(|(path, rollback, mode)| {
            Ok(HelperBackup {
                path,
                rollback,
                mode,
                existed: root_owned_regular_file_present(Utf8Path::new(path), mode)?,
            })
        })
        .collect()
}

fn move_helper_candidates_into_place() -> Result<(), PlatformError> {
    for (source, destination) in [
        (HELPER_METADATA_CANDIDATE_PATH, HELPER_METADATA_PATH),
        (HELPER_PLIST_CANDIDATE_PATH, HELPER_LAUNCH_DAEMON_PATH),
        (HELPER_EXECUTABLE_CANDIDATE_PATH, HELPER_EXECUTABLE_PATH),
    ] {
        run_sudo(&["/bin/mv", source, destination])?;
    }

    Ok(())
}

fn rollback_helper_installation(
    backups: &[HelperBackup],
    previous: Option<Result<PrivilegedHelperStatus, PlatformError>>,
    install_error: PlatformError,
) -> PlatformError {
    let mut rollback_errors = Vec::new();
    record_failure(&mut rollback_errors, bootout_helper_if_loaded());
    for file in backups {
        record_failure(&mut rollback_errors, restore_helper_file(file));
    }
    if let Some(status) = &previous {
        if let Err(error) = bootstrap_helper() {
            rollback_errors.push(error.to_string());
        } else if let Ok(expected_status) = status {
            match wait_for_helper_lifecycle(Utf8Path::new(HELPER_SOCKET_PATH)) {
                Ok(status) if status == *expected_status => {}
                Ok(status) => rollback_errors.push(format!(
                    "restored helper identity {status:?} did not match previous identity {expected_status:?}"
                )),
                Err(error) => rollback_errors.push(format!(
                    "restored helper did not become ready: {error}"
                )),
            }
        }
    }
    if rollback_errors.is_empty() {
        record_failure(&mut rollback_errors, clear_helper_transaction_files());
    }

    if rollback_errors.is_empty() {
        let previous_health = previous
            .and_then(Result::err)
            .map(|error| {
                format!("; the previous helper was not lifecycle-ready before replacement: {error}")
            })
            .unwrap_or_default();
        installation_error(format!(
            "{install_error}; restored the previous privileged helper installation{previous_health}"
        ))
    } else {
        installation_error(format!(
            "{install_error}; privileged helper rollback also failed: {}; retained any remaining transaction files at the fixed .candidate and .rollback paths",
            rollback_errors.join("; ")
        ))
    }
}

fn restore_helper_file(file: &HelperBackup) -> Result<(), PlatformError> {
    if root_owned_regular_file_present(Utf8Path::new(file.rollback), file.mode)? {
        run_sudo(&["/bin/mv", "-f", file.rollback, file.path])
    } else if file.existed {
        Err(installation_error(format!(
            "could not restore {}: rollback artifact is missing at {}",
            file.path, file.rollback
        )))
    } else {
        run_sudo(&["/bin/rm", "-f", file.path])
    }
}

fn clear_helper_transaction_files() -> Result<(), PlatformError> {
    run_sudo(&[
        "/bin/rm",
        "-f",
        HELPER_EXECUTABLE_CANDIDATE_PATH,
        HELPER_METADATA_CANDIDATE_PATH,
        HELPER_PLIST_CANDIDATE_PATH,
        HELPER_EXECUTABLE_ROLLBACK_PATH,
        HELPER_METADATA_ROLLBACK_PATH,
        HELPER_PLIST_ROLLBACK_PATH,
    ])
}

fn validate_root_staged_helper(
    expected_sha256: &str,
    expected_metadata: &str,
    expected_plist: &str,
) -> Result<(), PlatformError> {
    let executable_path = Utf8Path::new(HELPER_EXECUTABLE_CANDIDATE_PATH);
    validate_staged_executable(executable_path, expected_sha256)?;
    crate::command::run_system_command(
        "/usr/bin/codesign",
        &["--verify", "--strict", executable_path.as_str()],
    )?;
    validate_root_staged_file(
        Utf8Path::new(HELPER_METADATA_CANDIDATE_PATH),
        expected_metadata,
    )?;
    validate_root_staged_file(Utf8Path::new(HELPER_PLIST_CANDIDATE_PATH), expected_plist)
}

fn validate_root_staged_file(path: &Utf8Path, expected: &str) -> Result<(), PlatformError> {
    let actual = read_root_owned_text(path, 0o644)?;
    if actual != expected {
        return Err(installation_error(format!(
            "root-staged helper file changed before installation: {path}"
        )));
    }

    Ok(())
}

fn validate_existing_helper_owner(owner_uid: u32) -> Result<(), PlatformError> {
    let exists = |path, label| {
        pv_fs::path_entry_exists(Utf8Path::new(path)).map_err(|error| {
            installation_error(format!(
                "could not inspect existing {label}: {}",
                error.source
            ))
        })
    };
    for (path, label) in [
        (HELPER_METADATA_PATH, "helper metadata"),
        (HELPER_METADATA_CANDIDATE_PATH, "staged helper metadata"),
    ] {
        if !exists(path, label)? {
            continue;
        }
        let content = read_root_owned_text(Utf8Path::new(path), 0o644)?;
        return match serde_json::from_str::<PrivilegedHelperMetadata>(&content) {
            Ok(metadata) => require_matching_helper_owner(metadata.owner_uid, owner_uid),
            Err(_) if path == HELPER_METADATA_PATH => require_matching_plist_owner(owner_uid),
            Err(error) => Err(installation_error(format!(
                "existing helper ownership cannot be determined from its staged metadata: {error}; manual administrator recovery is required"
            ))),
        };
    }
    let executable_exists = exists(HELPER_EXECUTABLE_PATH, "helper executable")?;
    if exists(HELPER_LAUNCH_DAEMON_PATH, "helper LaunchDaemon")? {
        require_matching_plist_owner(owner_uid)
    } else if executable_exists {
        Err(installation_error(
            "existing helper ownership cannot be determined; manual administrator recovery is required",
        ))
    } else {
        Ok(())
    }
}

fn require_matching_plist_owner(owner_uid: u32) -> Result<(), PlatformError> {
    let content = read_root_owned_text(Utf8Path::new(HELPER_LAUNCH_DAEMON_PATH), 0o644)?;
    let plist =
        plist::from_bytes::<HelperLaunchDaemonPlist>(content.as_bytes()).map_err(|error| {
            installation_error(format!(
                "existing helper ownership cannot be determined from its LaunchDaemon: {error}"
            ))
        })?;
    let socket = plist.sockets.get(HELPER_SOCKET_NAME).ok_or_else(|| {
        installation_error("existing helper LaunchDaemon does not define its control socket")
    })?;
    require_matching_helper_owner(socket.owner_uid, owner_uid)
}

fn validate_helper_candidate(
    candidate_path: &Utf8Path,
    expected_sha256: &str,
) -> Result<(), PlatformError> {
    validate_regular_file_owned_by(candidate_path, rustix::process::getuid().as_raw())?;
    validate_fingerprint(expected_sha256)?;
    let actual_sha256 = sha256_file(candidate_path)?;
    if actual_sha256 != expected_sha256 {
        return Err(installation_error(format!(
            "helper checksum mismatch: expected {expected_sha256}, got {actual_sha256}"
        )));
    }
    crate::command::run_system_command(
        "/usr/bin/codesign",
        &["--verify", "--strict", candidate_path.as_str()],
    )
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct HelperLaunchDaemonPlist {
    label: String,
    program_arguments: Vec<String>,
    sockets: BTreeMap<String, HelperSocketPlist>,
    keep_alive: bool,
    run_at_load: bool,
    process_type: String,
    standard_error_path: String,
}

#[derive(Deserialize, Serialize)]
struct HelperSocketPlist {
    #[serde(rename = "SockPathName")]
    path: String,
    #[serde(rename = "SockPathOwner")]
    owner_uid: u32,
    #[serde(rename = "SockPathGroup")]
    owner_gid: u32,
    #[serde(rename = "SockPathMode")]
    mode: u32,
}

fn render_launch_daemon_plist(owner_uid: u32, owner_gid: u32) -> Result<String, PlatformError> {
    let plist = HelperLaunchDaemonPlist {
        label: HELPER_LABEL.to_string(),
        program_arguments: vec![HELPER_EXECUTABLE_PATH.to_string()],
        sockets: BTreeMap::from([(
            HELPER_SOCKET_NAME.to_string(),
            HelperSocketPlist {
                path: HELPER_SOCKET_PATH.to_string(),
                owner_uid,
                owner_gid,
                mode: 0o600,
            },
        )]),
        keep_alive: false,
        run_at_load: false,
        process_type: "Interactive".to_string(),
        standard_error_path: HELPER_STANDARD_ERROR_PATH.to_string(),
    };
    let mut content = Vec::new();
    plist::to_writer_xml(&mut content, &plist).map_err(|error| {
        installation_error(format!("could not render LaunchDaemon plist: {error}"))
    })?;
    let content = String::from_utf8(content).map_err(|error| {
        installation_error(format!("LaunchDaemon plist was not UTF-8: {error}"))
    })?;
    let declaration_end = content
        .find("?>")
        .ok_or_else(|| installation_error("LaunchDaemon plist is missing its XML declaration"))?
        + 2;

    Ok(format!(
        "{}\n{HELPER_PLIST_MARKER}{}",
        &content[..declaration_end],
        &content[declaration_end..]
    ))
}

fn bootstrap_helper() -> Result<(), PlatformError> {
    run_sudo(&[
        "/bin/launchctl",
        "bootstrap",
        "system",
        HELPER_LAUNCH_DAEMON_PATH,
    ])
}

fn bootout_helper_if_loaded() -> Result<(), PlatformError> {
    if helper_is_loaded()? {
        let service_target = format!("system/{HELPER_LABEL}");
        run_sudo(&["/bin/launchctl", "bootout", &service_target])?;
    }
    Ok(())
}

fn helper_is_loaded() -> Result<bool, PlatformError> {
    let service_target = format!("system/{HELPER_LABEL}");
    match crate::command::run_system_command_output("/bin/launchctl", &["print", &service_target]) {
        Ok(_output) => Ok(true),
        Err(PlatformError::SystemIntegrationCommandStatus { status, .. })
            if status == "exit status: 113" || status.starts_with("exit status: 113:") =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn installed_helper_artifacts_present() -> Result<bool, PlatformError> {
    for path in [
        HELPER_EXECUTABLE_PATH,
        HELPER_LAUNCH_DAEMON_PATH,
        HELPER_METADATA_PATH,
        HELPER_SOCKET_PATH,
        HELPER_STANDARD_ERROR_PATH,
        HELPER_SUPPORT_DIRECTORY,
        HELPER_EXECUTABLE_CANDIDATE_PATH,
        HELPER_PLIST_CANDIDATE_PATH,
        HELPER_EXECUTABLE_ROLLBACK_PATH,
        HELPER_PLIST_ROLLBACK_PATH,
    ] {
        if pv_fs::path_entry_exists(Utf8Path::new(path)).map_err(|error| {
            installation_error(format!(
                "could not inspect helper artifact {path}: {}",
                error.source
            ))
        })? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_helper_support_directory_for_removal() -> Result<(), PlatformError> {
    let path = Utf8Path::new(HELPER_SUPPORT_DIRECTORY);
    let Some(metadata) = pv_fs::optional(pv_fs::symlink_metadata(path)).map_err(|error| {
        installation_error(format!(
            "could not inspect helper support directory {path}: {}",
            error.source
        ))
    })?
    else {
        return Ok(());
    };
    let mode = metadata.permissions().mode() & 0o777;
    if !metadata.file_type().is_dir() || metadata.uid() != 0 || mode != 0o755 {
        return Err(installation_error(format!(
            "{path} must be a root-owned directory with mode 755 before removal"
        )));
    }

    Ok(())
}

fn probe_helper_lifecycle(socket_path: &Utf8Path) -> Result<PrivilegedHelperStatus, PlatformError> {
    let mut stream = connect_helper(socket_path)?;
    stream
        .write_all(HELPER_LIFECYCLE_PROBE)
        .map_err(PlatformError::PrivilegedHelperIo)?;
    let response = read_frame(BufReader::new(stream))?;
    parse_helper_lifecycle_response(&response)
}

/// Bootstrap can return before launchd has created the control socket.
fn wait_for_helper_lifecycle(
    socket_path: &Utf8Path,
) -> Result<PrivilegedHelperStatus, PlatformError> {
    let deadline = Deadline::after(&HELPER_SOCKET_WAIT);
    loop {
        match probe_helper_lifecycle(socket_path) {
            Err(PlatformError::PrivilegedHelperUnavailable) if !deadline.is_expired() => {
                clock::poll_blocking(Duration::from_millis(25));
            }
            result => return result,
        }
    }
}

pub(super) fn helper_listener() -> Result<UnixListener, PlatformError> {
    let socket_fds = raunch::activate_socket(HELPER_SOCKET_NAME).map_err(|error| {
        installation_error(format!("could not activate launchd socket: {error}"))
    })?;
    let [socket_fd] = socket_fds.as_slice() else {
        return Err(installation_error(format!(
            "launchd provided {} helper sockets, expected exactly one",
            socket_fds.len()
        )));
    };

    // SAFETY: launchd returned this owned listening socket descriptor exactly once for
    // the named service, and the descriptor is transferred to [`UnixListener`] here.
    Ok(unsafe { UnixListener::from_raw_fd(*socket_fd) })
}

pub(super) fn publish_staged_ca(
    owner_uid: u32,
    fingerprint: &str,
    publication: openssl::Publication,
) -> Result<(), PlatformError> {
    validate_fingerprint(fingerprint)?;
    let certificate_path = owner_ca_certificate_path(owner_uid)?;
    let pem = state::fs::read_to_string(&certificate_path)?;
    let der = certificate_der_from_pem(&pem).map_err(|_| PlatformError::X509)?;
    let local = LocalCaMetadata::from_certificate_der(&der)?;
    if local.fingerprint != fingerprint || !is_pv_ca_metadata(&local) {
        return Err(PlatformError::PrivilegedHelperRejected {
            message: "local CA does not match the requested PV fingerprint".to_string(),
        });
    }

    let root_candidate = Utf8Path::new(HELPER_CA_CANDIDATE_PATH);
    write_root_work_file(root_candidate, &certificate_pem(der))?;
    let result = (|| {
        let staged_pem = state::fs::read_to_string(root_candidate)?;
        let staged = LocalCaMetadata::from_certificate_pem(&staged_pem)?;
        if staged != local {
            return Err(PlatformError::SystemIntegration(
                "root-staged local CA changed before trust installation".to_string(),
            ));
        }
        openssl::publish(
            Utf8Path::new(OPENSSL_CA_DIRECTORY),
            root_candidate,
            fingerprint,
            publication,
            &NativeSystemTrustInspector,
        )
    })();
    let cleanup_result =
        crate::command::run_system_command("/bin/rm", &["-f", root_candidate.as_str()]);
    match (result, cleanup_result) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(error), Err(cleanup_error)) => Err(PlatformError::SystemIntegration(format!(
            "{error}; additionally failed to remove root CA candidate: {cleanup_error}"
        ))),
    }
}

fn root_owned_regular_file_present(
    path: &Utf8Path,
    expected_mode: u32,
) -> Result<bool, PlatformError> {
    let present = pv_fs::path_entry_exists(path).map_err(|error| {
        installation_error(format!("could not inspect {path}: {}", error.source))
    })?;
    if present {
        validate_root_owned_regular_file(path, expected_mode)?;
    }
    Ok(present)
}

pub(crate) fn validate_root_owned_file_if_present(path: &Utf8Path) -> Result<(), PlatformError> {
    let Some(metadata) = pv_fs::optional(pv_fs::symlink_metadata(path)).map_err(|error| {
        PlatformError::SystemIntegration(format!(
            "could not inspect fixed system path {path}: {}",
            error.source
        ))
    })?
    else {
        return Ok(());
    };
    if !metadata.file_type().is_file() || metadata.uid() != 0 {
        return Err(PlatformError::SystemIntegration(format!(
            "fixed system path must be a root-owned regular file: {path}"
        )));
    }

    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "root helper atomically writes fixed root-owned preparation files"
)]
pub(crate) fn write_root_work_file(path: &Utf8Path, content: &str) -> Result<(), PlatformError> {
    let parent = path.parent().ok_or_else(|| {
        PlatformError::SystemIntegration(format!("root work file has no parent: {path}"))
    })?;
    crate::command::run_system_command(
        "/usr/bin/install",
        &[
            "-d",
            "-o",
            "root",
            "-g",
            "wheel",
            "-m",
            "0755",
            parent.as_str(),
        ],
    )?;
    validate_root_owned_file_if_present(path)?;
    let temporary_path = path.with_extension("pv-helper-tmp");
    validate_root_owned_file_if_present(&temporary_path)?;
    std::fs::write(&temporary_path, content).map_err(|error| {
        PlatformError::SystemIntegration(format!("could not write {temporary_path}: {error}"))
    })?;
    std::fs::set_permissions(&temporary_path, std::fs::Permissions::from_mode(0o600)).map_err(
        |error| {
            PlatformError::SystemIntegration(format!(
                "could not secure root work file {temporary_path}: {error}"
            ))
        },
    )?;
    std::fs::rename(&temporary_path, path).map_err(|error| {
        PlatformError::SystemIntegration(format!("could not replace {path}: {error}"))
    })?;
    validate_root_owned_regular_file(path, 0o600)
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Write as _};
    use std::os::unix::{
        fs::symlink,
        net::{UnixListener, UnixStream},
    };
    use std::thread;
    use std::time::Duration;

    use super::{
        HELPER_SOCKET_NAME, HELPER_SOCKET_WAIT, HELPER_STANDARD_ERROR_PATH,
        HelperLaunchDaemonPlist, lock_machine_helper_lifecycle_file, probe_helper_lifecycle,
        render_launch_daemon_plist, wait_for_helper_lifecycle,
    };
    use crate::helper::{
        HELPER_LIFECYCLE_PROBE, HELPER_PROTOCOL_VERSION, HelperOperation, HelperPayload,
        PRIVILEGED_HELPER_VERSION, PrivilegedHelperMetadata, call_helper, read_frame,
        serve_next_helper_connection, validate_root_owned_regular_file,
    };
    use crate::{PlatformError, clock};
    use anyhow::{Context, anyhow};
    use camino_tempfile::tempdir;
    #[test]
    fn machine_helper_lifecycle_lock_rejects_a_concurrent_holder() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let path = tempdir.path().join("helper-lifecycle.lock");
        state::fs::write_sensitive_file(&path, "")?;

        let _first = lock_machine_helper_lifecycle_file(&path)?;
        let second = lock_machine_helper_lifecycle_file(&path);

        assert!(matches!(
            second,
            Err(PlatformError::PrivilegedHelperInstallation(message))
                if message.contains("already in progress")
        ));

        Ok(())
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "helper validation test fixture requires a hostile symlink"
    )]
    fn root_owned_regular_file_validation_rejects_a_symlink() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let target = tempdir.path().join("target");
        let link = tempdir.path().join("link");
        state::fs::write_sensitive_file(&target, "content")?;
        symlink(&target, &link)?;

        assert!(matches!(
            validate_root_owned_regular_file(&link, 0o600),
            Err(PlatformError::PrivilegedHelperInstallation(message))
                if message == format!("{link} must be a regular file")
        ));

        Ok(())
    }

    #[test]
    fn launch_daemon_uses_reboot_safe_socket_and_stderr_log() -> anyhow::Result<()> {
        let content = render_launch_daemon_plist(501, 20)?;
        let plist = plist::from_bytes::<HelperLaunchDaemonPlist>(content.as_bytes())?;
        let socket = plist
            .sockets
            .get(HELPER_SOCKET_NAME)
            .context("rendered LaunchDaemon is missing its control socket")?;

        assert_eq!(socket.path, "/var/run/com.prvious.pv.helper.sock");
        assert_eq!(plist.standard_error_path, HELPER_STANDARD_ERROR_PATH);

        Ok(())
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "helper test fixture needs a blocking Unix socket server"
    )]
    fn helper_bootstraps_and_serves_requests_across_disconnects() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        let socket_path = tempdir.path().join("helper.sock");
        let server_path = socket_path.clone();
        let owner_uid = rustix::process::getuid().as_raw();
        let metadata = PrivilegedHelperMetadata {
            owner_uid,
            helper_version: PRIVILEGED_HELPER_VERSION.to_owned(),
            protocol_version: HELPER_PROTOCOL_VERSION,
        };
        let server = thread::spawn(move || -> anyhow::Result<()> {
            clock::poll_blocking(Duration::from_millis(75));
            let listener = UnixListener::bind(server_path)?;
            // Bootstrap, disconnect, probe, status and port inspection all use this listener.
            for _ in 0..5 {
                serve_next_helper_connection(&listener, &metadata)?;
            }

            // A malformed bootstrap reply must be rejected without retrying.
            let (mut stream, _) = listener.accept()?;
            assert_eq!(
                read_frame(BufReader::new(&mut stream))?,
                HELPER_LIFECYCLE_PROBE
            );
            stream.write_all(b"invalid\n")?;
            Ok(())
        });
        let status = wait_for_helper_lifecycle(&socket_path)?;
        assert_eq!(status.version, PRIVILEGED_HELPER_VERSION);
        assert_eq!(status.protocol_version, HELPER_PROTOCOL_VERSION);
        assert_eq!(status.owner_uid, owner_uid);

        drop(UnixStream::connect(&socket_path)?);
        assert_eq!(probe_helper_lifecycle(&socket_path)?, status);
        let payload = call_helper(&socket_path, HelperOperation::Status)?;
        assert!(matches!(payload, HelperPayload::Status(current) if current == status));
        let payload = call_helper(&socket_path, HelperOperation::LowPortInspect)?;
        let HelperPayload::LowPorts(inspection) = payload else {
            return Err(anyhow!(
                "helper returned an unexpected low-port inspection payload"
            ));
        };
        assert_eq!(
            inspection
                .ports
                .iter()
                .map(|state| state.port)
                .collect::<Vec<_>>(),
            [80, 443]
        );
        assert!(
            inspection
                .ports
                .iter()
                .filter(|state| state.available)
                .all(|state| state.owners.is_empty())
        );

        assert!(matches!(
            wait_for_helper_lifecycle(&socket_path),
            Err(PlatformError::PrivilegedHelperInstallation(_))
        ));
        server.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn helper_bootstrap_wait_stops_when_the_socket_never_appears() -> anyhow::Result<()> {
        let tempdir = tempdir()?;
        clock::install_fake_for_test().advance_when_waiting_in_background(&HELPER_SOCKET_WAIT);
        let result = wait_for_helper_lifecycle(&tempdir.path().join("missing.sock"));
        assert!(matches!(
            result,
            Err(PlatformError::PrivilegedHelperUnavailable)
        ));
        Ok(())
    }
}
