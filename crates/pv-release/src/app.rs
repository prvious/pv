use crate::files::{digest_and_size, json_files, read_to_string, write};
use crate::validation::{relative_path_is_valid, validate_commit, validate_https_url};
use camino::{Utf8Path, Utf8PathBuf};
use self_update::{
    AppUpdateManifest, AppUpdateManifestError, AppUpdatePlatform, AppUpdatePublishedAt,
    AppUpdateVersion, Sha256Digest,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const SUPPORTED_SCHEMA_VERSION: u64 = 2;
const STABLE_CHANNEL: &str = "stable";
const APP_INSTALLER_TEMPLATE: &str = r##"#!/usr/bin/env bash
set -euo pipefail

PV_VERSION=@@PV_VERSION@@
HELPER_VERSION=@@HELPER_VERSION@@
HELPER_PROTOCOL_VERSION=@@HELPER_PROTOCOL_VERSION@@
ARM64_URL=@@ARM64_URL@@
ARM64_SHA256=@@ARM64_SHA256@@
ARM64_SIZE=@@ARM64_SIZE@@
ARM64_HELPER_URL=@@ARM64_HELPER_URL@@
ARM64_HELPER_SHA256=@@ARM64_HELPER_SHA256@@
ARM64_HELPER_SIZE=@@ARM64_HELPER_SIZE@@
AMD64_URL=@@AMD64_URL@@
AMD64_SHA256=@@AMD64_SHA256@@
AMD64_SIZE=@@AMD64_SIZE@@
AMD64_HELPER_URL=@@AMD64_HELPER_URL@@
AMD64_HELPER_SHA256=@@AMD64_HELPER_SHA256@@
AMD64_HELPER_SIZE=@@AMD64_HELPER_SIZE@@
LINUX_ARM64_URL=@@LINUX_ARM64_URL@@
LINUX_ARM64_SHA256=@@LINUX_ARM64_SHA256@@
LINUX_ARM64_SIZE=@@LINUX_ARM64_SIZE@@
LINUX_ARM64_HELPER_URL=@@LINUX_ARM64_HELPER_URL@@
LINUX_ARM64_HELPER_SHA256=@@LINUX_ARM64_HELPER_SHA256@@
LINUX_ARM64_HELPER_SIZE=@@LINUX_ARM64_HELPER_SIZE@@
LINUX_AMD64_URL=@@LINUX_AMD64_URL@@
LINUX_AMD64_SHA256=@@LINUX_AMD64_SHA256@@
LINUX_AMD64_SIZE=@@LINUX_AMD64_SIZE@@
LINUX_AMD64_HELPER_URL=@@LINUX_AMD64_HELPER_URL@@
LINUX_AMD64_HELPER_SHA256=@@LINUX_AMD64_HELPER_SHA256@@
LINUX_AMD64_HELPER_SIZE=@@LINUX_AMD64_HELPER_SIZE@@

YES=0
NON_INTERACTIVE=0
NO_SETUP=0
NO_PATH=0
PV_HOME="${HOME}/.pv"
PV_BIN_DIR="${PV_HOME}/bin"
PV_RELEASE_DIR="${HOME}/.pv/bin/releases/${PV_VERSION}"
PV_RELEASE_BIN="${PV_RELEASE_DIR}/pv"
PV_RELEASE_HELPER="${PV_RELEASE_DIR}/pv-helper"
PV_RELEASE_HELPER_METADATA="${PV_RELEASE_DIR}/pv-helper.json"
PV_ACTIVE_BIN="${PV_BIN_DIR}/pv"
TMP_DIR=

usage() {
  cat <<'USAGE'
PV installer

Usage: install.sh [OPTIONS]

Options:
  --yes              Accept PV installer confirmations
  --non-interactive  Disable prompts and fail when interactive input is required
  --no-setup         Install pv and pv-helper without running pv setup
  --no-path          Skip shell profile PATH integration
  --help             Show this help
USAGE
}

info() {
  printf 'pv installer: %s\n' "$*" >&2
}

warn() {
  printf 'pv installer: %s\n' "$*" >&2
}

die() {
  printf 'pv installer: %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [ -n "${TMP_DIR}" ]; then
    rm -rf "${TMP_DIR}"
  fi
}

trap cleanup EXIT

while [ "$#" -gt 0 ]; do
  case "$1" in
    --yes)
      YES=1
      ;;
    --non-interactive)
      NON_INTERACTIVE=1
      ;;
    --no-setup)
      NO_SETUP=1
      ;;
    --no-path)
      NO_PATH=1
      ;;
    --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      die "unknown option: $1"
      ;;
  esac
  shift
done

is_rosetta() {
  [ "$(sysctl -in sysctl.proc_translated 2>/dev/null || true)" = "1" ]
}

select_asset() {
  local os machine platform libc

  os="$(uname -s)"
  machine="$(uname -m)"
  case "${os}" in
    Darwin)
      case "${machine}" in
        arm64|aarch64) platform="darwin-arm64" ;;
        x86_64|amd64)
          if is_rosetta; then
            platform="darwin-arm64"
          else
            platform="darwin-amd64"
          fi
          ;;
        *) die "unsupported macOS architecture: ${machine}" ;;
      esac
      ;;
    Linux)
      case "${machine}" in
        aarch64|arm64) platform="linux-arm64" ;;
        x86_64) platform="linux-amd64" ;;
        *) die "unsupported Linux architecture: ${machine}" ;;
      esac
      if ! libc="$(getconf GNU_LIBC_VERSION 2>/dev/null)" || \
         [[ ! "$libc" =~ ^glibc\ ([0-9]+)\.([0-9]+)(\.[0-9]+)*$ ]]; then
        die "PV needs a glibc-based Linux distribution"
      fi
      if (( 10#${BASH_REMATCH[1]} < 2 || (10#${BASH_REMATCH[1]} == 2 && 10#${BASH_REMATCH[2]} < 35) )); then
        die "PV needs glibc 2.35 or newer; found ${libc}"
      fi
      [ -d /run/systemd/system ] || die "PV needs systemd running"
      ;;
    *)
      die "macOS or Linux is required; found ${os}"
      ;;
  esac

  case "${platform}" in
    darwin-arm64)
      ASSET_URL="${ARM64_URL}"
      EXPECTED_SHA256="${ARM64_SHA256}"
      EXPECTED_SIZE="${ARM64_SIZE}"
      HELPER_URL="${ARM64_HELPER_URL}"
      HELPER_SHA256="${ARM64_HELPER_SHA256}"
      HELPER_SIZE="${ARM64_HELPER_SIZE}"
      ;;
    darwin-amd64)
      ASSET_URL="${AMD64_URL}"
      EXPECTED_SHA256="${AMD64_SHA256}"
      EXPECTED_SIZE="${AMD64_SIZE}"
      HELPER_URL="${AMD64_HELPER_URL}"
      HELPER_SHA256="${AMD64_HELPER_SHA256}"
      HELPER_SIZE="${AMD64_HELPER_SIZE}"
      ;;
    linux-arm64)
      ASSET_URL="${LINUX_ARM64_URL}"
      EXPECTED_SHA256="${LINUX_ARM64_SHA256}"
      EXPECTED_SIZE="${LINUX_ARM64_SIZE}"
      HELPER_URL="${LINUX_ARM64_HELPER_URL}"
      HELPER_SHA256="${LINUX_ARM64_HELPER_SHA256}"
      HELPER_SIZE="${LINUX_ARM64_HELPER_SIZE}"
      ;;
    linux-amd64)
      ASSET_URL="${LINUX_AMD64_URL}"
      EXPECTED_SHA256="${LINUX_AMD64_SHA256}"
      EXPECTED_SIZE="${LINUX_AMD64_SIZE}"
      HELPER_URL="${LINUX_AMD64_HELPER_URL}"
      HELPER_SHA256="${LINUX_AMD64_HELPER_SHA256}"
      HELPER_SIZE="${LINUX_AMD64_HELPER_SIZE}"
      ;;
    *)
      die "unsupported PV installer platform: ${platform}"
      ;;
  esac

  if [ -z "${ASSET_URL}" ] || [ -z "${EXPECTED_SHA256}" ] || [ -z "${EXPECTED_SIZE}" ] || \
     [ -z "${HELPER_URL}" ] || [ -z "${HELPER_SHA256}" ] || [ -z "${HELPER_SIZE}" ]; then
    die "PV installer asset is unavailable for ${platform}"
  fi
}

sha256_file() {
  local path

  path="$1"
  if [ "$(uname -s)" = Linux ]; then
    command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required for checksum verification"
    sha256sum "${path}" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${path}" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${path}" | awk '{print $1}'
  else
    die "neither shasum nor sha256sum is available for checksum verification"
  fi
}

verify_download() {
  local path expected_size expected_sha256 actual_size actual_sha256

  path="$1"
  expected_size="$2"
  expected_sha256="$3"
  actual_size="$(wc -c < "${path}" | tr -d '[:space:]')"
  if [ "${actual_size}" != "${expected_size}" ]; then
    rm -f "${path}"
    die "download size mismatch: expected ${expected_size} bytes, got ${actual_size}"
  fi

  actual_sha256="$(sha256_file "${path}")"
  if [ "${actual_sha256}" != "${expected_sha256}" ]; then
    rm -f "${path}"
    die "download checksum mismatch: expected ${expected_sha256}, got ${actual_sha256}"
  fi
}

download_assets() {
  local app_download helper_download

  TMP_DIR="${PV_HOME}/tmp/installer.$$"
  mkdir -p "${TMP_DIR}"
  app_download="${TMP_DIR}/pv"
  helper_download="${TMP_DIR}/pv-helper"

  curl --fail --location --silent --show-error \
    --connect-timeout 15 \
    --max-time 300 \
    --retry 3 \
    --retry-delay 2 \
    --retry-connrefused \
    --output "${app_download}" "${ASSET_URL}" || {
    rm -f "${app_download}"
    die "failed to download ${ASSET_URL}"
  }

  verify_download "${app_download}" "${EXPECTED_SIZE}" "${EXPECTED_SHA256}"

  curl --fail --location --silent --show-error \
    --connect-timeout 15 \
    --max-time 300 \
    --retry 3 \
    --retry-delay 2 \
    --retry-connrefused \
    --output "${helper_download}" "${HELPER_URL}" || {
    rm -f "${helper_download}"
    die "failed to download ${HELPER_URL}"
  }

  verify_download "${helper_download}" "${HELPER_SIZE}" "${HELPER_SHA256}"
  install_binaries "${app_download}" "${helper_download}"
}

install_binaries() {
  local app_download helper_download release_tmp helper_tmp helper_metadata_tmp link_tmp

  app_download="$1"
  helper_download="$2"
  mkdir -p "${PV_RELEASE_DIR}" "${PV_BIN_DIR}"
  chmod 755 "${app_download}" "${helper_download}"

  release_tmp="${PV_RELEASE_BIN}.tmp.$$"
  helper_tmp="${PV_RELEASE_HELPER}.tmp.$$"
  mv "${app_download}" "${release_tmp}"
  mv "${helper_download}" "${helper_tmp}"
  mv -f "${release_tmp}" "${PV_RELEASE_BIN}"
  mv -f "${helper_tmp}" "${PV_RELEASE_HELPER}"

  helper_metadata_tmp="${PV_RELEASE_HELPER_METADATA}.tmp.$$"
  printf '{\n  "version": "%s",\n  "protocol_version": %s,\n  "sha256": "%s"\n}\n' \
    "$HELPER_VERSION" "$HELPER_PROTOCOL_VERSION" "$HELPER_SHA256" \
    > "${helper_metadata_tmp}"
  chmod 600 "${helper_metadata_tmp}"
  mv -f "${helper_metadata_tmp}" "${PV_RELEASE_HELPER_METADATA}"

  link_tmp="${PV_ACTIVE_BIN}.tmp.$$"
  rm -f "${link_tmp}"
  ln -s "releases/${PV_VERSION}/pv" "${link_tmp}"
  mv -f "${link_tmp}" "${PV_ACTIVE_BIN}"
}

confirm_installation() {
  local reply

  if [ "${NO_SETUP}" -eq 1 ] || [ "${YES}" -eq 1 ] || [ "${NON_INTERACTIVE}" -eq 1 ]; then
    return 0
  fi

  if ! : 2>/dev/null </dev/tty >/dev/tty; then
    die "setup confirmation requires a controlling terminal; rerun with --yes or --no-setup"
  fi

  printf 'pv installer: Install PV and run setup? This may update your shell profile and request administrator authentication. [y/N] ' >/dev/tty
  if ! IFS= read -r reply </dev/tty; then
    die "could not read setup confirmation; rerun with --yes or --no-setup"
  fi
  case "${reply}" in
    y|Y|yes|YES)
      return 0
      ;;
    *)
      die "installation cancelled"
      ;;
  esac
}

run_setup() {
  if [ "${NO_SETUP}" -eq 1 ]; then
    return 0
  fi

  set -- setup --yes
  if [ "${NON_INTERACTIVE}" -eq 1 ]; then
    set -- "$@" --non-interactive
  fi
  if [ "${NO_PATH}" -eq 1 ]; then
    set -- "$@" --no-path
  fi

  if ! "${PV_ACTIVE_BIN}" "$@"; then
    warn "pv setup failed after installing ${PV_ACTIVE_BIN}"
    warn "rerun \"${PV_ACTIVE_BIN}\" setup after fixing the issue"
    return 1
  fi
}

select_asset
confirm_installation
download_assets
run_setup
info "PV ${PV_VERSION} installed at ${PV_ACTIVE_BIN}"
"##;

#[derive(Clone, Debug, clap::Args)]
pub struct WriteAppReleaseRecordRequest {
    #[arg(long)]
    pub record: Utf8PathBuf,
    #[arg(long)]
    pub binary: Utf8PathBuf,
    #[arg(long)]
    pub helper_binary: Utf8PathBuf,
    #[arg(long)]
    pub version: String,
    #[arg(long)]
    pub minimum_pv_version: String,
    #[arg(long)]
    pub published_at: String,
    #[arg(long)]
    pub platform: String,
    #[arg(long)]
    pub object_key: String,
    #[arg(long)]
    pub helper_version: String,
    #[arg(long)]
    pub helper_protocol_version: u32,
    #[arg(long)]
    pub helper_object_key: String,
    #[arg(long)]
    pub source_url: String,
    #[arg(long)]
    pub source_sha256: String,
    #[arg(long)]
    pub recipe: String,
    #[arg(long)]
    pub pv_commit: String,
    #[arg(long)]
    pub build_run_id: String,
}

#[derive(Clone, Debug)]
pub struct AppReleaseRecord {
    path: Utf8PathBuf,
    schema_version: u64,
    channel: String,
    version: String,
    minimum_pv_version: String,
    published_at: String,
    platform: AppUpdatePlatform,
    object_key: String,
    sha256: String,
    size: u64,
    helper: AppReleaseHelper,
    provenance: AppReleaseProvenance,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppReleaseHelper {
    version: String,
    protocol_version: u32,
    object_key: String,
    sha256: String,
    size: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppReleaseProvenance {
    source_url: String,
    source_sha256: String,
    recipe: String,
    pv_commit: String,
    build_run_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AppReleaseRecordJson {
    schema_version: u64,
    channel: String,
    version: String,
    minimum_pv_version: String,
    published_at: String,
    platform: String,
    object_key: String,
    sha256: String,
    size: u64,
    helper: AppReleaseHelper,
    provenance: AppReleaseProvenance,
}

#[derive(Serialize)]
struct AppManifestJson {
    schema_version: u64,
    channel: String,
    version: String,
    minimum_pv_version: String,
    published_at: String,
    assets: Vec<AppManifestAssetJson>,
}

#[derive(Serialize)]
struct AppManifestAssetJson {
    platform: String,
    url: String,
    sha256: String,
    size: u64,
    helper: AppManifestHelperAssetJson,
}

#[derive(Serialize)]
struct AppManifestHelperAssetJson {
    version: String,
    protocol_version: u32,
    url: String,
    sha256: String,
    size: u64,
}

struct InstallerAsset {
    url: String,
    sha256: String,
    size: u64,
    helper_url: String,
    helper_sha256: String,
    helper_size: u64,
}

impl AppReleaseRecord {
    pub fn from_json(path: &Utf8Path, json: &str) -> crate::Result<Self> {
        let raw: AppReleaseRecordJson =
            serde_json::from_str(json).map_err(|error| invalid_app(path, error.to_string()))?;

        Self::validate(path, raw)
    }

    fn validate(path: &Utf8Path, raw: AppReleaseRecordJson) -> crate::Result<Self> {
        if raw.schema_version != SUPPORTED_SCHEMA_VERSION {
            return Err(invalid_app(
                path,
                format!(
                    "unsupported PV app release record schema version {}, expected {SUPPORTED_SCHEMA_VERSION}",
                    raw.schema_version
                ),
            ));
        }
        if raw.channel != STABLE_CHANNEL {
            return Err(invalid_app(
                path,
                AppUpdateManifestError::UnsupportedChannel {
                    channel: raw.channel.clone(),
                },
            ));
        }

        AppUpdateVersion::parse(raw.version.clone())
            .map_err(|error| invalid_app(path, format!("invalid version: {error}")))?;
        AppUpdateVersion::parse(raw.minimum_pv_version.clone())
            .map_err(|error| invalid_app(path, format!("invalid minimum_pv_version: {error}")))?;
        AppUpdatePublishedAt::parse(raw.published_at.clone())
            .map_err(|error| invalid_app(path, error))?;
        let platform =
            AppUpdatePlatform::parse(&raw.platform).map_err(|error| invalid_app(path, error))?;
        Sha256Digest::parse(raw.sha256.clone()).map_err(|error| invalid_app(path, error))?;
        if raw.size == 0 {
            return Err(invalid_app(
                path,
                AppUpdateManifestError::InvalidAssetSize {
                    platform: platform.as_str().to_string(),
                    size: raw.size,
                },
            ));
        }
        validate_relative_path(path, "object_key", &raw.object_key)?;
        let expected_object_key = format!("pv/{}/pv-{}", raw.version, platform.as_str());
        if raw.object_key != expected_object_key {
            return Err(invalid_app(
                path,
                format!("object_key must be `{expected_object_key}`"),
            ));
        }
        let helper_version = AppUpdateVersion::parse(raw.helper.version.clone())
            .map_err(|error| invalid_app(path, format!("invalid helper version: {error}")))?;
        if raw.helper.protocol_version == 0 {
            return Err(invalid_app(
                path,
                "helper protocol_version must be greater than zero",
            ));
        }
        Sha256Digest::parse(raw.helper.sha256.clone())
            .map_err(|error| invalid_app(path, format!("invalid helper sha256: {error}")))?;
        if raw.helper.size == 0 {
            return Err(invalid_app(path, "helper size must be greater than zero"));
        }
        validate_relative_path(path, "helper.object_key", &raw.helper.object_key)?;
        let expected_helper_object_key = format!(
            "pv/{}/pv-helper-{}-{}",
            raw.version,
            helper_version.as_str(),
            platform.as_str()
        );
        if raw.helper.object_key != expected_helper_object_key {
            return Err(invalid_app(
                path,
                format!("helper.object_key must be `{expected_helper_object_key}`"),
            ));
        }
        raw.provenance.validate(path)?;

        Ok(Self {
            path: path.to_path_buf(),
            schema_version: raw.schema_version,
            channel: raw.channel,
            version: raw.version,
            minimum_pv_version: raw.minimum_pv_version,
            published_at: raw.published_at,
            platform,
            object_key: raw.object_key,
            sha256: raw.sha256.to_ascii_lowercase(),
            size: raw.size,
            helper: AppReleaseHelper {
                sha256: raw.helper.sha256.to_ascii_lowercase(),
                ..raw.helper
            },
            provenance: raw.provenance,
        })
    }

    pub fn path(&self) -> &Utf8Path {
        &self.path
    }

    pub fn schema_version(&self) -> u64 {
        self.schema_version
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn minimum_pv_version(&self) -> &str {
        &self.minimum_pv_version
    }

    pub fn published_at(&self) -> &str {
        &self.published_at
    }

    pub fn platform(&self) -> AppUpdatePlatform {
        self.platform
    }

    pub fn object_key(&self) -> &str {
        &self.object_key
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn helper(&self) -> &AppReleaseHelper {
        &self.helper
    }

    pub fn provenance(&self) -> &AppReleaseProvenance {
        &self.provenance
    }
}

impl AppReleaseHelper {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    pub fn object_key(&self) -> &str {
        &self.object_key
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn size(&self) -> u64 {
        self.size
    }
}

impl AppReleaseProvenance {
    fn validate(&self, path: &Utf8Path) -> crate::Result<()> {
        validate_https_url("source_url", &self.source_url)
            .map_err(|reason| invalid_app(path, reason))?;
        Sha256Digest::parse(self.source_sha256.clone()).map_err(|error| {
            invalid_app(path, format!("invalid provenance source_sha256: {error}"))
        })?;
        validate_relative_path(path, "recipe", &self.recipe)?;
        validate_commit(&self.pv_commit).map_err(|reason| invalid_app(path, reason))?;
        require_non_empty(path, "build_run_id", &self.build_run_id)?;

        Ok(())
    }

    pub fn source_url(&self) -> &str {
        &self.source_url
    }

    pub fn source_sha256(&self) -> &str {
        &self.source_sha256
    }

    pub fn recipe(&self) -> &str {
        &self.recipe
    }

    pub fn pv_commit(&self) -> &str {
        &self.pv_commit
    }

    pub fn build_run_id(&self) -> &str {
        &self.build_run_id
    }
}

pub fn write_app_release_record(request: WriteAppReleaseRecordRequest) -> crate::Result<()> {
    let (sha256, size) = digest_and_size(&request.binary)?;
    let (helper_sha256, helper_size) = digest_and_size(&request.helper_binary)?;
    let record = AppReleaseRecordJson {
        schema_version: SUPPORTED_SCHEMA_VERSION,
        channel: STABLE_CHANNEL.to_string(),
        version: request.version,
        minimum_pv_version: request.minimum_pv_version,
        published_at: request.published_at,
        platform: request.platform,
        object_key: request.object_key,
        sha256,
        size,
        helper: AppReleaseHelper {
            version: request.helper_version,
            protocol_version: request.helper_protocol_version,
            object_key: request.helper_object_key,
            sha256: helper_sha256,
            size: helper_size,
        },
        provenance: AppReleaseProvenance {
            source_url: request.source_url,
            source_sha256: request.source_sha256,
            recipe: request.recipe,
            pv_commit: request.pv_commit,
            build_run_id: request.build_run_id,
        },
    };

    let mut json = serde_json::to_string_pretty(&record)
        .map_err(|error| invalid_app(&request.record, error))?;
    json.push('\n');
    AppReleaseRecord::validate(&request.record, record)?;

    write(&request.record, &json)
}

pub fn generate_app_manifest_file(
    records: &Utf8Path,
    output: &Utf8Path,
    base_url: &str,
) -> crate::Result<()> {
    let records = load_app_release_records(records)?;
    let manifest = generate_app_manifest_json(&records, base_url)?;

    write(output, &manifest)
}

pub fn generate_app_installer_file(
    records: &Utf8Path,
    output: &Utf8Path,
    base_url: &str,
) -> crate::Result<()> {
    let records = load_app_release_records(records)?;
    let installer = generate_app_installer_script(&records, base_url)?;

    write(output, &installer)
}

pub fn generate_app_manifest_json(
    records: &[AppReleaseRecord],
    base_url: &str,
) -> crate::Result<String> {
    let Some((first_record, remaining_records)) = records.split_first() else {
        return Err(crate::ReleaseError::GeneratedAppManifestInvalid {
            reason: "app release records must not be empty".to_string(),
        });
    };

    let mut seen_platforms = BTreeSet::new();
    validate_app_record_group(first_record, remaining_records, &mut seen_platforms)?;

    let manifest = AppManifestJson {
        schema_version: first_record.schema_version(),
        channel: first_record.channel().to_string(),
        version: first_record.version().to_string(),
        minimum_pv_version: first_record.minimum_pv_version().to_string(),
        published_at: first_record.published_at().to_string(),
        assets: records
            .iter()
            .map(|record| AppManifestAssetJson {
                platform: record.platform().as_str().to_string(),
                url: artifact_url(base_url, record.object_key()),
                sha256: record.sha256().to_string(),
                size: record.size(),
                helper: AppManifestHelperAssetJson {
                    version: record.helper().version().to_string(),
                    protocol_version: record.helper().protocol_version(),
                    url: artifact_url(base_url, record.helper().object_key()),
                    sha256: record.helper().sha256().to_string(),
                    size: record.helper().size(),
                },
            })
            .collect(),
    };

    let json = serde_json::to_string_pretty(&manifest).map_err(|error| {
        crate::ReleaseError::GeneratedAppManifestInvalid {
            reason: error.to_string(),
        }
    })?;
    AppUpdateManifest::parse_strict(&json).map_err(|error| {
        crate::ReleaseError::GeneratedAppManifestInvalid {
            reason: error.to_string(),
        }
    })?;

    Ok(json)
}

pub fn generate_app_installer_script(
    records: &[AppReleaseRecord],
    base_url: &str,
) -> crate::Result<String> {
    let Some((first_record, remaining_records)) = records.split_first() else {
        return Err(crate::ReleaseError::GeneratedAppInstallerInvalid {
            reason: "app release records must not be empty".to_string(),
        });
    };

    let mut seen_platforms = BTreeSet::new();
    validate_app_record_group(first_record, remaining_records, &mut seen_platforms)?;
    generate_app_manifest_json(records, base_url)?;

    let mut installer = APP_INSTALLER_TEMPLATE
        .replace("@@PV_VERSION@@", &shell_quote(first_record.version()))
        .replace(
            "@@HELPER_VERSION@@",
            &shell_quote(first_record.helper().version()),
        )
        .replace(
            "@@HELPER_PROTOCOL_VERSION@@",
            &shell_quote(&first_record.helper().protocol_version().to_string()),
        );
    for (prefix, platform) in [
        ("ARM64", AppUpdatePlatform::DarwinArm64),
        ("AMD64", AppUpdatePlatform::DarwinAmd64),
        ("LINUX_ARM64", AppUpdatePlatform::LinuxArm64),
        ("LINUX_AMD64", AppUpdatePlatform::LinuxAmd64),
    ] {
        let asset = installer_asset(records, platform, base_url);
        for (field, value) in [
            ("URL", asset.url),
            ("SHA256", asset.sha256),
            ("SIZE", asset.size.to_string()),
            ("HELPER_URL", asset.helper_url),
            ("HELPER_SHA256", asset.helper_sha256),
            ("HELPER_SIZE", asset.helper_size.to_string()),
        ] {
            installer = installer.replace(&format!("@@{prefix}_{field}@@"), &shell_quote(&value));
        }
    }
    Ok(installer)
}

pub fn load_app_release_records(root: &Utf8Path) -> crate::Result<Vec<AppReleaseRecord>> {
    json_files(root)?
        .into_iter()
        .map(|path| {
            let json = read_to_string(&path)?;
            AppReleaseRecord::from_json(&path, &json)
        })
        .collect()
}

fn validate_app_record_group(
    first_record: &AppReleaseRecord,
    remaining_records: &[AppReleaseRecord],
    seen_platforms: &mut BTreeSet<AppUpdatePlatform>,
) -> crate::Result<()> {
    seen_platforms.insert(first_record.platform());
    for record in remaining_records {
        require_same_metadata(
            "channel",
            first_record.channel(),
            record.channel(),
            record.path(),
        )?;
        require_same_metadata(
            "version",
            first_record.version(),
            record.version(),
            record.path(),
        )?;
        require_same_metadata(
            "minimum_pv_version",
            first_record.minimum_pv_version(),
            record.minimum_pv_version(),
            record.path(),
        )?;
        require_same_metadata(
            "published_at",
            first_record.published_at(),
            record.published_at(),
            record.path(),
        )?;
        require_same_metadata(
            "helper.version",
            first_record.helper().version(),
            record.helper().version(),
            record.path(),
        )?;
        if first_record.helper().protocol_version() != record.helper().protocol_version() {
            return Err(crate::ReleaseError::AppReleaseMetadataMismatch {
                field: "helper.protocol_version",
                expected: first_record.helper().protocol_version().to_string(),
                actual: record.helper().protocol_version().to_string(),
                path: record.path().to_string(),
            });
        }
        if !seen_platforms.insert(record.platform()) {
            return Err(crate::ReleaseError::DuplicateAppReleasePlatform {
                platform: record.platform().as_str().to_string(),
            });
        }
    }

    Ok(())
}

fn installer_asset(
    records: &[AppReleaseRecord],
    platform: AppUpdatePlatform,
    base_url: &str,
) -> InstallerAsset {
    let Some(record) = records.iter().find(|record| record.platform() == platform) else {
        return InstallerAsset {
            url: String::new(),
            sha256: String::new(),
            size: 0,
            helper_url: String::new(),
            helper_sha256: String::new(),
            helper_size: 0,
        };
    };

    InstallerAsset {
        url: artifact_url(base_url, record.object_key()),
        sha256: record.sha256().to_string(),
        size: record.size(),
        helper_url: artifact_url(base_url, record.helper().object_key()),
        helper_sha256: record.helper().sha256().to_string(),
        helper_size: record.helper().size(),
    }
}

fn require_same_metadata(
    field: &'static str,
    expected: &str,
    actual: &str,
    path: &Utf8Path,
) -> crate::Result<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(crate::ReleaseError::AppReleaseMetadataMismatch {
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
            path: path.to_string(),
        })
    }
}

pub(crate) fn artifact_url(base_url: &str, object_key: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        object_key.trim_start_matches('/')
    )
}

fn shell_quote(value: &str) -> String {
    let mut quoted = String::from("'");
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

fn validate_relative_path(path: &Utf8Path, field: &str, value: &str) -> crate::Result<()> {
    if relative_path_is_valid(value) {
        Ok(())
    } else {
        Err(invalid_app(
            path,
            format!("{field} contains invalid relative path `{value}`"),
        ))
    }
}

fn require_non_empty<'a>(path: &Utf8Path, field: &str, value: &'a str) -> crate::Result<&'a str> {
    if value.trim().is_empty() {
        Err(invalid_app(path, format!("{field} must not be empty")))
    } else {
        Ok(value)
    }
}

fn invalid_app(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidAppReleaseRecord {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}
