#!/bin/sh
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../../../.." && pwd)
# shellcheck source=/dev/null
. "$ROOT/release/artifacts/recipes/common.sh"
# shellcheck source=/dev/null
. "$ROOT/release/artifacts/recipes/php/staticphp.env"

TRACK=${PV_RECIPE_TRACK:-8.5}
PLATFORM=${PV_RECIPE_PLATFORM:-darwin-arm64}
OUT_DIR=${PV_ARTIFACT_OUT_DIR:-"$ROOT/release/artifacts/out"}
RECORD_DIR=${PV_ARTIFACT_RECORD_DIR:-"$ROOT/release/artifacts/records"}
PV_COMMIT=${PV_COMMIT:-}
BUILD_RUN_ID=${PV_BUILD_RUN_ID:-local-php}
recipe_dir="$ROOT/release/artifacts/recipes/php"

need awk
need cargo
need curl
need git
need jq
need patch
need tar

case "$PLATFORM" in
  darwin-arm64 | darwin-amd64)
    need lipo
    need otool
    ;;
  linux-amd64 | linux-arm64)
    need cmp
    need file
    need patchelf
    need readelf
    [ "$(uname -s)" = Linux ] || die "Linux PHP artifacts require a native Linux runner"
    [ "$(uname -m)" = "$(expected_arch_for_platform "$PLATFORM")" ] || die "PHP runner architecture does not match $PLATFORM"
    export LC_ALL=C
    ;;
  *) die "unsupported PHP artifact platform: $PLATFORM" ;;
esac

if [ -z "$PV_COMMIT" ]; then
  PV_COMMIT=$(git -C "$ROOT" rev-parse HEAD)
fi

download_checked() {
  curl -L --fail --show-error --silent \
    --retry 3 --retry-delay 2 --retry-all-errors \
    --connect-timeout 20 --max-time 600 \
    "$1" -o "$3"
  require_sha256 "$3" "$2"
  printf '%s  %s\n' "$2" "$1" >>"$inputs"
}

download_source() {
  source_name=$1
  source_version=$2
  source_url=$3
  source_sha256=$4
  source_archive="$OUT_DIR/sources/$source_name-$source_version-source.tar.gz"
  download_checked "$source_url" "$source_sha256" "$source_archive"

  source_extract_dir="$OUT_DIR/sources/$source_name-$source_version-source"
  rm -rf "$source_extract_dir"
  mkdir -p "$source_extract_dir"
  tar -xzf "$source_archive" -C "$source_extract_dir"

  source_entry_count=0
  source_dir=
  for source_entry in "$source_extract_dir"/* "$source_extract_dir"/.[!.]* "$source_extract_dir"/..?*; do
    [ -d "$source_entry" ] || [ -f "$source_entry" ] || [ -L "$source_entry" ] || continue
    source_entry_count=$((source_entry_count + 1))
    source_dir=$source_entry
  done
  [ "$source_entry_count" -eq 1 ] || die "$source_name source archive must contain exactly one top-level source directory"
  [ -d "$source_dir" ] || die "$source_name source archive top-level entry is not a directory"
  printf '%s\n' "$source_dir"
}

prepare_staticphp_rar_source() {
  rar_source_dir=$1
  rar_config="$rar_source_dir/config.m4"
  original_cxxflags="extra_cxxflags=\"-Wall \$cxxflags_null\""
  patched_cxxflags="extra_cxxflags=\"-std=c++11 -Wall \$cxxflags_null\""

  [ -f "$rar_config" ] || die "php-rar source is missing $rar_config"
  [ "$(grep -F -x -c "$original_cxxflags" "$rar_config")" -eq 1 ] || die "php-rar config does not contain the expected C++ flags"

  sed "s/^extra_cxxflags=\"-Wall \\\$cxxflags_null\"\$/extra_cxxflags=\"-std=c++11 -Wall \\\$cxxflags_null\"/" "$rar_config" >"$rar_config.pv"
  mv "$rar_config.pv" "$rar_config"
  grep -F -x "$patched_cxxflags" "$rar_config" >/dev/null || die "failed to select C++11 for php-rar"
}

prepare_staticphp_local_source() {
  source_name=$1
  source_dir=$2

  # StaticPHP v3 local downloads run extraction hooks without linking the
  # supplied directory into source/, so preseed the path those hooks consume.
  mkdir -p "$spc_work_dir/source"
  ln -s "$source_dir" "$spc_work_dir/source/$source_name"
}

csv_contains() {
  list=$1
  item=$2

  case ",$list," in
    *",$item,"*) return 0 ;;
    *) return 1 ;;
  esac
}

ensure_pkg_config() {
  if [ -z "${PKG_CONFIG:-}" ]; then
    if command -v pkg-config >/dev/null 2>&1; then
      PKG_CONFIG=pkg-config
    elif command -v pkgconf >/dev/null 2>&1; then
      PKG_CONFIG=pkgconf
    else
      die "pkg-config is required to build the shared imagick extension"
    fi
  fi
  if [ -z "${PKG_CONFIG_LIBDIR:-}" ]; then
    PKG_CONFIG_LIBDIR="$spc_work_dir/buildroot/lib/pkgconfig"
  fi
  export PKG_CONFIG PKG_CONFIG_LIBDIR
}

macho_minimum_os() {
  otool -l "$1" | awk '
    $1 == "cmd" && $2 == "LC_BUILD_VERSION" {
      in_build_version = 1
      in_version_min = 0
      next
    }
    $1 == "cmd" && $2 == "LC_VERSION_MIN_MACOSX" {
      in_build_version = 0
      in_version_min = 1
      next
    }
    $1 == "cmd" {
      in_build_version = 0
      in_version_min = 0
      next
    }
    in_build_version && $1 == "minos" {
      print $2
      exit
    }
    in_version_min && $1 == "version" {
      print $2
      exit
    }
  '
}

version_lte() {
  actual_version=$1
  maximum_version=$2
  awk -v actual="$actual_version" -v maximum="$maximum_version" '
    BEGIN {
      split(actual, actual_parts, ".")
      split(maximum, maximum_parts, ".")
      for (part_index = 1; part_index <= 3; part_index++) {
        actual_part = actual_parts[part_index] == "" ? 0 : actual_parts[part_index] + 0
        maximum_part = maximum_parts[part_index] == "" ? 0 : maximum_parts[part_index] + 0
        if (actual_part < maximum_part) {
          exit 0
        }
        if (actual_part > maximum_part) {
          exit 1
        }
      }
      exit 0
    }
  '
}

reject_unmanaged_macho_runtime_path() {
  binary=$1
  metadata_kind=$2
  runtime_path=$3

  case "$runtime_path" in
    /usr/lib/* | /System/Library/* | @rpath/* | @loader_path/* | @executable_path/*)
      ;;
    @loader_path | @executable_path)
      [ "$metadata_kind" = "rpath" ] || die "$binary Mach-O $metadata_kind references unmanaged runtime path $runtime_path"
      ;;
    *)
      die "$binary Mach-O $metadata_kind references unmanaged runtime path $runtime_path"
      ;;
  esac
}

macho_rpaths() {
  otool -l "$1" | awk '
    $1 == "cmd" && $2 == "LC_RPATH" {
      in_rpath = 1
      next
    }
    $1 == "cmd" {
      in_rpath = 0
      next
    }
    in_rpath && $1 == "path" {
      print $2
      in_rpath = 0
      next
    }
  '
}

validate_macho_runtime_paths() {
  binary=$1
  linked_libraries=$(otool -L "$binary")
  printf '%s\n' "$linked_libraries" | awk 'NR > 1 && NF > 0 { print $1 }' | while IFS= read -r linked_library; do
    reject_unmanaged_macho_runtime_path "$binary" "linked library" "$linked_library"
  done

  macho_rpaths "$binary" | while IFS= read -r macho_rpath; do
    reject_unmanaged_macho_runtime_path "$binary" "rpath" "$macho_rpath"
  done
}

delete_known_stale_macho_rpaths() {
  binary=$1

  macho_rpaths "$binary" | while IFS= read -r macho_rpath; do
    case "$macho_rpath" in
      /usr/local/lib | "$spc_work_dir/buildroot/lib")
        need install_name_tool
        install_name_tool -delete_rpath "$macho_rpath" "$binary"
        ;;
    esac
  done
}

validate_macho_binary() {
  binary=$1
  expected_arch=$(expected_arch_for_platform "$PV_PLATFORM")
  binary_archs=$(lipo -archs "$binary")
  [ "$binary_archs" = "$expected_arch" ] || die "$binary Mach-O architecture $binary_archs does not match expected $expected_arch for $PV_PLATFORM"

  binary_minos=$(macho_minimum_os "$binary")
  [ -n "$binary_minos" ] || die "$binary Mach-O minimum macOS version not found"
  version_lte "$binary_minos" "$PHP_DEPLOYMENT_TARGET" || die "$binary Mach-O minimum macOS $binary_minos is newer than deployment target $PHP_DEPLOYMENT_TARGET"

  validate_macho_runtime_paths "$binary"
}

print_php_env() {
  resource=$1
  env_file=$2
  cargo run -p pv-release -- print-recipe-env \
    --php "$recipe_dir/tracks.toml" \
    --resource "$resource" \
    --track "$TRACK" \
    --platform "$PLATFORM" >"$env_file"
}

pair_name="php-pair-$TRACK-$PLATFORM"
work_dir="$OUT_DIR/work/$pair_name"
spc_work_dir="$work_dir/staticphp"
php_env_file="$work_dir/php.env"
frankenphp_env_file="$work_dir/frankenphp.env"

rm -rf "$work_dir"
mkdir -p "$spc_work_dir" "$OUT_DIR/sources"
inputs="$OUT_DIR/$pair_name-inputs.txt"
printf 'SHA-256  Source URL\n' >"$inputs"

case "$PLATFORM" in
  darwin-arm64) spc_platform=macos-aarch64; spc_sha256=$PV_STATICPHP_MACOS_AARCH64_SHA256 ;;
  darwin-amd64) spc_platform=macos-x86_64; spc_sha256=$PV_STATICPHP_MACOS_X86_64_SHA256 ;;
  linux-arm64) spc_platform=linux-aarch64; spc_sha256=$PV_STATICPHP_LINUX_AARCH64_SHA256 ;;
  linux-amd64) spc_platform=linux-x86_64; spc_sha256=$PV_STATICPHP_LINUX_X86_64_SHA256 ;;
esac
spc_asset="spc-$spc_platform.tar.gz"
spc_archive="$work_dir/$spc_asset"
download_checked \
  "https://github.com/crazywhalecc/static-php-cli/releases/download/$PV_STATICPHP_VERSION/$spc_asset" \
  "$spc_sha256" "$spc_archive"
tar -xzf "$spc_archive" -C "$work_dir" spc
spc="$work_dir/spc"

print_php_env php "$php_env_file"
# shellcheck source=/dev/null
. "$php_env_file"
# print-recipe-env writes these PV_* assignments; ShellCheck cannot infer generated env files.
# shellcheck disable=SC2153
{
  PHP_UPSTREAM_VERSION=$PV_UPSTREAM_VERSION
  PHP_ARTIFACT_VERSION=$PV_ARTIFACT_VERSION
  PHP_SOURCE_URL=$PV_SOURCE_URL
  PHP_SOURCE_SHA256=$PV_SOURCE_SHA256
  PHP_PHP_VERSION=$PV_PHP_VERSION
  PHP_DEFAULT_EXTENSIONS=$PV_DEFAULT_EXTENSIONS
  PHP_OPTIONAL_EXTENSIONS=$PV_OPTIONAL_EXTENSIONS
  PHP_BUILD_EXTENSIONS=$PV_BUILD_EXTENSIONS
  PHP_EXPECTED_EXTENSIONS=$PV_EXPECTED_EXTENSIONS
  PHP_RAR_SOURCE_REVISION=$PV_RAR_SOURCE_REVISION
  PHP_RAR_SOURCE_URL=$PV_RAR_SOURCE_URL
  PHP_RAR_SOURCE_SHA256=$PV_RAR_SOURCE_SHA256
  PHP_DEPLOYMENT_TARGET=$PV_DEPLOYMENT_TARGET
  PHP_MINIMUM_PV_VERSION=$PV_MINIMUM_PV_VERSION
  PHP_PV_BUILD_REVISION=$PV_PV_BUILD_REVISION
}

print_php_env frankenphp "$frankenphp_env_file"
# shellcheck source=/dev/null
. "$frankenphp_env_file"
# print-recipe-env writes these PV_* assignments; ShellCheck cannot infer generated env files.
# shellcheck disable=SC2153
{
  FRANKENPHP_UPSTREAM_VERSION=$PV_UPSTREAM_VERSION
  FRANKENPHP_ARTIFACT_VERSION=$PV_ARTIFACT_VERSION
  FRANKENPHP_SOURCE_URL=$PV_SOURCE_URL
  FRANKENPHP_SOURCE_SHA256=$PV_SOURCE_SHA256
  FRANKENPHP_RAR_SOURCE_REVISION=$PV_RAR_SOURCE_REVISION
  FRANKENPHP_RAR_SOURCE_URL=$PV_RAR_SOURCE_URL
  FRANKENPHP_RAR_SOURCE_SHA256=$PV_RAR_SOURCE_SHA256
  FRANKENPHP_MINIMUM_PV_VERSION=$PV_MINIMUM_PV_VERSION
  FRANKENPHP_PV_BUILD_REVISION=$PV_PV_BUILD_REVISION
}

# shellcheck disable=SC2153
{
  [ "$PV_PHP_VERSION" = "$PHP_PHP_VERSION" ] || die "PHP pair metadata mismatch: php env has $PHP_PHP_VERSION but frankenphp env has $PV_PHP_VERSION"
  [ "$PV_DEFAULT_EXTENSIONS" = "$PHP_DEFAULT_EXTENSIONS" ] || die "PHP pair metadata mismatch: default extension sets differ"
  [ "$PV_OPTIONAL_EXTENSIONS" = "$PHP_OPTIONAL_EXTENSIONS" ] || die "PHP pair metadata mismatch: optional extension sets differ"
  [ "$PV_BUILD_EXTENSIONS" = "$PHP_BUILD_EXTENSIONS" ] || die "PHP pair metadata mismatch: extension build sets differ"
  [ "$PV_EXPECTED_EXTENSIONS" = "$PHP_EXPECTED_EXTENSIONS" ] || die "PHP pair metadata mismatch: expected extension sets differ"
  [ "$FRANKENPHP_RAR_SOURCE_REVISION" = "$PHP_RAR_SOURCE_REVISION" ] || die "PHP pair metadata mismatch: RAR source revisions differ"
  [ "$FRANKENPHP_RAR_SOURCE_URL" = "$PHP_RAR_SOURCE_URL" ] || die "PHP pair metadata mismatch: RAR source URLs differ"
  [ "$FRANKENPHP_RAR_SOURCE_SHA256" = "$PHP_RAR_SOURCE_SHA256" ] || die "PHP pair metadata mismatch: RAR source checksums differ"
  [ "$PV_DEPLOYMENT_TARGET" = "$PHP_DEPLOYMENT_TARGET" ] || die "PHP pair metadata mismatch: deployment targets differ"
}

case "$PLATFORM" in
  darwin-arm64 | darwin-amd64)
    export MACOSX_DEPLOYMENT_TARGET="$PHP_DEPLOYMENT_TARGET"
    ;;
  linux-amd64 | linux-arm64)
    # SPC_TARGET takes precedence over SPC_LIBC; use the native glibc toolchain.
    export SPC_LIBC=glibc SPC_TARGET='' SPC_CONCURRENCY="${PV_BUILD_JOBS:-2}"
    case "$TRACK" in
      8.3 | 8.4)
        # Deep binding puts the OpenSSL thread-exit callback in mongodb.so.
        # Keep it mapped after PHP shutdown. Remove when PHP 8.4 is dropped
        # or upstream packaging fixes the unload.
        export MONGODB_SHARED_LIBADD="-Wl,-z,nodelete"
        ;;
    esac
    ;;
esac

php_source_dir=$(download_source php "$PHP_PHP_VERSION" "$PHP_SOURCE_URL" "$PHP_SOURCE_SHA256")
frankenphp_source_dir=$(download_source frankenphp "$FRANKENPHP_ARTIFACT_VERSION" "$FRANKENPHP_SOURCE_URL" "$FRANKENPHP_SOURCE_SHA256")
spx_source_dir=$(download_source php-spx "$PV_SPX_VERSION" "$PV_SPX_SOURCE_URL" "$PV_SPX_SOURCE_SHA256")
patch -s -d "$spx_source_dir" -p1 <"$recipe_dir/spx.patch"
rar_source_dir=
if csv_contains "$PHP_OPTIONAL_EXTENSIONS" rar; then
  rar_source_dir=$(download_source php-rar "$PHP_RAR_SOURCE_REVISION" "$PHP_RAR_SOURCE_URL" "$PHP_RAR_SOURCE_SHA256")
  prepare_staticphp_rar_source "$rar_source_dir"
fi
prepare_staticphp_local_source php-src "$php_source_dir"
prepare_staticphp_local_source frankenphp "$frankenphp_source_dir"
prepare_staticphp_local_source ext-spx "$spx_source_dir"
if [ -n "$rar_source_dir" ]; then
  prepare_staticphp_local_source ext-rar "$rar_source_dir"
fi

(
  cd "$spc_work_dir"
  case "$PLATFORM" in
    darwin-arm64) xcaddy_platform=mac_arm64; xcaddy_sha256=$PV_XCADDY_MAC_ARM64_SHA256 ;;
    darwin-amd64) xcaddy_platform=mac_amd64; xcaddy_sha256=$PV_XCADDY_MAC_AMD64_SHA256 ;;
    linux-arm64) xcaddy_platform=linux_arm64; xcaddy_sha256=$PV_XCADDY_LINUX_ARM64_SHA256 ;;
    linux-amd64) xcaddy_platform=linux_amd64; xcaddy_sha256=$PV_XCADDY_LINUX_AMD64_SHA256 ;;
  esac
  xcaddy_asset="xcaddy_${PV_XCADDY_VERSION}_$xcaddy_platform.tar.gz"
  download_checked "https://github.com/caddyserver/xcaddy/releases/download/v$PV_XCADDY_VERSION/$xcaddy_asset" \
    "$xcaddy_sha256" "$work_dir/$xcaddy_asset"

  # StaticPHP installs xcaddy@master after extracting Go. Populate its extraction
  # cache with the Go archive it verified and the xcaddy release instead.
  export PKG_ROOT_PATH="$spc_work_dir/pkgroot"
  go_root="$PKG_ROOT_PATH/go-xcaddy"
  "$spc" download go-xcaddy --retry=3
  mkdir -p "$go_root"
  tar -xzf downloads/go*.tar.gz -C "$go_root" --strip-components 1
  tar -xzf "$work_dir/$xcaddy_asset" -C "$go_root/bin" xcaddy
  xcaddy_binary_sha256=$(sha256_file "$go_root/bin/xcaddy")
  jq -jer '.["go-xcaddy"].binary[].hash' downloads/.cache.json >"$go_root/.spc-hash"

  set --
  while read -r name url checksum; do
    archive="$work_dir/${url##*/}"
    download_checked "$url" "$checksum" "$archive"
    set -- "$@" --dl-custom-url "$name:file://$archive"
  done <<EOF
$PV_STATICPHP_SOURCES
EOF

  while read -r directory url checksum; do
    archive="$work_dir/${url##*/}"
    download_checked "$url" "$checksum" "$archive"
    mkdir -p "$work_dir/libjxl/$directory"
    tar -xzf "$archive" -C "$work_dir/libjxl/$directory" --strip-components 1
  done <<EOF
$PV_LIBJXL_SOURCES
EOF
  tar -czf "$work_dir/libjxl.tar.gz" -C "$work_dir" libjxl
  set -- "$@" --dl-custom-url "libjxl:file://$work_dir/libjxl.tar.gz"
  if [ -n "$rar_source_dir" ]; then
    set -- "$@" --dl-custom-local "ext-rar:$rar_source_dir"
  fi
  if csv_contains "$PHP_OPTIONAL_EXTENSIONS" imagick; then
    ensure_pkg_config
    # StaticPHP v3 finds this header but omits its parent include dir for shared imagick builds.
    imagick_include="-I$spc_work_dir/buildroot/include/ImageMagick-7"
    CFLAGS="${CFLAGS:+$CFLAGS }$imagick_include"
    CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }$imagick_include"
    export CFLAGS CXXFLAGS
  fi
  # Cgo must find FrankenPHP's types.h before libwebp's namesake header.
  export frankenphp_CFLAGS="-I$frankenphp_source_dir"
  # Preserve StaticPHP 3.0.0's default modules when adding the local worker matcher.
  export SPC_CMD_VAR_FRANKENPHP_XCADDY_MODULES="--with github.com/dunglas/mercure/caddy --with github.com/dunglas/vulcain/caddy --with github.com/dunglas/caddy-cbrotli --with github.com/prvious/pv/pvprofile=$recipe_dir/pvprofile"
  case "$PLATFORM" in
    darwin-arm64 | darwin-amd64)
      export PATH="$recipe_dir/darwin:$PATH"
      # StaticPHP's macOS dead-strip defaults remove PHP API symbols that shared
      # extensions resolve at load time. Export them only from the shipped SAPIs.
      SPC_CMD_VAR_PHP_MAKE_EXTRA_LDFLAGS="-Wl,-export_dynamic"
      frankenphp_LDFLAGS="-Wl,-export_dynamic"
      # The SQL Server modules need GNU iconv from StaticPHP's linked libiconv.
      # Add its symbols to the exports StaticPHP derives from libphp.a.
      if csv_contains "$PHP_OPTIONAL_EXTENSIONS" sqlsrv || csv_contains "$PHP_OPTIONAL_EXTENSIONS" pdo_sqlsrv; then
        frankenphp_LDFLAGS="$frankenphp_LDFLAGS -Wl,-exported_symbol,_libiconv,-exported_symbol,_libiconv_open,-exported_symbol,_libiconv_close"
      fi
      ;;
    linux-amd64 | linux-arm64)
      SPC_CMD_VAR_PHP_MAKE_EXTRA_LDFLAGS="-Wl,--export-dynamic"
      frankenphp_LDFLAGS="-Wl,--export-dynamic"
      ;;
  esac
  export SPC_CMD_VAR_PHP_MAKE_EXTRA_LDFLAGS frankenphp_LDFLAGS
  build_status=0
  # StaticPHP v3 selects mbregex separately from mbstring; Laravel uses mb_split().
  "$spc" build:php "$PHP_BUILD_EXTENSIONS,mbregex" \
    --build-shared="${PHP_OPTIONAL_EXTENSIONS:+$PHP_OPTIONAL_EXTENSIONS,}spx" \
    --with-packages=freetype,libjpeg,libavif,libwebp \
    --build-cli \
    --build-frankenphp \
    --enable-zts \
    --with-config-file-path=/var/empty/com.prvious.pv/php \
    --with-config-file-scan-dir=/var/empty/com.prvious.pv/php/conf.d \
    --dl-with-php="$PHP_PHP_VERSION" \
    --dl-retry=3 \
    "$@" \
    --dl-custom-local "ext-spx:$spx_source_dir" \
    --dl-custom-local "php-src:$php_source_dir" \
    --dl-custom-local "frankenphp:$frankenphp_source_dir" || build_status=$?

  {
    printf '\nStaticPHP artifact\tVersion or archive\tSHA-1 or Git commit\n'
    jq -r 'to_entries[] | .key as $name | (.value.source, .value.binary[]) |
      select(.hash) | [$name, (.version // .filename), .hash] | @tsv' downloads/.cache.json
    if [ "$build_status" = 0 ]; then
      require_sha256 "$go_root/bin/xcaddy" "$xcaddy_binary_sha256"
      printf '\nxcaddy binary SHA-256  %s\n' "$xcaddy_binary_sha256"
      printf '\nFrankenPHP Go modules\n'
      # Keep downloaded modules without embedding local replacements or compiler paths.
      go_modules=$("$go_root/bin/go" version -m buildroot/bin/frankenphp)
      printf '%s\n' "$go_modules" | awk '($1 == "dep" || $1 == "=>") && $4 ~ /^h1:/'
    fi
  } >>"$inputs"
  if [ "$build_status" != 0 ]; then
    cat "$inputs" >&2
    exit "$build_status"
  fi
)

[ -f "$spc_work_dir/buildroot/bin/php" ] || die "StaticPHP pair build did not produce buildroot/bin/php"
[ -f "$spc_work_dir/buildroot/bin/frankenphp" ] || die "StaticPHP pair build did not produce buildroot/bin/frankenphp"

stage_php_extensions() {
  root_dir=$1
  optional_extensions=$2
  mkdir -p "$root_dir/lib/php/extensions" "$root_dir/share/pv"
  metadata="$root_dir/share/pv/php-extensions.json"
  printf '[' >"$metadata"
  first=1
  old_ifs=$IFS
  IFS=,
  for extension in $optional_extensions spx; do
    [ -n "$extension" ] || continue
    module=$(find "$spc_work_dir/buildroot" -type f -name "$extension.so" | head -n 1)
    [ -n "$module" ] || die "PHP extension $extension did not produce a shared module"
    staged_module="$root_dir/lib/php/extensions/$extension.so"
    cp "$module" "$staged_module"
    case "$PLATFORM:$TRACK:$extension" in
      darwin-arm64:* | darwin-amd64:*)
        delete_known_stale_macho_rpaths "$staged_module"
        validate_macho_binary "$staged_module"
        ;;
      linux-*:8.3:mongodb | linux-*:8.4:mongodb)
        readelf -dW "$staged_module" | grep -E '\(FLAGS_1\).*\<NODELETE\>' ||
          die "$staged_module is missing ELF FLAGS_1 NODELETE"
        ;;
    esac
    # PV selects SPX privately for a worker or a single CLI invocation.
    [ "$extension" != spx ] || continue
    load_kind=extension
    [ "$extension" = "xdebug" ] && load_kind=zend_extension
    [ "$first" -eq 1 ] || printf ',' >>"$metadata"
    first=0
    printf '{"name":"%s","load_kind":"%s","path":"lib/php/extensions/%s.so"}' "$extension" "$load_kind" "$extension" >>"$metadata"
  done
  IFS=$old_ifs
  printf ']\n' >>"$metadata"
}

stage_artifact() {
  resource=$1
  upstream_version=$2
  artifact_version=$3
  source_url=$4
  source_sha256=$5
  binary_name=$6
  optional_extensions=$7

  artifact_basename="$resource-$artifact_version-$PLATFORM"
  root_dir="$work_dir/$artifact_basename"

  mkdir -p "$root_dir/bin"
  cp "$spc_work_dir/buildroot/bin/$binary_name" "$root_dir/bin/$binary_name"
  [ -f "$root_dir/bin/$binary_name" ] || die "$resource artifact did not produce bin/$binary_name"
  stage_php_extensions "$root_dir" "$optional_extensions"
  mkdir -p "$root_dir/share/pv/php-spx"
  cp "$spx_source_dir/LICENSE" "$recipe_dir/spx.patch" \
    "$OUT_DIR/sources/php-spx-$PV_SPX_VERSION-source.tar.gz" "$root_dir/share/pv/php-spx/"
  cp "$inputs" "$root_dir/share/pv/build-inputs.txt"
  case "$PLATFORM" in
    darwin-arm64 | darwin-amd64)
      delete_known_stale_macho_rpaths "$root_dir/bin/$binary_name"
      validate_macho_binary "$root_dir/bin/$binary_name"
      ;;
    linux-amd64 | linux-arm64)
      pv_recipe_normalize_elf_tree "$root_dir"
      pv_recipe_validate_elf_tree "$root_dir" "$PLATFORM"
      ;;
  esac

  cp "$recipe_dir/LICENSE" "$root_dir/LICENSE"
  {
    cat "$recipe_dir/NOTICE"
    printf '\nArtifact build metadata:\n'
    printf 'Resource: %s\n' "$resource"
    printf 'Track: %s\n' "$TRACK"
    printf 'Artifact version: %s\n' "$artifact_version"
    printf 'Upstream version: %s\n' "$upstream_version"
    printf 'Source URL: %s\n' "$source_url"
    printf 'Source SHA-256: %s\n' "$source_sha256"
    printf 'PV revision: %s\n' "$PV_COMMIT"
    printf 'SPX source URL: %s\n' "$PV_SPX_SOURCE_URL"
    printf 'SPX source SHA-256: %s\n' "$PV_SPX_SOURCE_SHA256"
    if [ "$resource" = "frankenphp" ]; then
      printf 'PHP source URL: %s\n' "$PHP_SOURCE_URL"
      printf 'PHP source SHA-256: %s\n' "$PHP_SOURCE_SHA256"
    fi
  } >"$root_dir/NOTICE"
}

write_staged_artifact() {
  resource=$1
  upstream_version=$2
  artifact_version=$3
  source_url=$4
  source_sha256=$5
  minimum_pv_version=$6
  pv_build_revision=$7
  expected_extensions=$8
  optional_extensions=$9
  shift 9

  artifact_basename="$resource-$artifact_version-$PLATFORM"
  archive="$work_dir/staged-archives/$artifact_basename.tar.gz"
  record="$work_dir/staged-records/$resource/$TRACK/$artifact_version/$PLATFORM/$artifact_basename.json"
  object_key="resources/$resource/$TRACK/$artifact_version/$PLATFORM/$artifact_basename.tar.gz"

  mkdir -p "$(dirname "$archive")"
  COPYFILE_DISABLE=1 tar -czf "$archive" -C "$work_dir" "$artifact_basename"

  old_ifs=$IFS
  IFS=,
  for extension in $optional_extensions; do
    [ -n "$extension" ] || continue
    load_kind=extension
    [ "$extension" = "xdebug" ] && load_kind=zend_extension
    set -- "$@" --php-extension "$extension" "$load_kind" "lib/php/extensions/$extension.so"
  done
  IFS=$old_ifs

  if csv_contains "$optional_extensions" rar; then
    set -- "$@" --source-input rar "$PHP_RAR_SOURCE_URL" "$PHP_RAR_SOURCE_SHA256"
  fi
  set -- "$@" --source-input spx "$PV_SPX_SOURCE_URL" "$PV_SPX_SOURCE_SHA256"

  write_record "$record" "$resource" "$TRACK" "$upstream_version" "$pv_build_revision" "$PLATFORM" "$object_key" "$archive" "$source_url" "$source_sha256" release/artifacts/recipes/php/build.sh "$PV_COMMIT" "$BUILD_RUN_ID" "$minimum_pv_version" "$@"

  PV_EXPECTED_EXTENSIONS="$expected_extensions" \
    PV_PHP_VERSION="$PHP_PHP_VERSION" \
    PV_UPSTREAM_VERSION="$upstream_version" \
    PV_DEPLOYMENT_TARGET="$PHP_DEPLOYMENT_TARGET" \
    cargo run -p pv-release -- validate-archive --archive "$archive" --record "$record" --smoke-hook "$ROOT/release/artifacts/recipes/php/smoke.sh"
}

publish_artifact() {
  resource=$1
  artifact_version=$2

  artifact_basename="$resource-$artifact_version-$PLATFORM"
  staged_archive="$work_dir/staged-archives/$artifact_basename.tar.gz"
  staged_record="$work_dir/staged-records/$resource/$TRACK/$artifact_version/$PLATFORM/$artifact_basename.json"
  final_archive="$OUT_DIR/$artifact_basename.tar.gz"
  final_record="$RECORD_DIR/$resource/$TRACK/$artifact_version/$PLATFORM/$artifact_basename.json"

  mkdir -p "$(dirname "$final_archive")" "$(dirname "$final_record")"
  mv "$staged_archive" "$final_archive"
  mv "$staged_record" "$final_record"
}

stage_artifact php \
  "$PHP_UPSTREAM_VERSION" \
  "$PHP_ARTIFACT_VERSION" \
  "$PHP_SOURCE_URL" \
  "$PHP_SOURCE_SHA256" \
  php \
  "$PHP_OPTIONAL_EXTENSIONS"

stage_artifact frankenphp \
  "$FRANKENPHP_UPSTREAM_VERSION" \
  "$FRANKENPHP_ARTIFACT_VERSION" \
  "$FRANKENPHP_SOURCE_URL" \
  "$FRANKENPHP_SOURCE_SHA256" \
  frankenphp \
  "$PHP_OPTIONAL_EXTENSIONS"

write_staged_artifact php \
  "$PHP_UPSTREAM_VERSION" \
  "$PHP_ARTIFACT_VERSION" \
  "$PHP_SOURCE_URL" \
  "$PHP_SOURCE_SHA256" \
  "$PHP_MINIMUM_PV_VERSION" \
  "$PHP_PV_BUILD_REVISION" \
  "$PHP_EXPECTED_EXTENSIONS" \
  "$PHP_OPTIONAL_EXTENSIONS"

write_staged_artifact frankenphp \
  "$FRANKENPHP_UPSTREAM_VERSION" \
  "$FRANKENPHP_ARTIFACT_VERSION" \
  "$FRANKENPHP_SOURCE_URL" \
  "$FRANKENPHP_SOURCE_SHA256" \
  "$FRANKENPHP_MINIMUM_PV_VERSION" \
  "$FRANKENPHP_PV_BUILD_REVISION" \
  "$PHP_EXPECTED_EXTENSIONS" \
  "$PHP_OPTIONAL_EXTENSIONS" \
  --source-input frankenphp "$FRANKENPHP_SOURCE_URL" "$FRANKENPHP_SOURCE_SHA256" \
  --source-input php "$PHP_SOURCE_URL" "$PHP_SOURCE_SHA256"

publish_artifact php "$PHP_ARTIFACT_VERSION"
publish_artifact frankenphp "$FRANKENPHP_ARTIFACT_VERSION"

cat "$inputs"
printf '%s\n' "$OUT_DIR/php-$PHP_ARTIFACT_VERSION-$PLATFORM.tar.gz"
printf '%s\n' "$OUT_DIR/frankenphp-$FRANKENPHP_ARTIFACT_VERSION-$PLATFORM.tar.gz"
