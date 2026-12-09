use std::ffi::CString;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::NamedUtf8TempFile;
use rustix::fs::{self, CWD, Dir, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use rustix::process::geteuid;

use super::macos::{
    AdminTrustSettings, SystemCaTrust, admin_ca_settings, certificate_from_der,
    is_pv_ssl_server_trust, remove_ca_trust,
};
use crate::ca::{certificate_der_from_pem, is_pv_ca_metadata, pem_from_der};
use crate::command::run_system_command_output_with_timeout;
use crate::{LocalCaMetadata, PlatformError};

pub const OPENSSL_CA_DIRECTORY: &str = "/etc/ssl/certs";

/// Checks whether OpenSSL can reach PV's CA in the hashed directory.
pub fn openssl_ca_is_installed(
    directory: &Utf8Path,
    certificate: &Utf8Path,
    fingerprint: &str,
) -> Result<bool, PlatformError> {
    let hash = openssl_ca_subject_hash(certificate)?;
    openssl_ca_is_installed_with_hash(directory, &hash, fingerprint)
}

/// Checks a previously computed subject hash for the same certificate fingerprint.
pub fn openssl_ca_is_installed_with_hash(
    directory: &Utf8Path,
    hash: &str,
    fingerprint: &str,
) -> Result<bool, PlatformError> {
    Ok(matches!(
        find_slot(directory, hash, fingerprint)?,
        Slot::Current
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Publication {
    Apply,
    Repair,
}

pub(crate) fn publish(
    directory: &Utf8Path,
    certificate: &Utf8Path,
    fingerprint: &str,
    publication: Publication,
    keychain: &impl SystemCaTrust,
) -> Result<(), PlatformError> {
    let pem = state::fs::read_to_string(certificate).map_err(integration_error)?;
    let metadata = LocalCaMetadata::from_certificate_pem(&pem)?;
    if metadata.fingerprint != fingerprint || !is_pv_ca_metadata(&metadata) {
        return Err(PlatformError::InvalidCaShape);
    }
    let der = certificate_der_from_pem(&pem).map_err(integration_error)?;
    let keychain_certificate = certificate_from_der(&der)?;
    let mut settings = admin_ca_settings(keychain, &keychain_certificate)?;
    if publication == Publication::Apply && !matches!(settings, AdminTrustSettings::Present(_)) {
        if matches!(settings, AdminTrustSettings::Orphaned) {
            keychain.remove_admin_settings(&keychain_certificate)?;
        }
        keychain.apply(certificate)?;
        settings = admin_ca_settings(keychain, &keychain_certificate)?;
    }
    // Re-read trust inside the privileged helper. Its sequential dispatcher prevents an
    // untrust request from running between this check and publication.
    if !matches!(settings, AdminTrustSettings::Present(ref settings) if is_pv_ssl_server_trust(settings))
    {
        return Err(PlatformError::PrivilegedHelperRejected {
            message: "OpenSSL publication requires unrestricted SSL server trust for PV's local CA in the System keychain".to_owned(),
        });
    }
    let hash = openssl_ca_subject_hash(certificate)?;
    match fs::mkdirat(CWD, directory.as_str(), Mode::from_raw_mode(0o755)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(path_error(directory, error)),
    }
    let metadata = fs::lstat(directory.as_str()).map_err(|error| path_error(directory, error))?;
    check_directory_owner(directory, &metadata)?;
    let target = match find_slot(directory, &hash, fingerprint)? {
        Slot::Current => return Ok(()),
        Slot::Free(path) => path,
    };

    let mut staged =
        NamedUtf8TempFile::new_in(directory).map_err(|error| path_error(directory, error))?;
    // Publish only the public certificate, even if the source contained other PEM blocks.
    staged
        .write_all(pem_from_der("CERTIFICATE", &der).as_bytes())
        .map_err(|error| path_error(staged.path(), error))?;
    fs::fchmod(staged.as_file(), Mode::from_raw_mode(0o644))
        .map_err(|error| path_error(staged.path(), error))?;
    fs::renameat_with(
        CWD,
        staged.path().as_str(),
        CWD,
        target.as_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| path_error(&target, error))
}

pub(crate) fn unpublish(
    directory: &Utf8Path,
    fingerprint: &str,
    keychain: &impl SystemCaTrust,
) -> Result<(), PlatformError> {
    let openssl_result = remove_openssl_ca_files(directory);
    let keychain_result = remove_ca_trust(fingerprint, keychain);
    match (openssl_result, keychain_result) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(openssl_error), Err(keychain_error)) => Err(integration_error(format!(
            "{openssl_error}; System keychain removal also failed: {keychain_error}"
        ))),
    }
}

/// Removes regular PV CA certificates from an owner-controlled OpenSSL directory.
pub fn remove_openssl_ca_files(directory: &Utf8Path) -> Result<(), PlatformError> {
    let Some(descriptor) = open_ca_directory(directory)? else {
        return Ok(());
    };
    let metadata = fs::fstat(&descriptor).map_err(|error| path_error(directory, error))?;
    check_directory_owner(directory, &metadata)?;
    for (name, _) in pv_ca_entries(directory, &descriptor)? {
        match fs::unlinkat(&descriptor, &name, fs::AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(path_error(directory, error)),
        }
    }
    Ok(())
}

/// Lists PV CA fingerprints in regular files, including entries after gaps in the hash chain.
pub fn openssl_ca_fingerprints(directory: &Utf8Path) -> Result<Vec<String>, PlatformError> {
    let Some(descriptor) = open_ca_directory(directory)? else {
        return Ok(Vec::new());
    };
    Ok(pv_ca_entries(directory, &descriptor)?
        .into_iter()
        .map(|(_, fingerprint)| fingerprint)
        .collect())
}

fn open_ca_directory(directory: &Utf8Path) -> Result<Option<OwnedFd>, PlatformError> {
    match fs::open(
        directory.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(descriptor) => Ok(Some(descriptor)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(path_error(directory, error)),
    }
}

fn pv_ca_entries(
    directory: &Utf8Path,
    descriptor: &OwnedFd,
) -> Result<Vec<(CString, String)>, PlatformError> {
    let mut matches = Vec::new();
    let entries = Dir::read_from(descriptor).map_err(|error| path_error(directory, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| path_error(directory, error))?;
        if matches!(entry.file_type(), FileType::RegularFile | FileType::Unknown)
            && let Some(fingerprint) = pv_ca_fingerprint_at(descriptor, entry.file_name())
                .map_err(|error| path_error(directory, error))?
        {
            matches.push((entry.file_name().to_owned(), fingerprint));
        }
    }
    Ok(matches)
}

enum Slot {
    Current,
    Free(Utf8PathBuf),
}

fn find_slot(directory: &Utf8Path, hash: &str, fingerprint: &str) -> Result<Slot, PlatformError> {
    // OpenSSL stops at the first gap, so an otherwise matching entry after a gap is ineffective.
    for suffix in 0..=i32::MAX {
        let path = directory.join(format!("{hash}.{suffix}"));
        if !state::fs::path_entry_exists(&path).map_err(integration_error)? {
            return Ok(Slot::Free(path));
        }
        if matches_fingerprint(&path, fingerprint)? {
            return Ok(Slot::Current);
        }
    }
    Err(integration_error("OpenSSL certificate suffixes exhausted"))
}

fn matches_fingerprint(path: &Utf8Path, fingerprint: &str) -> Result<bool, PlatformError> {
    // PV publishes a regular PEM file. Symlinks and other directories' formats belong to others.
    if !state::fs::path_is_file(path).map_err(integration_error)? {
        return Ok(false);
    }
    Ok(pv_ca_fingerprint_at(CWD, path.as_str())
        .map_err(|error| path_error(path, error))?
        .is_some_and(|actual| actual == fingerprint))
}

#[expect(
    clippy::disallowed_types,
    reason = "read the regular file verified through the no-follow descriptor"
)]
fn pv_ca_fingerprint_at(
    directory: impl AsFd,
    name: impl rustix::path::Arg,
) -> io::Result<Option<String>> {
    let descriptor = match fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(Errno::NOENT | Errno::LOOP | Errno::ACCESS | Errno::PERM) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(fs::fstat(&descriptor)?.st_mode) != FileType::RegularFile {
        return Ok(None);
    }

    let mut pem = String::new();
    match std::fs::File::from(descriptor).read_to_string(&mut pem) {
        Ok(_) => Ok(LocalCaMetadata::from_certificate_pem(&pem)
            .ok()
            .filter(is_pv_ca_metadata)
            .map(|metadata| metadata.fingerprint)),
        Err(error) if error.kind() == ErrorKind::InvalidData => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn openssl_ca_subject_hash(certificate: &Utf8Path) -> Result<String, PlatformError> {
    let output = run_system_command_output_with_timeout(
        "/usr/bin/openssl",
        &[
            "x509",
            "-in",
            certificate.as_str(),
            "-noout",
            "-subject_hash",
        ],
        Duration::from_secs(2),
        None,
    )?;
    let hash = output.trim();
    if !valid_hash(hash) {
        return Err(path_error(certificate, "invalid OpenSSL subject hash"));
    }
    Ok(hash.to_owned())
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 8
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn check_directory_owner(directory: &Utf8Path, metadata: &fs::Stat) -> Result<(), PlatformError> {
    if FileType::from_raw_mode(metadata.st_mode) != FileType::Directory
        || metadata.st_uid != geteuid().as_raw()
        || metadata.st_mode & 0o022 != 0
    {
        return Err(path_error(
            directory,
            "expected a directory writable only by its owner",
        ));
    }
    Ok(())
}

fn path_error(path: &Utf8Path, error: impl std::fmt::Display) -> PlatformError {
    integration_error(format!("{path}: {error}"))
}

fn integration_error(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::SystemIntegration(error.to_string())
}

#[cfg(test)]
mod tests {
    use camino_tempfile::tempdir;

    use std::cell::{Cell, RefCell};

    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use security_framework::certificate::SecCertificate;
    use security_framework::policy::SecPolicy;
    use security_framework::secure_transport::SslProtocolSide;
    use security_framework_sys::trust_settings::kSecTrustSettingsResultTrustRoot as TRUST_ROOT;

    use super::{
        Publication, openssl_ca_is_installed, openssl_ca_subject_hash, publish, unpublish,
    };
    use crate::trust::macos::{SystemCaTrust, certificate_from_der};
    use crate::{PlatformError, generate_local_ca, generate_project_certificate};
    use camino::Utf8Path;

    #[derive(Default)]
    struct FakeKeychain {
        certificate: RefCell<Option<SecCertificate>>,
        settings: RefCell<Option<CFArray<CFType>>>,
        applied: Cell<bool>,
    }

    impl FakeKeychain {
        fn with_settings(pem: &str, settings: CFArray<CFType>) -> anyhow::Result<Self> {
            Ok(Self {
                certificate: RefCell::new(Some(certificate_from_der(
                    &super::certificate_der_from_pem(pem)?,
                )?)),
                settings: RefCell::new(Some(settings)),
                ..Self::default()
            })
        }
    }

    impl SystemCaTrust for FakeKeychain {
        fn admin_settings(
            &self,
            _certificate: &SecCertificate,
        ) -> Result<Option<CFArray<CFType>>, PlatformError> {
            Ok(self.settings.borrow().clone())
        }

        fn admin_certificates(
            &self,
        ) -> Result<impl Iterator<Item = SecCertificate>, PlatformError> {
            Ok(self.certificate.borrow().clone().into_iter())
        }

        fn remove_admin_settings(
            &self,
            _certificate: &SecCertificate,
        ) -> Result<(), PlatformError> {
            self.settings.take();
            Ok(())
        }

        fn delete_certificate(&self, _fingerprint: &str) -> Result<(), PlatformError> {
            if self.settings.borrow().is_some() {
                return Err(PlatformError::Keychain(
                    "admin trust settings were not cleared before deleting the certificate"
                        .to_owned(),
                ));
            }
            self.certificate.take();
            Ok(())
        }

        fn apply(&self, certificate: &Utf8Path) -> Result<(), PlatformError> {
            if self.settings.borrow().is_some() {
                return Err(PlatformError::Keychain(
                    "admin trust settings were not cleared before applying trust".to_owned(),
                ));
            }
            let pem = state::fs::read_to_string(certificate).map_err(super::integration_error)?;
            let der = super::certificate_der_from_pem(&pem).map_err(super::integration_error)?;
            self.certificate.replace(Some(certificate_from_der(&der)?));
            self.settings
                .replace(Some(ssl_server_settings(None, false)));
            self.applied.set(true);
            Ok(())
        }
    }

    fn ssl_server_settings(
        hostname_constraint: Option<&str>,
        explicit_default: bool,
    ) -> CFArray<CFType> {
        let mut pairs = vec![
            (
                CFString::from_static_string("kSecTrustSettingsPolicy"),
                SecPolicy::create_ssl(SslProtocolSide::SERVER, None).into_CFType(),
            ),
            (
                CFString::from_static_string("kSecTrustSettingsPolicyName"),
                CFString::from_static_string("sslServer").into_CFType(),
            ),
        ];
        if let Some(hostname) = hostname_constraint {
            pairs.push((
                CFString::from_static_string("kSecTrustSettingsPolicyString"),
                CFString::new(hostname).into_CFType(),
            ));
        }
        if explicit_default {
            pairs.push((
                CFString::from_static_string("kSecTrustSettingsResult"),
                CFNumber::from(i64::from(TRUST_ROOT)).into_CFType(),
            ));
        }
        CFArray::from_CFTypes(&[CFDictionary::from_CFType_pairs(&pairs).into_CFType()])
    }

    #[test]
    fn openssl_ca_trust_and_untrust_preserve_a_colliding_certificate() -> anyhow::Result<()> {
        let scratch = tempdir()?;
        let directory = scratch.path().join("certs");
        let certificate = scratch.path().join("pv.pem");
        let ca = generate_local_ca()?;
        let foreign =
            generate_project_certificate("foreign.test", &ca.certificate_pem, &ca.private_key_pem)?;
        state::fs::write_sensitive_file(&certificate, &ca.certificate_pem)?;
        state::fs::ensure_user_dir(&directory)?;
        let hash = openssl_ca_subject_hash(&certificate)?;
        let foreign_path = directory.join(format!("{hash}.0"));
        state::fs::write_new_file(&foreign_path, &foreign.certificate_pem)?;
        let fingerprint = &ca.metadata.fingerprint;
        assert!(!openssl_ca_is_installed(
            &directory,
            &certificate,
            fingerprint
        )?);
        let keychain = FakeKeychain::default();
        assert!(
            publish(
                &directory,
                &certificate,
                &generate_local_ca()?.metadata.fingerprint,
                Publication::Apply,
                &keychain,
            )
            .is_err()
        );

        publish(
            &directory,
            &certificate,
            fingerprint,
            Publication::Apply,
            &keychain,
        )?;
        assert!(keychain.applied.get());
        publish(
            &directory,
            &certificate,
            fingerprint,
            Publication::Apply,
            &keychain,
        )?;
        let installed = directory.join(format!("{hash}.1"));
        assert_eq!(
            super::certificate_der_from_pem(&state::fs::read_to_string(&installed)?)?,
            super::certificate_der_from_pem(&ca.certificate_pem)?
        );
        let metadata = super::fs::stat(installed.as_str())?;
        assert_eq!(metadata.st_mode & 0o777, 0o644);
        assert_eq!(metadata.st_uid, super::geteuid().as_raw());
        assert!(openssl_ca_is_installed(
            &directory,
            &certificate,
            fingerprint
        )?);
        assert!(!state::fs::path_entry_exists(
            &directory.join(format!("{hash}.2"))
        )?);

        unpublish(&directory, fingerprint, &keychain)?;
        assert!(!state::fs::path_entry_exists(&installed)?);
        assert!(keychain.certificate.borrow().is_none());
        assert!(keychain.settings.borrow().is_none());
        assert_eq!(
            state::fs::read_to_string(&foreign_path)?,
            foreign.certificate_pem
        );
        publish(
            &directory,
            &certificate,
            fingerprint,
            Publication::Apply,
            &keychain,
        )?;
        assert_eq!(keychain.admin_certificates()?.count(), 1);
        assert_eq!(
            keychain.settings.borrow().as_ref().map(CFArray::len),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn openssl_ca_untrust_removes_keychain_trust_when_openssl_cleanup_fails() -> anyhow::Result<()>
    {
        let scratch = tempdir()?;
        let directory = scratch.path().join("certs");
        state::fs::symlink_file(scratch.path(), &directory)?;
        let ca = generate_local_ca()?;
        let keychain =
            FakeKeychain::with_settings(&ca.certificate_pem, ssl_server_settings(None, false))?;

        assert!(matches!(
            unpublish(&directory, &ca.metadata.fingerprint, &keychain),
            Err(PlatformError::SystemIntegration(message))
                if message.starts_with(&format!("{directory}: "))
        ));
        assert!(keychain.settings.borrow().is_none());
        assert!(keychain.certificate.borrow().is_none());
        Ok(())
    }

    #[test]
    fn openssl_ca_apply_recovers_orphaned_admin_settings() -> anyhow::Result<()> {
        let scratch = tempdir()?;
        let directory = scratch.path().join("certs");
        let certificate = scratch.path().join("pv.pem");
        let ca = generate_local_ca()?;
        state::fs::write_sensitive_file(&certificate, &ca.certificate_pem)?;
        let keychain = FakeKeychain {
            settings: RefCell::new(Some(ssl_server_settings(Some("only-this.test"), false))),
            ..FakeKeychain::default()
        };

        assert!(matches!(
            publish(
                &directory,
                &certificate,
                &ca.metadata.fingerprint,
                Publication::Repair,
                &keychain,
            ),
            Err(PlatformError::PrivilegedHelperRejected { .. })
        ));
        assert!(keychain.settings.borrow().is_some());
        publish(
            &directory,
            &certificate,
            &ca.metadata.fingerprint,
            Publication::Apply,
            &keychain,
        )?;
        assert!(keychain.applied.get());
        assert_eq!(keychain.admin_certificates()?.count(), 1);
        assert_eq!(
            keychain.settings.borrow().as_ref().map(CFArray::len),
            Some(1)
        );
        assert!(openssl_ca_is_installed(
            &directory,
            &certificate,
            &ca.metadata.fingerprint,
        )?);
        Ok(())
    }

    #[test]
    fn openssl_ca_repair_requires_current_keychain_trust() -> anyhow::Result<()> {
        let scratch = tempdir()?;
        let directory = scratch.path().join("certs");
        let certificate = scratch.path().join("pv.pem");
        let ca = generate_local_ca()?;
        let fingerprint = &ca.metadata.fingerprint;
        state::fs::write_sensitive_file(&certificate, &ca.certificate_pem)?;
        assert!(matches!(
            publish(
                &directory,
                &certificate,
                fingerprint,
                Publication::Repair,
                &FakeKeychain::default(),
            ),
            Err(PlatformError::PrivilegedHelperRejected { .. })
        ));
        assert!(!state::fs::path_entry_exists(&directory)?);

        let installed = directory.join(format!("{}.0", openssl_ca_subject_hash(&certificate)?));
        for explicit_default in [false, true] {
            let trusted = FakeKeychain::with_settings(
                &ca.certificate_pem,
                ssl_server_settings(None, explicit_default),
            )?;
            assert!(!openssl_ca_is_installed(
                &directory,
                &certificate,
                fingerprint
            )?);
            publish(
                &directory,
                &certificate,
                fingerprint,
                Publication::Repair,
                &trusted,
            )?;
            assert!(openssl_ca_is_installed(
                &directory,
                &certificate,
                fingerprint
            )?);
            state::fs::remove_file(&installed)?;
        }
        Ok(())
    }

    #[test]
    fn openssl_ca_apply_refuses_hostname_restricted_keychain_trust() -> anyhow::Result<()> {
        assert_hostname_restriction_blocks(Publication::Apply)
    }

    #[test]
    fn openssl_ca_repair_refuses_hostname_restricted_keychain_trust() -> anyhow::Result<()> {
        assert_hostname_restriction_blocks(Publication::Repair)
    }

    fn assert_hostname_restriction_blocks(publication: Publication) -> anyhow::Result<()> {
        let scratch = tempdir()?;
        let directory = scratch.path().join("certs");
        let certificate = scratch.path().join("pv.pem");
        let ca = generate_local_ca()?;
        state::fs::write_sensitive_file(&certificate, &ca.certificate_pem)?;
        let keychain = FakeKeychain::with_settings(
            &ca.certificate_pem,
            ssl_server_settings(Some("only-this.test"), false),
        )?;
        assert!(matches!(
            publish(
                &directory,
                &certificate,
                &ca.metadata.fingerprint,
                publication,
                &keychain
            ),
            Err(PlatformError::PrivilegedHelperRejected { .. })
        ));
        assert!(!state::fs::path_entry_exists(&directory)?);
        assert!(!keychain.applied.get());
        Ok(())
    }
}
