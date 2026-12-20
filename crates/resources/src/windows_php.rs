//! Defaults shared by the native CLI and FrankenPHP. User conf.d runs last.
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use schannel::RawPointer;
use schannel::cert_context::CertContext;
use schannel::cert_store::CertStore;
use sha2::{Digest, Sha256};
use state::{PvPaths, StateError, fs};
use windows_sys::Win32::Security::Cryptography::{
    CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_SYSTEM_W, CERT_STORE_READONLY_FLAG,
    CERT_SYSTEM_STORE_LOCAL_MACHINE, CertOpenStore,
};
use windows_sys::w;

use crate::PhpTrackDefaults;

// exif imports mbstring. The other modules are independent.
const EXTENSIONS: &[&str] = &[
    "mbstring",
    "exif",
    "curl",
    "fileinfo",
    "ftp",
    "gd",
    "intl",
    "mysqli",
    "openssl",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "sockets",
    "sodium",
    "sqlite3",
    "zip",
];

pub(super) fn directive(key: &str, path: &Utf8Path) -> String {
    let value = path.as_str().replace('\\', "/").replace('$', "\\$");
    format!("{key}=\"{value}\"\n")
}

fn update(path: &Utf8Path, value: &str) -> state::Result<()> {
    if fs::read_optional_to_string(path)?.as_deref() != Some(value) {
        fs::write_sensitive_file(path, value)?;
    }
    Ok(())
}

fn machine_store(disallowed: bool) -> io::Result<CertStore> {
    let name = if disallowed {
        w!("Disallowed")
    } else {
        w!("ROOT")
    };
    // SAFETY: The system provider reads a static NUL-terminated UTF-16
    // store name. Only open existing stores and request read access.
    let handle = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE
                | CERT_STORE_OPEN_EXISTING_FLAG
                | CERT_STORE_READONLY_FLAG,
            name.cast(),
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Transfer sole ownership of the new HCERTSTORE to Schannel.
    Ok(unsafe { CertStore::from_ptr(handle) })
}

fn trusted_root(pem: &str) -> io::Result<Option<String>> {
    let root = CertContext::from_pem(pem)?;
    let contains = |store| -> io::Result<bool> {
        Ok(machine_store(store)?
            .certs()
            .any(|certificate| certificate.to_der() == root.to_der()))
    };
    if contains(false)? && !contains(true)? {
        // Serialize just the certificate checked against the machine store.
        return root.to_pem().map(Some);
    }
    Ok(None)
}

pub fn ca_bundle(paths: &PvPaths) -> Utf8PathBuf {
    paths.config().join("php/cacert.pem")
}

/// Keep the file name stable so active workers see trust removal on new connections.
pub fn refresh_ca_bundle(paths: &PvPaths) -> state::Result<()> {
    let Some(mut roots) = fs::read_optional_to_string(&paths.config().join("php/public.pem"))?
    else {
        return Ok(());
    };
    if let Some(pem) = fs::read_optional_to_string(&paths.ca_certificate())?
        && let Some(local) = trusted_root(&pem).map_err(|source| StateError::Filesystem {
            path: paths.ca_certificate(),
            source,
        })?
    {
        roots.push('\n');
        roots.push_str(&local);
    }
    update(&ca_bundle(paths), &roots)
}

pub(super) fn prepare(
    paths: &PvPaths,
    defaults: &PhpTrackDefaults,
    artifact: &Utf8Path,
) -> state::Result<String> {
    let binary = artifact.join("bin");
    let public = fs::read_to_string(&binary.join("cacert.pem"))?;
    update(&paths.config().join("php/public.pem"), &public)?;
    refresh_ca_bundle(paths)?;
    let mut ini = String::new();
    let ext = binary.join("ext");
    // OPcache is built in from PHP 8.5.
    let opcache = ext.join("php_opcache.dll");
    if fs::path_entry_exists(&opcache)? {
        ini.push_str(&directive("zend_extension", &opcache));
    }
    for name in EXTENSIONS {
        ini.push_str(&directive(
            "extension",
            &ext.join(format!("php_{name}.dll")),
        ));
    }
    let settings = fs::read_optional_to_string(&defaults.php_ini)?.unwrap_or_default();
    if !settings.lines().any(|line| {
        line.split_once('=')
            .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("curl.cainfo"))
    }) {
        ini.push_str(&directive("curl.cainfo", &ca_bundle(paths)));
    }
    let digest = format!("{:x}", Sha256::digest(ini.as_bytes()));
    let directory = paths.config().join("php/windows").join(digest);
    update(&directory.join("00-pv.ini"), &ini)?;
    Ok(format!("{directory};{}", defaults.conf_dir))
}
