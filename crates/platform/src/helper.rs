#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
use linux::helper_listener;
#[cfg(target_os = "linux")]
pub use linux::{
    HELPER_EXECUTABLE_PATH, HELPER_METADATA_PATH, HELPER_SOCKET_PATH, install_privileged_helper,
    remove_privileged_helper, run_privileged_helper_lifecycle,
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::helper_listener;
#[cfg(target_os = "macos")]
pub use macos::{
    HELPER_EXECUTABLE_PATH, HELPER_METADATA_PATH, HELPER_SOCKET_PATH, install_privileged_helper,
    remove_privileged_helper,
};
#[cfg(target_os = "macos")]
pub(crate) use macos::{validate_root_owned_file_if_present, write_root_work_file};

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ca::{certificate_der_from_pem, certificate_pem, local_root_metadata};
#[cfg(target_os = "macos")]
use crate::trust::openssl;
use crate::{LocalCaMetadata, LowPortInspection, PlatformError, ResolverConfig, Result};
#[cfg(target_os = "macos")]
use crate::{NativeSystemTrustInspector, OPENSSL_CA_DIRECTORY};

pub const HELPER_PROTOCOL_VERSION: u32 = 5;
pub const PRIVILEGED_HELPER_VERSION: &str = env!("CARGO_PKG_VERSION");

const HELPER_LIFECYCLE_PROBE: &[u8] = b"PV-HELPER-LIFECYCLE-PROBE\n";
const HELPER_LIFECYCLE_READY_PREFIX: &str = "PV-HELPER-LIFECYCLE-READY";
const MAX_MESSAGE_BYTES: usize = 16 * 1024;
// Read one extra byte to distinguish an oversized frame from a full one.
const FRAME_READ_LIMIT: u64 = MAX_MESSAGE_BYTES as u64 + 1;
const HELPER_IO_TIMEOUT: Duration = Duration::from_secs(5);
const HELPER_SOCKET_POLL: Duration = Duration::from_millis(25);

#[expect(
    clippy::disallowed_types,
    reason = "the helper owns validated root file handles, including the lifecycle lock"
)]
type RootFile = std::fs::File;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrivilegedHelperStatus {
    pub version: String,
    pub protocol_version: u32,
    pub owner_uid: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrivilegedHelperInstallOutcome {
    pub status: PrivilegedHelperStatus,
    pub cleanup_warning: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrivilegedHelperMetadata {
    pub owner_uid: u32,
    pub helper_version: String,
    pub protocol_version: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct HelperRequest {
    protocol_version: u32,
    operation: HelperOperation,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum HelperOperation {
    Status,
    DnsApply {
        port: u16,
    },
    DnsRemove,
    LowPortInspect,
    CaApply {
        fingerprint: String,
    },
    CaRemove {
        fingerprint: String,
    },
    #[cfg(target_os = "macos")]
    CaRemoveOpenSsl,
    #[cfg(target_os = "macos")]
    CaRepairOpenSsl {
        fingerprint: String,
    },
    UnprivilegedPortsApply,
    UnprivilegedPortsRemove,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct HelperResponse {
    protocol_version: u32,
    outcome: HelperOutcome,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum HelperOutcome {
    Success {
        payload: HelperPayload,
    },
    Error {
        code: HelperErrorCode,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HelperErrorCode {
    AuthenticationFailed,
    ProtocolMismatch,
    InvalidRequest,
    SystemIntegrationFailed,
    InternalError,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum HelperPayload {
    Empty,
    Status(PrivilegedHelperStatus),
    LowPorts(LowPortInspection),
}

#[derive(Clone, Debug, Default)]
pub struct PrivilegedHelperClient;

impl PrivilegedHelperClient {
    pub fn status(&self) -> Result<PrivilegedHelperStatus> {
        match self.call(HelperOperation::Status)? {
            HelperPayload::Status(status) => Ok(status),
            payload => Err(unexpected_payload("status", &payload)),
        }
    }

    pub fn apply_dns(&self, config: &ResolverConfig) -> Result<()> {
        expect_empty(self.call(HelperOperation::DnsApply { port: config.port })?)
    }

    pub fn remove_dns(&self) -> Result<()> {
        expect_empty(self.call(HelperOperation::DnsRemove)?)
    }

    pub fn inspect_low_ports(&self) -> Result<LowPortInspection> {
        match self.call(HelperOperation::LowPortInspect)? {
            HelperPayload::LowPorts(inspection) => Ok(inspection),
            payload => Err(unexpected_payload("low-port inspection", &payload)),
        }
    }

    pub fn apply_ca(&self, fingerprint: &str) -> Result<()> {
        validate_fingerprint(fingerprint)?;
        expect_empty(self.call(HelperOperation::CaApply {
            fingerprint: fingerprint.to_string(),
        })?)
    }

    #[cfg(target_os = "macos")]
    pub fn repair_openssl_ca(&self, fingerprint: &str) -> Result<()> {
        validate_fingerprint(fingerprint)?;
        expect_empty(self.call(HelperOperation::CaRepairOpenSsl {
            fingerprint: fingerprint.to_string(),
        })?)
    }

    pub fn remove_ca(&self, fingerprint: &str) -> Result<()> {
        validate_fingerprint(fingerprint)?;
        expect_empty(self.call(HelperOperation::CaRemove {
            fingerprint: fingerprint.to_string(),
        })?)
    }

    #[cfg(target_os = "macos")]
    pub fn remove_openssl_ca(&self) -> Result<()> {
        expect_empty(self.call(HelperOperation::CaRemoveOpenSsl)?)
    }

    /// Lets PV open ports 80 and 443, now and after every boot.
    #[cfg(target_os = "linux")]
    pub fn apply_unprivileged_ports(&self) -> Result<()> {
        expect_empty(self.call(HelperOperation::UnprivilegedPortsApply)?)
    }

    /// Removes PV's port setting, leaving any other tool's alone.
    #[cfg(target_os = "linux")]
    pub fn remove_unprivileged_ports(&self) -> Result<()> {
        expect_empty(self.call(HelperOperation::UnprivilegedPortsRemove)?)
    }

    fn call(&self, operation: HelperOperation) -> Result<HelperPayload> {
        call_helper(Utf8Path::new(HELPER_SOCKET_PATH), operation)
    }
}

/// Rollback attempts independent repairs even if an earlier one failed.
fn record_failure(errors: &mut Vec<String>, result: Result<()>) {
    if let Err(error) = result {
        errors.push(error.to_string());
    }
}

fn installation_error(message: impl Into<String>) -> PlatformError {
    PlatformError::PrivilegedHelperInstallation(message.into())
}

fn exists(path: &str) -> Result<bool> {
    pv_fs::path_entry_exists(Utf8Path::new(path))
        .map_err(|error| installation_error(error.to_string()))
}

fn stage_helper_file(source: &Utf8Path, destination: &str, mode: &str) -> Result<()> {
    let group = if cfg!(target_os = "macos") {
        "wheel"
    } else {
        "root"
    };
    run_sudo(&[
        "/usr/bin/install",
        "-o",
        "root",
        "-g",
        group,
        "-m",
        mode,
        source.as_str(),
        destination,
    ])
}

fn validate_staged_executable(path: &Utf8Path, expected_sha256: &str) -> Result<()> {
    validate_root_owned_regular_file(path, 0o755)?;
    verify_helper_checksum(path, expected_sha256, "root-staged helper")
}

fn require_identity(
    status: &PrivilegedHelperStatus,
    owner_uid: u32,
    version: &str,
    protocol: u32,
) -> Result<()> {
    if status.owner_uid != owner_uid
        || status.version != version
        || status.protocol_version != protocol
    {
        return Err(installation_error(format!(
            "installed helper identity did not match requested version {version}, protocol {protocol}, owner UID {owner_uid}: {status:?}"
        )));
    }
    Ok(())
}

fn require_matching_helper_owner(installed_uid: u32, owner_uid: u32) -> Result<()> {
    if installed_uid == owner_uid {
        return Ok(());
    }
    Err(installation_error(format!(
        "helper belongs to installing UID {installed_uid}; uninstall it from that account before setting up UID {owner_uid}"
    )))
}

fn validate_helper_identity(helper_version: &str, protocol_version: u32) -> Result<()> {
    let components = helper_version.split('.').collect::<Vec<_>>();
    let valid_version = components.len() == 3
        && components.iter().all(|component| {
            !component.is_empty()
                && component.bytes().all(|byte| byte.is_ascii_digit())
                && (*component == "0" || !component.starts_with('0'))
        });
    if !valid_version || protocol_version == 0 {
        return Err(installation_error(
            "helper version and protocol identity are invalid",
        ));
    }

    Ok(())
}

pub(crate) const SUDO_EXECUTABLE: &str = "/usr/bin/sudo";

fn run_sudo(args: &[&str]) -> Result<()> {
    crate::command::run_system_command(SUDO_EXECUTABLE, args)
}

#[cfg(target_os = "linux")]
fn run_sudo_output(args: &[&str]) -> Result<String> {
    crate::command::run_system_command_output(SUDO_EXECUTABLE, args)
}

fn validate_regular_file_owned_by(path: &Utf8Path, expected_uid: u32) -> Result<()> {
    let metadata = pv_fs::symlink_metadata(path).map_err(|error| {
        installation_error(format!(
            "could not inspect helper candidate {path}: {}",
            error.source
        ))
    })?;
    if !metadata.file_type().is_file() || metadata.uid() != expected_uid {
        return Err(installation_error(format!(
            "helper candidate must be a regular file owned by UID {expected_uid}: {path}"
        )));
    }

    Ok(())
}

fn verify_helper_checksum(path: &Utf8Path, expected_sha256: &str, description: &str) -> Result<()> {
    let mut file = pv_fs::open_file(path).map_err(|error| {
        installation_error(format!(
            "could not open helper candidate {path}: {}",
            error.source
        ))
    })?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).map_err(|error| {
        installation_error(format!("could not hash helper candidate {path}: {error}"))
    })?;
    let actual_sha256 = format!("{:x}", hasher.finalize());
    if actual_sha256 != expected_sha256 {
        return Err(installation_error(format!(
            "{description} checksum mismatch: expected {expected_sha256}, got {actual_sha256}"
        )));
    }
    Ok(())
}

fn expect_empty(payload: HelperPayload) -> Result<()> {
    match payload {
        HelperPayload::Empty => Ok(()),
        payload => Err(unexpected_payload("mutation", &payload)),
    }
}

fn unexpected_payload(operation: &str, payload: &HelperPayload) -> PlatformError {
    PlatformError::PrivilegedHelperRejected {
        message: format!("unexpected response payload for {operation}: {payload:?}"),
    }
}

fn call_helper(socket_path: &Utf8Path, operation: HelperOperation) -> Result<HelperPayload> {
    #[cfg(target_os = "macos")]
    let read_timeout = HELPER_IO_TIMEOUT;
    #[cfg(target_os = "linux")]
    let read_timeout = match &operation {
        HelperOperation::DnsApply { .. } | HelperOperation::DnsRemove => {
            crate::resolver::DNS_MUTATION_TIMEOUT + HELPER_IO_TIMEOUT
        }
        HelperOperation::CaApply { .. } | HelperOperation::CaRemove { .. } => {
            crate::trust::linux::COMMAND_TIMEOUT + HELPER_IO_TIMEOUT
        }
        _ => HELPER_IO_TIMEOUT,
    };
    let mut stream = connect_helper(socket_path, read_timeout)?;
    let request = HelperRequest {
        protocol_version: HELPER_PROTOCOL_VERSION,
        operation,
    };
    write_message(&mut stream, &request)?;
    let response: HelperResponse = read_message(BufReader::new(stream))?;

    if response.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(PlatformError::PrivilegedHelperProtocolMismatch {
            expected: HELPER_PROTOCOL_VERSION,
            actual: response.protocol_version,
        });
    }

    match response.outcome {
        HelperOutcome::Success { payload } => Ok(payload),
        HelperOutcome::Error { code, message } => Err(match code {
            HelperErrorCode::AuthenticationFailed => {
                PlatformError::PrivilegedHelperAuthentication(message)
            }
            HelperErrorCode::ProtocolMismatch => PlatformError::PrivilegedHelperRemote {
                code: "protocol_mismatch".to_string(),
                message,
            },
            HelperErrorCode::InvalidRequest => PlatformError::PrivilegedHelperRejected { message },
            HelperErrorCode::SystemIntegrationFailed => PlatformError::SystemIntegration(message),
            HelperErrorCode::InternalError => PlatformError::PrivilegedHelperRemote {
                code: "internal_error".to_string(),
                message,
            },
        }),
    }
}

fn helper_socket_unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn connect_helper(socket_path: &Utf8Path, read_timeout: Duration) -> Result<UnixStream> {
    let stream = UnixStream::connect(socket_path).map_err(|source| {
        if helper_socket_unavailable(&source) {
            PlatformError::PrivilegedHelperUnavailable
        } else if source.kind() == io::ErrorKind::PermissionDenied {
            PlatformError::PrivilegedHelperAuthentication(
                "caller cannot access the installing account's helper socket".to_string(),
            )
        } else {
            PlatformError::PrivilegedHelperIo(source)
        }
    })?;
    set_helper_timeouts(&stream, read_timeout)?;
    Ok(stream)
}

fn set_helper_timeouts(stream: &UnixStream, read_timeout: Duration) -> Result<()> {
    stream
        .set_read_timeout(Some(read_timeout))
        .and_then(|()| stream.set_write_timeout(Some(HELPER_IO_TIMEOUT)))
        .map_err(PlatformError::PrivilegedHelperIo)
}

fn parse_helper_lifecycle_response(response: &[u8]) -> Result<PrivilegedHelperStatus> {
    let response = std::str::from_utf8(response).map_err(|error| {
        installation_error(format!("helper lifecycle response was not UTF-8: {error}"))
    })?;
    let response = response
        .strip_suffix('\n')
        .ok_or_else(|| installation_error("helper lifecycle response was not newline-delimited"))?;
    let mut fields = response.split('\t');
    let [prefix, version, protocol_version, owner_uid] = std::array::from_fn(|_| fields.next());
    if prefix != Some(HELPER_LIFECYCLE_READY_PREFIX) || fields.next().is_some() {
        return Err(installation_error(
            "helper lifecycle response had an invalid shape",
        ));
    }
    let (Some(version), Some(protocol_version), Some(owner_uid)) =
        (version, protocol_version, owner_uid)
    else {
        return Err(installation_error(
            "helper lifecycle response was incomplete",
        ));
    };
    let number = |field: &str, value: &str| {
        value.parse::<u32>().map_err(|error| {
            installation_error(format!("helper lifecycle {field} was invalid: {error}"))
        })
    };
    let protocol_version = number("protocol version", protocol_version)?;
    let owner_uid = number("owner UID", owner_uid)?;
    validate_helper_identity(version, protocol_version)?;

    Ok(PrivilegedHelperStatus {
        version: version.to_string(),
        protocol_version,
        owner_uid,
    })
}

fn write_message(writer: &mut impl Write, message: &impl Serialize) -> Result<()> {
    let message = serde_json::to_vec(message)?;
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(PlatformError::PrivilegedHelperRejected {
            message: "message exceeds the helper protocol size limit".to_string(),
        });
    }

    writer
        .write_all(&message)
        .and_then(|()| writer.write_all(b"\n"))
        .map_err(PlatformError::PrivilegedHelperIo)
}

fn read_message<T: for<'de> Deserialize<'de>>(reader: impl BufRead) -> Result<T> {
    Ok(serde_json::from_slice(&read_frame(reader)?)?)
}

fn read_frame(reader: impl BufRead) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(FRAME_READ_LIMIT)
        .read_until(b'\n', &mut bytes)
        .map_err(PlatformError::PrivilegedHelperIo)?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(PlatformError::PrivilegedHelperRejected {
            message: "helper protocol message exceeds the size limit".to_string(),
        });
    }
    if !bytes.ends_with(b"\n") {
        return Err(PlatformError::PrivilegedHelperIo(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "helper protocol connection closed before a complete frame was received",
        )));
    }
    Ok(bytes)
}

pub(crate) fn validate_fingerprint(fingerprint: &str) -> Result<()> {
    if fingerprint.len() == 64
        && fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Ok(());
    }

    Err(PlatformError::PrivilegedHelperRejected {
        message: "CA fingerprint must be 64 lowercase hexadecimal characters".to_string(),
    })
}

fn serve_next_helper_connection(
    listener: &UnixListener,
    metadata: &PrivilegedHelperMetadata,
) -> Result<()> {
    let (mut stream, _address) = listener
        .accept()
        .map_err(PlatformError::PrivilegedHelperIo)?;
    if let Err(error) = serve_helper_connection(&mut stream, metadata) {
        let mut standard_error = io::stderr().lock();
        writeln!(standard_error, "pv-helper: {error}")
            .map_err(PlatformError::PrivilegedHelperIo)?;
    }

    Ok(())
}

fn serve_helper_connection(
    stream: &mut UnixStream,
    metadata: &PrivilegedHelperMetadata,
) -> Result<()> {
    set_helper_timeouts(stream, HELPER_IO_TIMEOUT)?;
    let response = handle_connection(stream, metadata);
    match response {
        HelperConnectionResponse::Operational(response) => write_message(stream, &response)?,
        HelperConnectionResponse::Lifecycle(response) => stream
            .write_all(response.as_bytes())
            .map_err(PlatformError::PrivilegedHelperIo)?,
    }

    Ok(())
}

pub fn serve_privileged_helper() -> Result<()> {
    if !rustix::process::getuid().is_root() {
        return Err(PlatformError::PrivilegedHelperAuthentication(
            "helper must run as root".to_owned(),
        ));
    }
    let metadata = read_helper_metadata()?;
    validate_helper_metadata(&metadata)?;
    let listener = helper_listener()?;
    loop {
        serve_next_helper_connection(&listener, &metadata)?;
    }
}

enum HelperConnectionResponse {
    Operational(HelperResponse),
    Lifecycle(String),
}

fn handle_connection(
    stream: &mut UnixStream,
    metadata: &PrivilegedHelperMetadata,
) -> HelperConnectionResponse {
    let frame = match authenticate_peer(stream, metadata.owner_uid)
        .and_then(|()| read_frame(BufReader::new(stream)))
    {
        Ok(frame) => frame,
        Err(error) => {
            return HelperConnectionResponse::Operational(error_response(error));
        }
    };
    if frame == HELPER_LIFECYCLE_PROBE {
        return HelperConnectionResponse::Lifecycle(format!(
            "{HELPER_LIFECYCLE_READY_PREFIX}\t{PRIVILEGED_HELPER_VERSION}\t{HELPER_PROTOCOL_VERSION}\t{}\n",
            metadata.owner_uid
        ));
    }
    let outcome = serde_json::from_slice::<HelperRequest>(&frame)
        .map_err(PlatformError::from)
        .and_then(|request| dispatch_request(request, metadata));

    HelperConnectionResponse::Operational(match outcome {
        Ok(payload) => successful_response(payload),
        Err(error) => error_response(error),
    })
}

fn authenticate_peer(stream: &UnixStream, owner_uid: u32) -> Result<()> {
    #[cfg(target_os = "macos")]
    let (peer_uid, _peer_gid) = nix::unistd::getpeereid(stream).map_err(|error| {
        PlatformError::PrivilegedHelperAuthentication(format!(
            "could not inspect Unix peer credentials: {error}"
        ))
    })?;
    #[cfg(target_os = "linux")]
    let peer_uid = rustix::net::sockopt::socket_peercred(stream)
        .map_err(|error| {
            PlatformError::PrivilegedHelperAuthentication(format!(
                "could not inspect Unix peer credentials: {error}"
            ))
        })?
        .uid;
    if peer_uid.as_raw() != owner_uid {
        return Err(PlatformError::PrivilegedHelperAuthentication(format!(
            "caller UID {} does not match installing UID {owner_uid}",
            peer_uid.as_raw()
        )));
    }

    Ok(())
}

fn dispatch_request(
    request: HelperRequest,
    metadata: &PrivilegedHelperMetadata,
) -> Result<HelperPayload> {
    if request.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(PlatformError::PrivilegedHelperProtocolMismatch {
            expected: HELPER_PROTOCOL_VERSION,
            actual: request.protocol_version,
        });
    }

    match request.operation {
        HelperOperation::Status => {
            return Ok(HelperPayload::Status(PrivilegedHelperStatus {
                version: PRIVILEGED_HELPER_VERSION.to_string(),
                protocol_version: HELPER_PROTOCOL_VERSION,
                owner_uid: metadata.owner_uid,
            }));
        }
        HelperOperation::LowPortInspect => {
            return Ok(HelperPayload::LowPorts(
                crate::low_port::inspect_loopback_ports(&[80, 443])?,
            ));
        }
        HelperOperation::DnsApply { port } => {
            validate_high_port("DNS", port)?;
            crate::resolver::apply_resolver_config_privileged(&ResolverConfig::new(port))?;
        }
        HelperOperation::DnsRemove => crate::resolver::remove_resolver_config_privileged()?,
        #[cfg(target_os = "macos")]
        HelperOperation::CaApply { fingerprint } => macos::publish_staged_ca(
            metadata.owner_uid,
            &fingerprint,
            openssl::Publication::Apply,
        )?,
        #[cfg(target_os = "macos")]
        HelperOperation::CaRepairOpenSsl { fingerprint } => macos::publish_staged_ca(
            metadata.owner_uid,
            &fingerprint,
            openssl::Publication::Repair,
        )?,
        #[cfg(target_os = "macos")]
        HelperOperation::CaRemove { fingerprint } => {
            validate_fingerprint(&fingerprint)?;
            openssl::unpublish(
                Utf8Path::new(OPENSSL_CA_DIRECTORY),
                &fingerprint,
                &NativeSystemTrustInspector,
            )?;
        }
        #[cfg(target_os = "macos")]
        HelperOperation::CaRemoveOpenSsl => {
            openssl::remove_openssl_ca_files(Utf8Path::new(OPENSSL_CA_DIRECTORY))?
        }
        #[cfg(target_os = "linux")]
        HelperOperation::CaApply { fingerprint } => {
            crate::trust::linux::apply_system_ca_privileged(metadata.owner_uid, &fingerprint)?
        }
        #[cfg(target_os = "linux")]
        HelperOperation::CaRemove { fingerprint } => {
            crate::trust::linux::untrust_system_ca_privileged(&fingerprint)?
        }
        #[cfg(target_os = "linux")]
        HelperOperation::UnprivilegedPortsApply => {
            crate::unprivileged_ports::apply_unprivileged_ports_privileged()?
        }
        #[cfg(target_os = "linux")]
        HelperOperation::UnprivilegedPortsRemove => {
            crate::unprivileged_ports::remove_unprivileged_ports_privileged()?
        }
        #[cfg(target_os = "macos")]
        HelperOperation::UnprivilegedPortsApply | HelperOperation::UnprivilegedPortsRemove => {
            return Err(PlatformError::UnsupportedLowPortFrontend);
        }
    }
    Ok(HelperPayload::Empty)
}

/// Return only the public root for staging and the metadata to verify after staging.
pub(crate) fn owner_ca_certificate(
    owner_uid: u32,
    fingerprint: &str,
) -> Result<(String, LocalCaMetadata)> {
    let pem = state::fs::read_to_string(&owner_ca_certificate_path(owner_uid)?)?;
    let der = certificate_der_from_pem(&pem).map_err(|_| PlatformError::X509)?;
    let metadata = local_root_metadata(&der)?;
    if metadata.fingerprint != fingerprint {
        return Err(PlatformError::PrivilegedHelperRejected {
            message: "local CA does not match the requested PV fingerprint".to_owned(),
        });
    }
    Ok((certificate_pem(der), metadata))
}

fn owner_ca_certificate_path(owner_uid: u32) -> Result<Utf8PathBuf> {
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(owner_uid))
        .map_err(|error| {
            PlatformError::PrivilegedHelperAuthentication(format!(
                "could not resolve installing user: {error}"
            ))
        })?
        .ok_or_else(|| {
            PlatformError::PrivilegedHelperAuthentication(format!(
                "installing UID {owner_uid} does not resolve to a local account"
            ))
        })?;
    let home = Utf8PathBuf::from_path_buf(user.dir).map_err(|path| {
        PlatformError::PrivilegedHelperAuthentication(format!(
            "installing user's home is not valid UTF-8: {}",
            path.to_string_lossy()
        ))
    })?;

    Ok(home.join(".pv/certificates/ca.pem"))
}

fn read_helper_metadata() -> Result<PrivilegedHelperMetadata> {
    let mode = if cfg!(target_os = "linux") {
        0o600
    } else {
        0o644
    };
    let content = read_root_owned_text(Utf8Path::new(HELPER_METADATA_PATH), mode)?;
    Ok(serde_json::from_str(&content)?)
}

fn read_root_owned_text(path: &Utf8Path, mode: u32) -> Result<String> {
    validate_root_owned_regular_file(path, mode)?;
    state::fs::read_to_string(path).map_err(|error| installation_error(error.to_string()))
}

fn validate_helper_metadata(metadata: &PrivilegedHelperMetadata) -> Result<()> {
    if metadata.helper_version != PRIVILEGED_HELPER_VERSION {
        return Err(installation_error(format!(
            "metadata helper version {} does not match binary version {PRIVILEGED_HELPER_VERSION}",
            metadata.helper_version
        )));
    }
    if metadata.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(PlatformError::PrivilegedHelperProtocolMismatch {
            expected: HELPER_PROTOCOL_VERSION,
            actual: metadata.protocol_version,
        });
    }
    if metadata.owner_uid == 0 {
        return Err(PlatformError::PrivilegedHelperAuthentication(
            "installing user UID must not be root".to_string(),
        ));
    }

    Ok(())
}

fn validate_root_owned_regular_file(path: &Utf8Path, expected_mode: u32) -> Result<()> {
    let metadata = pv_fs::symlink_metadata(path).map_err(|error| {
        installation_error(format!("could not inspect {path}: {}", error.source))
    })?;
    if !metadata.file_type().is_file() {
        return Err(installation_error(format!("{path} must be a regular file")));
    }
    let actual_mode = metadata.permissions().mode() & 0o777;
    if metadata.uid() != 0 || actual_mode != expected_mode {
        return Err(installation_error(format!(
            "{path} must be root-owned with mode {expected_mode:o}"
        )));
    }

    Ok(())
}

pub(crate) fn validate_high_port(label: &str, port: u16) -> Result<()> {
    if port >= 1024 {
        return Ok(());
    }

    Err(PlatformError::PrivilegedHelperRejected {
        message: format!("{label} port {port} is not an unprivileged high port"),
    })
}

fn successful_response(payload: HelperPayload) -> HelperResponse {
    HelperResponse {
        protocol_version: HELPER_PROTOCOL_VERSION,
        outcome: HelperOutcome::Success { payload },
    }
}

fn error_response(error: PlatformError) -> HelperResponse {
    HelperResponse {
        protocol_version: HELPER_PROTOCOL_VERSION,
        outcome: HelperOutcome::Error {
            code: helper_error_code(&error),
            message: error.to_string(),
        },
    }
}

fn helper_error_code(error: &PlatformError) -> HelperErrorCode {
    match error {
        PlatformError::PrivilegedHelperAuthentication(_) => HelperErrorCode::AuthenticationFailed,
        PlatformError::PrivilegedHelperProtocolMismatch { .. } => HelperErrorCode::ProtocolMismatch,
        PlatformError::PrivilegedHelperRejected { .. } => HelperErrorCode::InvalidRequest,
        #[cfg(target_os = "macos")]
        PlatformError::UnsupportedLowPortFrontend => HelperErrorCode::SystemIntegrationFailed,
        PlatformError::SystemIntegration(_)
        | PlatformError::SystemIntegrationCommand { .. }
        | PlatformError::SystemIntegrationCommandStatus { .. } => {
            HelperErrorCode::SystemIntegrationFailed
        }
        _ => HelperErrorCode::InternalError,
    }
}

#[cfg(test)]
mod tests {

    use std::io::{BufReader, Cursor, ErrorKind};
    use std::os::unix::net::UnixStream;

    use std::time::Duration;

    #[cfg(target_os = "macos")]
    use anyhow::anyhow;

    #[cfg(target_os = "macos")]
    use pv_fake::{TcpHolder, TcpHolderConfig};

    use super::{
        HELPER_PROTOCOL_VERSION, HelperConnectionResponse, HelperErrorCode, HelperOperation,
        HelperOutcome, HelperRequest, HelperResponse, MAX_MESSAGE_BYTES, PrivilegedHelperMetadata,
        handle_connection, parse_helper_lifecycle_response, read_frame, read_message,
        require_matching_helper_owner, validate_fingerprint, validate_high_port, write_message,
    };
    #[cfg(target_os = "macos")]
    use super::{HelperPayload, PRIVILEGED_HELPER_VERSION, dispatch_request};
    use crate::PlatformError;

    #[test]
    fn request_validation_rejects_low_ports_and_malformed_fingerprints() {
        assert!(validate_high_port("DNS", 1024).is_ok());
        assert!(validate_high_port("DNS", 53).is_err());
        assert!(validate_fingerprint(&"a".repeat(64)).is_ok());
        assert!(validate_fingerprint(&"A".repeat(64)).is_err());
        assert!(validate_fingerprint("abc").is_err());
    }

    #[test]
    fn helper_replacement_rejects_a_different_installing_account() {
        assert!(require_matching_helper_owner(501, 501).is_ok());
        assert!(require_matching_helper_owner(501, 502).is_err());
    }

    #[test]
    fn lifecycle_response_is_independent_from_the_operational_protocol_schema() -> anyhow::Result<()>
    {
        let status =
            parse_helper_lifecycle_response(b"PV-HELPER-LIFECYCLE-READY\t3.0.0\t9\t501\n")?;

        assert_eq!(status.version, "3.0.0");
        assert_eq!(status.protocol_version, 9);
        assert_eq!(status.owner_uid, 501);
        for invalid in [
            "3.0.0\t9",
            "3.0.0\t9\t501\textra",
            "01.0.0\t1\t501",
            "1.0\t1\t501",
            "1.0.0\t0\t501",
        ] {
            let response = format!("PV-HELPER-LIFECYCLE-READY\t{invalid}\n");
            assert!(
                parse_helper_lifecycle_response(response.as_bytes()).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn protocol_reader_reports_premature_eof_as_io_failure() {
        let limit = vec![b'a'; MAX_MESSAGE_BYTES];
        for frame in [b"".as_slice(), b"partial frame", &limit] {
            let error = read_frame(frame);
            assert!(matches!(
                error,
                Err(PlatformError::PrivilegedHelperIo(source))
                    if source.kind() == ErrorKind::UnexpectedEof
            ));
        }
    }

    #[test]
    fn protocol_limit_includes_the_newline_and_preserves_the_next_frame() -> anyhow::Result<()> {
        let valid = format!("{}\n", "a".repeat(MAX_MESSAGE_BYTES - 1));
        let mut reader = BufReader::new(Cursor::new(format!("{valid}next\n")));
        assert_eq!(read_frame(&mut reader)?, valid.as_bytes());
        assert_eq!(read_frame(&mut reader)?, b"next\n");

        let limit = "a".repeat(MAX_MESSAGE_BYTES);
        for oversized in [format!("{limit}a"), format!("{limit}\n")] {
            assert!(matches!(
                read_frame(oversized.as_bytes()),
                Err(PlatformError::PrivilegedHelperRejected { message })
                    if message == "helper protocol message exceeds the size limit"
            ));
        }
        Ok(())
    }

    #[test]
    fn protocol_rejects_unknown_fields() {
        let mut message = Cursor::new(
            br#"{"protocol_version":3,"operation":{"name":"status"},"command":"/bin/sh"}
"#,
        );

        assert!(matches!(
            read_message::<HelperRequest>(&mut message),
            Err(crate::PlatformError::PrivilegedHelperProtocol(_))
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires root and free loopback ports 80 and 443; run in every macOS CI lane"]
    fn low_port_inspection_names_a_root_owned_listener_as_root() -> anyhow::Result<()> {
        if !rustix::process::geteuid().is_root() {
            return Err(anyhow!("run this test as root"));
        }
        let metadata = PrivilegedHelperMetadata {
            owner_uid: rustix::process::getuid().as_raw(),
            helper_version: PRIVILEGED_HELPER_VERSION.to_owned(),
            protocol_version: HELPER_PROTOCOL_VERSION,
        };
        for port in [80, 443] {
            let free = crate::low_port::inspect_loopback_ports(&[80, 443])?;
            assert!(free.ports.iter().all(|state| state.available));
            let (mut holder, _) = TcpHolder::start(TcpHolderConfig {
                reuse_address: true,
                ..TcpHolderConfig::listening(([127, 0, 0, 1], port).into())
            })?;
            let pid = holder.pid();
            assert_ne!(pid, std::process::id());
            let inspection = dispatch_request(
                HelperRequest {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    operation: HelperOperation::LowPortInspect,
                },
                &metadata,
            )?;
            let HelperPayload::LowPorts(inspection) = inspection else {
                return Err(anyhow!("unexpected LowPortInspect response"));
            };
            let held = inspection
                .ports
                .iter()
                .find(|state| state.port == port)
                .ok_or_else(|| anyhow!("inspection omitted port {port}"))?;
            assert!(!held.available);
            assert_eq!(held.owners.len(), 1);
            assert_eq!(held.owners[0].pid, pid);
            assert_eq!(held.owners[0].command, "tcp-holder");
            assert!(
                inspection
                    .ports
                    .iter()
                    .filter(|state| state.port != port)
                    .all(|state| state.available && state.owners.is_empty())
            );
            holder.stop()?;
            let free = crate::low_port::inspect_loopback_ports(&[80, 443])?;
            assert!(
                free.ports
                    .iter()
                    .all(|state| state.available && state.owners.is_empty())
            );
        }
        Ok(())
    }

    #[test]
    fn connection_authenticates_before_reading_a_request() -> anyhow::Result<()> {
        let (mut server, _client) = UnixStream::pair()?;
        let metadata = PrivilegedHelperMetadata {
            owner_uid: rustix::process::getuid().as_raw().saturating_add(1),
            helper_version: "1.0.0".to_string(),
            protocol_version: HELPER_PROTOCOL_VERSION,
        };

        let response = handle_connection(&mut server, &metadata);

        assert!(matches!(
            response,
            HelperConnectionResponse::Operational(HelperResponse {
                outcome: HelperOutcome::Error {
                    code: HelperErrorCode::AuthenticationFailed,
                    ..
                },
                ..
            })
        ));

        Ok(())
    }

    #[test]
    fn protocol_reader_returns_after_one_newline_delimited_message() -> anyhow::Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        reader.set_read_timeout(Some(Duration::from_secs(1)))?;
        let request = HelperRequest {
            protocol_version: HELPER_PROTOCOL_VERSION,
            operation: HelperOperation::DnsApply { port: 35_353 },
        };

        write_message(&mut writer, &request)?;
        let decoded: HelperRequest = read_message(BufReader::new(reader))?;

        assert_eq!(decoded.protocol_version, HELPER_PROTOCOL_VERSION);
        assert!(matches!(
            decoded.operation,
            HelperOperation::DnsApply { port: 35_353 }
        ));

        Ok(())
    }
}
