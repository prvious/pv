use crate::files::{digest_and_size, json_files, read_to_string, write};
use crate::record::BuildProvenance;
use crate::validation::{
    artifact_url, validate_https_url, validate_object_key, validate_provenance,
};
use camino::{Utf8Path, Utf8PathBuf};
use platform::HELPER_PROTOCOL_VERSION;
use resources::app_update::{
    self, AppUpdateManifest, AppUpdateManifestError, RawAsset, RawManifest,
    RawPrivilegedHelperAsset,
};
use resources::{PvVersion, ReleaseChannel, Sha256Digest, TargetPlatform};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const SUPPORTED_SCHEMA_VERSION: u64 = 2;
const APP_INSTALLER_TEMPLATE: &str = r##"#!/usr/bin/env bash
set -euo pipefail

CHANNEL=stable
YES=0
NON_INTERACTIVE=0
NO_SETUP=0
NO_PATH=0
PV_HOME="${HOME}/.pv"
PV_BIN_DIR="${PV_HOME}/bin"
PV_ACTIVE_BIN="${PV_BIN_DIR}/pv"
TMP_DIR=

usage() {
  cat <<'USAGE'
PV installer

Usage: install.sh [OPTIONS]

Options:
  --channel CHANNEL  Choose stable (default) or beta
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
    --channel)
      shift
      case "${1:-}" in
        stable|beta) CHANNEL=$1 ;;
        *) die "--channel expects stable or beta" ;;
      esac
      ;;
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

  case "$CHANNEL:$platform" in
@@PLATFORM_ASSETS@@
    *) die "PV installer asset is unavailable for ${platform} on ${CHANNEL}" ;;
  esac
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

download() {
  local path="$1" url="$2" expected_size="$3" expected_sha256="$4"
  local actual_size actual_sha256

  curl --fail --location --silent --show-error \
    --connect-timeout 15 \
    --max-time 300 \
    --retry 3 \
    --retry-delay 2 \
    --retry-connrefused \
    --output "${path}" "${url}" || {
    rm -f "${path}"
    die "failed to download ${url}"
  }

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

  download "$app_download" "$ASSET_URL" "$EXPECTED_SIZE" "$EXPECTED_SHA256"
  download "$helper_download" "$HELPER_URL" "$HELPER_SIZE" "$HELPER_SHA256"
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
  # An existing profile must use the active pv env until setup publishes this release's files.
  rm -f "${PV_BIN_DIR}/env.sh" "${PV_BIN_DIR}/env.fish"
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

  set -- setup --yes --channel "$CHANNEL"
  if [ "${NON_INTERACTIVE}" -eq 1 ]; then
    set -- "$@" --non-interactive
  fi
  if [ "${NO_PATH}" -eq 1 ]; then
    set -- "$@" --no-path
  fi

  if ! "${PV_ACTIVE_BIN}" "$@"; then
    warn "pv setup failed after installing ${PV_ACTIVE_BIN}"
    warn "rerun \"${PV_ACTIVE_BIN}\" setup --channel $CHANNEL after fixing the issue"
    return 1
  fi
}

select_asset
if [ -L "$PV_ACTIVE_BIN" ]; then
  active="$(readlink "$PV_ACTIVE_BIN")"
  if [[ "$active" =~ (^|/)releases/([0-9]+\.[0-9]+\.[0-9]+)/pv$ ]]; then
    current=${BASH_REMATCH[2]}
    if awk -v current="$current" -v version="$PV_VERSION" 'BEGIN {
      split(current, a, /[.]/)
      split(version, b, /[.]/)
      for (i = 1; i <= 3; i++) {
        if (a[i] + 0 != b[i] + 0) exit (a[i] + 0 > b[i] + 0 ? 0 : 1)
      }
      exit 1
    }'; then
      die "PV $current is newer than $CHANNEL ($PV_VERSION). Use pv update --channel $CHANNEL to switch without downgrading."
    fi
  fi
fi
PV_RELEASE_DIR="${HOME}/.pv/bin/releases/${PV_VERSION}"
PV_RELEASE_BIN="${PV_RELEASE_DIR}/pv"
PV_RELEASE_HELPER="${PV_RELEASE_DIR}/pv-helper"
PV_RELEASE_HELPER_METADATA="${PV_RELEASE_DIR}/pv-helper.json"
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
    #[arg(long, value_parser = app_update::parse_version)]
    pub version: PvVersion,
    #[arg(long)]
    pub minimum_pv_version: String,
    #[arg(long)]
    pub published_at: String,
    #[arg(long, value_parser = app_update::parse_platform)]
    pub platform: TargetPlatform,
    #[arg(long)]
    pub object_key: String,
    #[arg(long, value_parser = app_update::parse_version)]
    pub helper_changed_in: PvVersion,
    #[arg(long)]
    pub current_app_manifest: Option<Utf8PathBuf>,
    #[arg(long)]
    pub helper_object_key: String,
    #[command(flatten)]
    pub provenance: BuildProvenance,
}

#[derive(Clone, Debug)]
pub(crate) struct AppReleaseRecord {
    pub path: Utf8PathBuf,
    pub version: PvVersion,
    pub minimum_pv_version: PvVersion,
    pub published_at: String,
    pub platform: TargetPlatform,
    pub binary: AppBinary,
    pub helper: AppBinary,
    pub helper_version: PvVersion,
    pub helper_protocol_version: u32,
    pub build_run_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct AppBinary {
    pub object_key: String,
    pub sha256: Sha256Digest,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AppReleaseHelper {
    version: String,
    protocol_version: u32,
    object_key: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AppReleaseRecordJson {
    schema_version: u64,
    version: String,
    minimum_pv_version: String,
    published_at: String,
    platform: String,
    object_key: String,
    sha256: String,
    size: u64,
    helper: AppReleaseHelper,
    provenance: BuildProvenance,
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
        let version = app_update::parse_version(&raw.version)
            .map_err(|error| invalid_app(path, format!("invalid version: {error}")))?;
        let minimum_pv_version = app_update::parse_version(&raw.minimum_pv_version)
            .map_err(|error| invalid_app(path, format!("invalid minimum_pv_version: {error}")))?;
        app_update::validate_published_at(&raw.published_at)
            .map_err(|error| invalid_app(path, error))?;
        let platform =
            app_update::parse_platform(&raw.platform).map_err(|error| invalid_app(path, error))?;
        let sha256 =
            app_update::parse_sha256(&raw.sha256).map_err(|error| invalid_app(path, error))?;
        if raw.size == 0 {
            return Err(invalid_app(
                path,
                AppUpdateManifestError::InvalidAssetSize {
                    platform: platform.as_str().to_string(),
                    size: raw.size,
                },
            ));
        }
        validate_object_key(
            "object_key",
            &raw.object_key,
            format!("pv/{version}/pv-{platform}"),
        )
        .map_err(|reason| invalid_app(path, reason))?;
        let helper_version = app_update::parse_version(&raw.helper.version)
            .map_err(|error| invalid_app(path, format!("invalid helper version: {error}")))?;
        if helper_version > version {
            return Err(invalid_app(path, "helper version is newer than the app"));
        }
        if raw.helper.protocol_version == 0 {
            return Err(invalid_app(
                path,
                "helper protocol_version must be greater than zero",
            ));
        }
        let helper_sha256 = app_update::parse_sha256(&raw.helper.sha256)
            .map_err(|error| invalid_app(path, format!("invalid helper sha256: {error}")))?;
        if raw.helper.size == 0 {
            return Err(invalid_app(path, "helper size must be greater than zero"));
        }
        validate_object_key(
            "helper.object_key",
            &raw.helper.object_key,
            format!("pv/{version}/pv-helper-{platform}"),
        )
        .map_err(|reason| invalid_app(path, reason))?;
        raw.provenance.validate_app(path)?;

        Ok(Self {
            path: path.to_path_buf(),
            version,
            minimum_pv_version,
            published_at: raw.published_at,
            platform,
            binary: AppBinary {
                object_key: raw.object_key,
                sha256,
                size: raw.size,
            },
            helper: AppBinary {
                object_key: raw.helper.object_key,
                sha256: helper_sha256,
                size: raw.helper.size,
            },
            helper_version,
            helper_protocol_version: raw.helper.protocol_version,
            build_run_id: raw.provenance.build_run_id,
        })
    }
}

impl BuildProvenance {
    fn validate_app(&self, path: &Utf8Path) -> crate::Result<()> {
        validate_https_url("source_url", &self.source_url)
            .map_err(|reason| invalid_app(path, reason))?;
        app_update::parse_sha256(&self.source_sha256).map_err(|error| {
            invalid_app(path, format!("invalid provenance source_sha256: {error}"))
        })?;
        validate_provenance(&self.recipe, &self.pv_commit, &self.build_run_id)
            .map_err(|reason| invalid_app(path, reason))
    }
}

pub fn write_app_release_record(request: WriteAppReleaseRecordRequest) -> crate::Result<()> {
    if request.helper_changed_in > request.version {
        return Err(invalid_app(
            &request.record,
            "helper_changed_in is newer than the app",
        ));
    }
    let current = request
        .current_app_manifest
        .as_deref()
        .map(|path| read_app_manifest(path, ReleaseChannel::Beta))
        .transpose()?;
    let previous = current
        .as_ref()
        .and_then(|manifest| manifest.asset(request.platform))
        .map(|asset| asset.helper());
    // Pin reused bytes to the published digest and size. Staging verifies the download.
    let (helper_version, helper_sha256, helper_size) = if let Some(helper) = previous
        && helper.version() >= &request.helper_changed_in
    {
        if helper.protocol_version() != HELPER_PROTOCOL_VERSION {
            return Err(invalid_app(
                &request.record,
                "cannot reuse a helper with a different protocol",
            ));
        }
        (
            helper.version().to_string(),
            helper.download.sha256.as_str().to_owned(),
            helper.download.size,
        )
    } else {
        let (sha256, size) = digest_and_size(&request.helper_binary)?;
        (request.version.to_string(), sha256, size)
    };
    let (sha256, size) = digest_and_size(&request.binary)?;
    let record = AppReleaseRecordJson {
        schema_version: SUPPORTED_SCHEMA_VERSION,
        version: request.version.to_string(),
        minimum_pv_version: request.minimum_pv_version,
        published_at: request.published_at,
        platform: request.platform.to_string(),
        object_key: request.object_key,
        sha256,
        size,
        helper: AppReleaseHelper {
            version: helper_version,
            protocol_version: HELPER_PROTOCOL_VERSION,
            object_key: request.helper_object_key,
            sha256: helper_sha256,
            size: helper_size,
        },
        provenance: request.provenance,
    };

    let mut json = serde_json::to_string_pretty(&record)
        .map_err(|error| invalid_app(&request.record, error))?;
    json.push('\n');
    AppReleaseRecord::validate(&request.record, record)?;

    write(&request.record, &json)
}

pub(crate) fn generate_app_manifest(
    records: &[AppReleaseRecord],
    base_url: &str,
) -> crate::Result<(String, AppUpdateManifest)> {
    let Some((first_record, remaining_records)) = records.split_first() else {
        return Err(crate::ReleaseError::GeneratedAppManifestInvalid {
            reason: "app release records must not be empty".to_string(),
        });
    };

    validate_app_record_group(first_record, remaining_records)?;

    let manifest = RawManifest {
        schema_version: SUPPORTED_SCHEMA_VERSION,
        channel: ReleaseChannel::Beta.as_str().to_owned(),
        version: first_record.version.to_string(),
        minimum_pv_version: first_record.minimum_pv_version.to_string(),
        published_at: first_record.published_at.clone(),
        assets: records
            .iter()
            .map(|record| RawAsset {
                platform: record.platform.to_string(),
                url: artifact_url(base_url, &record.binary.object_key),
                sha256: record.binary.sha256.as_str().to_owned(),
                size: record.binary.size,
                helper: RawPrivilegedHelperAsset {
                    version: record.helper_version.to_string(),
                    protocol_version: record.helper_protocol_version,
                    url: artifact_url(base_url, &record.helper.object_key),
                    sha256: record.helper.sha256.as_str().to_owned(),
                    size: record.helper.size,
                },
            })
            .collect(),
    };

    let json = serde_json::to_string_pretty(&manifest).map_err(|error| {
        crate::ReleaseError::GeneratedAppManifestInvalid {
            reason: error.to_string(),
        }
    })?;
    let manifest = AppUpdateManifest::parse_strict_for_channel(&json, ReleaseChannel::Beta)
        .map_err(|error| crate::ReleaseError::GeneratedAppManifestInvalid {
            reason: error.to_string(),
        })?;

    Ok((json, manifest))
}

pub(crate) fn read_app_manifest(
    path: &Utf8Path,
    channel: ReleaseChannel,
) -> crate::Result<AppUpdateManifest> {
    AppUpdateManifest::parse_strict_for_channel(&read_to_string(path)?, channel)
        .map_err(|error| invalid_app(path, error))
}

pub(crate) fn write_channel_installer(
    beta: &Utf8Path,
    stable: Option<&Utf8Path>,
    output: &Utf8Path,
) -> crate::Result<()> {
    let beta = read_app_manifest(beta, ReleaseChannel::Beta)?;
    let stable = stable
        .map(|path| read_app_manifest(path, ReleaseChannel::Stable))
        .transpose()?;
    let mut channels = vec![(ReleaseChannel::Beta, &beta)];
    if let Some(stable) = &stable {
        channels.push((ReleaseChannel::Stable, stable));
    }
    write(output, &generate_app_installer_script(&channels))
}

fn generate_app_installer_script(channels: &[(ReleaseChannel, &AppUpdateManifest)]) -> String {
    let mut assets = Vec::new();
    for (channel, manifest) in channels {
        for asset in manifest.assets() {
            let app = &asset.download;
            let helper = asset.helper();
            assets.push(format!(
                r#"    {channel}:{platform})
      PV_VERSION={version}
      HELPER_VERSION={helper_version}
      HELPER_PROTOCOL_VERSION={protocol}
      ASSET_URL={url}
      EXPECTED_SHA256={sha256}
      EXPECTED_SIZE={size}
      HELPER_URL={helper_url}
      HELPER_SHA256={helper_sha256}
      HELPER_SIZE={helper_size}
      ;;"#,
                channel = channel.as_str(),
                platform = asset.platform(),
                version = shell_quote(manifest.version().as_str()),
                helper_version = shell_quote(helper.version().as_str()),
                protocol = helper.protocol_version(),
                url = shell_quote(&app.url),
                sha256 = app.sha256.as_str(),
                size = app.size,
                helper_url = shell_quote(&helper.download.url),
                helper_sha256 = helper.download.sha256.as_str(),
                helper_size = helper.download.size,
            ));
        }
    }
    APP_INSTALLER_TEMPLATE.replace("@@PLATFORM_ASSETS@@", &assets.join("\n"))
}

pub(crate) fn load_app_release_records(root: &Utf8Path) -> crate::Result<Vec<AppReleaseRecord>> {
    json_files(root)?
        .into_iter()
        .map(|path| {
            let json = read_to_string(&path)?;
            AppReleaseRecord::from_json(&path, &json)
        })
        .collect()
}

fn validate_app_record_group(
    first: &AppReleaseRecord,
    remaining: &[AppReleaseRecord],
) -> crate::Result<()> {
    let mut seen_platforms = BTreeSet::from([first.platform]);
    for record in remaining {
        for (field, expected, actual) in [
            ("version", first.version.as_str(), record.version.as_str()),
            (
                "minimum_pv_version",
                first.minimum_pv_version.as_str(),
                record.minimum_pv_version.as_str(),
            ),
            ("published_at", &first.published_at, &record.published_at),
            (
                "helper.protocol_version",
                &first.helper_protocol_version.to_string(),
                &record.helper_protocol_version.to_string(),
            ),
        ] {
            if expected != actual {
                return Err(crate::ReleaseError::AppReleaseMetadataMismatch {
                    field,
                    expected: expected.to_owned(),
                    actual: actual.to_owned(),
                    path: record.path.to_string(),
                });
            }
        }
        if !seen_platforms.insert(record.platform) {
            return Err(crate::ReleaseError::DuplicateAppReleasePlatform {
                platform: record.platform.as_str().to_string(),
            });
        }
    }

    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn invalid_app(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidAppReleaseRecord {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}
