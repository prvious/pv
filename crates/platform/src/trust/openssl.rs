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
use crate::ca::{certificate_der_from_pem, certificate_pem, is_pv_ca_metadata};
use crate::command::run_system_command_output_with_timeout;
use crate::error::integration_error;
use crate::{LocalCaMetadata, PlatformError, Result};

pub const OPENSSL_CA_DIRECTORY: &str = "/etc/ssl/certs";

/// Checks whether OpenSSL can reach PV's CA in the hashed directory.
pub fn openssl_ca_is_installed(
    directory: &Utf8Path,
    certificate: &Utf8Path,
    fingerprint: &str,
) -> Result<bool> {
    let hash = openssl_ca_subject_hash(certificate)?;
    openssl_ca_is_installed_with_hash(directory, &hash, fingerprint)
}

/// Checks a previously computed subject hash for the same certificate fingerprint.
pub fn openssl_ca_is_installed_with_hash(
    directory: &Utf8Path,
    hash: &str,
    fingerprint: &str,
) -> Result<bool> {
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
    expected: &LocalCaMetadata,
    publication: Publication,
    keychain: &impl SystemCaTrust,
) -> Result<()> {
    let pem = state::fs::read_to_string(certificate)?;
    let der = certificate_der_from_pem(&pem).map_err(|_| PlatformError::X509)?;
    let metadata = LocalCaMetadata::from_certificate_der(&der)?;
    if &metadata != expected {
        return Err(PlatformError::SystemIntegration(
            "root-staged local CA changed before trust installation".to_owned(),
        ));
    }
    if !is_pv_ca_metadata(&metadata) {
        return Err(PlatformError::InvalidCaShape);
    }
    let fingerprint = metadata.fingerprint.as_str();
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
        Ok(()) => {}
        // Keychain removal can succeed even when OpenSSL cleanup fails. Retire those
        // roots before choosing a slot because OpenSSL stops at the first gap.
        Err(Errno::EXIST) => prune_openssl_ca_files(directory, Some(fingerprint))?,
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
        .write_all(certificate_pem(der).as_bytes())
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
) -> Result<()> {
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
pub fn remove_openssl_ca_files(directory: &Utf8Path) -> Result<()> {
    prune_openssl_ca_files(directory, None)
}

fn prune_openssl_ca_files(directory: &Utf8Path, keep: Option<&str>) -> Result<()> {
    let Some(descriptor) = open_ca_directory(directory)? else {
        return Ok(());
    };
    let metadata = fs::fstat(&descriptor).map_err(|error| path_error(directory, error))?;
    check_directory_owner(directory, &metadata)?;
    for (name, fingerprint) in pv_ca_entries(directory, &descriptor)? {
        if Some(fingerprint.as_str()) == keep {
            continue;
        }
        match fs::unlinkat(&descriptor, &name, fs::AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(path_error(directory, error)),
        }
    }
    Ok(())
}

/// Lists PV CA fingerprints in regular files, including entries after gaps in the hash chain.
pub fn openssl_ca_fingerprints(directory: &Utf8Path) -> Result<Vec<String>> {
    let Some(descriptor) = open_ca_directory(directory)? else {
        return Ok(Vec::new());
    };
    Ok(pv_ca_entries(directory, &descriptor)?
        .into_iter()
        .map(|(_, fingerprint)| fingerprint)
        .collect())
}

fn open_ca_directory(directory: &Utf8Path) -> Result<Option<OwnedFd>> {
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

fn pv_ca_entries(directory: &Utf8Path, descriptor: &OwnedFd) -> Result<Vec<(CString, String)>> {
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

fn find_slot(directory: &Utf8Path, hash: &str, fingerprint: &str) -> Result<Slot> {
    // OpenSSL stops at the first gap, so an otherwise matching entry after a gap is ineffective.
    for suffix in 0..=i32::MAX {
        let path = directory.join(format!("{hash}.{suffix}"));
        if !state::fs::path_entry_exists(&path)? {
            return Ok(Slot::Free(path));
        }
        if matches_fingerprint(&path, fingerprint)? {
            return Ok(Slot::Current);
        }
    }
    Err(integration_error("OpenSSL certificate suffixes exhausted"))
}

fn matches_fingerprint(path: &Utf8Path, fingerprint: &str) -> Result<bool> {
    // PV publishes a regular PEM file. Symlinks and other directories' formats belong to others.
    if !state::fs::path_is_file(path)? {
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

pub fn openssl_ca_subject_hash(certificate: &Utf8Path) -> Result<String> {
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

fn check_directory_owner(directory: &Utf8Path, metadata: &fs::Stat) -> Result<()> {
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
    use crate::{PlatformError, generate_local_ca};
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
        ) -> crate::Result<Option<CFArray<CFType>>> {
            Ok(self.settings.borrow().clone())
        }

        fn admin_certificates(&self) -> crate::Result<impl Iterator<Item = SecCertificate>> {
            Ok(self.certificate.borrow().clone().into_iter())
        }

        fn remove_admin_settings(&self, _certificate: &SecCertificate) -> crate::Result<()> {
            self.settings.take();
            Ok(())
        }

        fn delete_certificate(&self, _fingerprint: &str) -> crate::Result<()> {
            if self.settings.borrow().is_some() {
                return Err(PlatformError::Keychain(
                    "admin trust settings were not cleared before deleting the certificate"
                        .to_owned(),
                ));
            }
            self.certificate.take();
            Ok(())
        }

        fn apply(&self, certificate: &Utf8Path) -> crate::Result<()> {
            if self.settings.borrow().is_some() {
                return Err(PlatformError::Keychain(
                    "admin trust settings were not cleared before applying trust".to_owned(),
                ));
            }
            let pem = state::fs::read_to_string(certificate)?;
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
        // A single signing certificate that parses as a CA but has a different subject.
        let other_ca = ca.intermediate_pem;
        state::fs::write_sensitive_file(&certificate, &ca.certificate_pem)?;
        state::fs::ensure_user_dir(&directory)?;
        let hash = openssl_ca_subject_hash(&certificate)?;
        let foreign_path = directory.join(format!("{hash}.0"));
        state::fs::write_new_file(&foreign_path, &other_ca)?;
        // A previous attempt removed the old root from the keychain but left its OpenSSL files.
        let old = generate_local_ca()?;
        let installed = directory.join(format!("{hash}.1"));
        let after_gap = directory.join(format!("{hash}.3"));
        state::fs::write_new_file(&installed, &old.certificate_pem)?;
        state::fs::write_new_file(&after_gap, &old.certificate_pem)?;
        let fingerprint = &ca.metadata.fingerprint;
        let installed_for_ca = || openssl_ca_is_installed(&directory, &certificate, fingerprint);
        let keychain = FakeKeychain::default();
        let apply = |requested| {
            publish(
                &directory,
                &certificate,
                requested,
                Publication::Apply,
                &keychain,
            )
        };
        assert!(!installed_for_ca()?);
        assert!(matches!(
            apply(&old.metadata),
            Err(PlatformError::SystemIntegration(_))
        ));
        assert!(!keychain.applied.get());
        assert_eq!(state::fs::read_to_string(&installed)?, old.certificate_pem);

        apply(&ca.metadata)?;
        assert!(keychain.applied.get());
        assert!(!state::fs::path_entry_exists(&after_gap)?);
        apply(&ca.metadata)?;
        assert_eq!(
            super::certificate_der_from_pem(&state::fs::read_to_string(&installed)?)?,
            super::certificate_der_from_pem(&ca.certificate_pem)?
        );
        let metadata = super::fs::stat(installed.as_str())?;
        assert_eq!(metadata.st_mode & 0o777, 0o644);
        assert_eq!(metadata.st_uid, super::geteuid().as_raw());
        assert!(installed_for_ca()?);
        assert!(!state::fs::path_entry_exists(
            &directory.join(format!("{hash}.2"))
        )?);

        unpublish(&directory, fingerprint, &keychain)?;
        assert!(!state::fs::path_entry_exists(&installed)?);
        assert!(keychain.certificate.borrow().is_none());
        assert!(keychain.settings.borrow().is_none());
        assert_eq!(state::fs::read_to_string(&foreign_path)?, other_ca);
        apply(&ca.metadata)?;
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
    fn openssl_ca_publication_requires_current_keychain_trust() -> anyhow::Result<()> {
        let scratch = tempdir()?;
        let directory = scratch.path().join("certs");
        let certificate = scratch.path().join("pv.pem");
        let ca = generate_local_ca()?;
        let fingerprint = &ca.metadata.fingerprint;
        state::fs::write_sensitive_file(&certificate, &ca.certificate_pem)?;
        let publish_as = |operation, keychain: &FakeKeychain| {
            publish(&directory, &certificate, &ca.metadata, operation, keychain)
        };
        let installed = || openssl_ca_is_installed(&directory, &certificate, fingerprint);
        let restricted = || ssl_server_settings(Some("only-this.test"), false);
        let orphan = FakeKeychain {
            settings: RefCell::new(Some(restricted())),
            ..FakeKeychain::default()
        };
        let custom = FakeKeychain::with_settings(&ca.certificate_pem, restricted())?;
        for (operation, keychain) in [
            (Publication::Repair, &FakeKeychain::default()),
            (Publication::Repair, &orphan),
            (Publication::Repair, &custom),
            (Publication::Apply, &custom),
        ] {
            assert!(matches!(
                publish_as(operation, keychain),
                Err(PlatformError::PrivilegedHelperRejected { .. })
            ));
            assert!(!state::fs::path_entry_exists(&directory)?);
            assert!(!keychain.applied.get());
        }
        assert!(custom.settings.borrow().is_some());
        assert!(orphan.settings.borrow().is_some());

        // Only a foreground apply can replace orphaned settings.
        publish_as(Publication::Apply, &orphan)?;
        assert!(orphan.applied.get());
        assert_eq!(orphan.admin_certificates()?.count(), 1);
        assert_eq!(orphan.settings.borrow().as_ref().map(CFArray::len), Some(1));
        assert!(installed()?);
        unpublish(&directory, fingerprint, &orphan)?;
        fs_err::remove_dir(&directory)?;

        let path = directory.join(format!("{}.0", openssl_ca_subject_hash(&certificate)?));
        for explicit_default in [false, true] {
            let trusted = FakeKeychain::with_settings(
                &ca.certificate_pem,
                ssl_server_settings(None, explicit_default),
            )?;
            assert!(!installed()?);
            publish_as(Publication::Repair, &trusted)?;
            assert!(!trusted.applied.get());
            assert!(installed()?);
            state::fs::remove_file(&path)?;
        }
        Ok(())
    }
}
