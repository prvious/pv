use platform::SystemTrustInspector;
use state::{PvPaths, StateError};

#[cfg(target_os = "macos")]
use std::io;

#[cfg(target_os = "macos")]
use camino::{Utf8Path, Utf8PathBuf};
#[cfg(target_os = "macos")]
use pem::{EncodeConfig, LineEnding, Pem, encode_config};
#[cfg(target_os = "macos")]
use platform::{LocalCaMetadata, TrustDomainState, inspect_system_ca_trust};
#[cfg(target_os = "macos")]
use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use state::fs;
#[cfg(target_os = "macos")]
use webpki_root_certs::TLS_SERVER_ROOT_CERTS;

pub const INSPECTION_FAILURE_ADVICE: &str = "PHP will not trust .test certificates until trust can be inspected. Run `pv ca:trust` or `pv daemon:restart` to try again.";

#[derive(Default)]
pub struct RefreshOutcome {
    pub changed: bool,
    pub inspection_error: Option<String>,
}

/// Refreshes the generated PHP trust configuration using the host's PV CA trust state.
/// Reports bundle changes and any error inspecting trust. System bundle hosts do no work.
#[cfg(target_os = "macos")]
pub fn refresh(
    paths: &PvPaths,
    inspector: &impl SystemTrustInspector,
) -> Result<RefreshOutcome, StateError> {
    let directory = paths.config().join("php-trust");
    let lock_path = directory.join("write.lock");
    let lock = fs::open_append_file(&lock_path)?;
    lock.lock().map_err(|source| StateError::Filesystem {
        path: lock_path,
        source,
    })?;

    let mut roots: Vec<&[u8]> = TLS_SERVER_ROOT_CERTS.iter().map(AsRef::as_ref).collect();
    roots.sort_unstable();
    let encoding = EncodeConfig::new().set_line_ending(LineEnding::LF);
    let mut bundle = roots
        .into_iter()
        .map(|der| encode_config(&Pem::new("CERTIFICATE", der), encoding))
        .collect::<String>();
    let mut inspection_error = None;
    if let Some(certificate) = read_optional(&paths.ca_certificate())?
        && let Some(private_key) = read_optional(&paths.ca_private_key())?
        && let Ok((metadata, certificate_der)) =
            LocalCaMetadata::from_pem_pair_with_der(&certificate, &private_key)
    {
        match inspect_system_ca_trust(Some(&metadata), inspector) {
            TrustDomainState::Current { .. } => bundle.push_str(&encode_config(
                &Pem::new("CERTIFICATE", certificate_der),
                encoding,
            )),
            TrustDomainState::Unreadable { message } => inspection_error = Some(message),
            _ => {}
        }
    }

    let digest = format!("{:x}", Sha256::digest(bundle.as_bytes()));
    let bundle_path = directory.join("ca-bundle.pem");
    let ini_path = directory.join(&digest).join("conf.d/60-pv-trust.ini");
    let ini_path_value = bundle_path
        .as_str()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$");
    let ini =
        format!("openssl.cafile = ${{openssl.cafile:-${{curl.cainfo:-\"{ini_path_value}\"}}}}\n");
    // Keep the bundle path valid for every generated ini, including the previous generation.
    let bundle_changed = write_if_changed(&bundle_path, &bundle)?;
    write_if_changed(&ini_path, &ini)?;
    let active_changed = write_if_changed(&directory.join("active"), &digest)?;
    Ok(RefreshOutcome {
        changed: bundle_changed || active_changed,
        inspection_error,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn refresh(
    _paths: &PvPaths,
    _inspector: &impl SystemTrustInspector,
) -> Result<RefreshOutcome, StateError> {
    Ok(RefreshOutcome::default())
}

#[cfg(target_os = "macos")]
pub(crate) fn scan_dir(paths: &PvPaths) -> Result<Option<Utf8PathBuf>, StateError> {
    let directory = paths.config().join("php-trust");
    let active_path = directory.join("active");
    let Some(digest) = read_optional(&active_path)? else {
        return Ok(None);
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(StateError::Filesystem {
            path: active_path,
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PHP trust bundle digest",
            ),
        });
    }

    Ok(Some(directory.join(digest).join("conf.d")))
}

#[cfg(target_os = "macos")]
fn write_if_changed(path: &Utf8Path, content: &str) -> Result<bool, StateError> {
    if read_optional(path)?.as_deref() == Some(content) {
        return Ok(false);
    }
    fs::write_sensitive_file(path, content)?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn read_optional(path: &Utf8Path) -> Result<Option<String>, StateError> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(StateError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
