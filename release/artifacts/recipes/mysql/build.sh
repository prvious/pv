#!/bin/sh
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../../../.." && pwd)
# shellcheck source=/dev/null
. "$ROOT/release/artifacts/recipes/common.sh"

TRACK=${PV_RECIPE_TRACK:-8.4}
PLATFORM=${PV_RECIPE_PLATFORM:-darwin-arm64}
OUT_DIR=${PV_ARTIFACT_OUT_DIR:-"$ROOT/release/artifacts/out"}
RECORD_DIR=${PV_ARTIFACT_RECORD_DIR:-"$ROOT/release/artifacts/records"}
PV_COMMIT=${PV_COMMIT:-}
BUILD_RUN_ID=${PV_BUILD_RUN_ID:-local-mysql}
BUILD_JOBS=${PV_BUILD_JOBS:-}
BISON_EXECUTABLE=${PV_MYSQL_BISON_EXECUTABLE:-}
OPENSSL_PREFIX=${PV_MYSQL_OPENSSL_PREFIX:-}
OPENSSL_VERSION=${PV_MYSQL_OPENSSL_VERSION:-3.5.7}
OPENSSL_SOURCE_URL=${PV_MYSQL_OPENSSL_SOURCE_URL:-"https://github.com/openssl/openssl/releases/download/openssl-$OPENSSL_VERSION/openssl-$OPENSSL_VERSION.tar.gz"}
OPENSSL_SOURCE_SHA256=${PV_MYSQL_OPENSSL_SOURCE_SHA256:-a8c0d28a529ca480f9f36cf5792e2cd21984552a3c8e4aa11a24aa31aeac98e8}
BOOST_PREFIX=${PV_MYSQL_BOOST_PREFIX:-}
BOOST_SOURCE_URL=${PV_MYSQL_BOOST_SOURCE_URL:-"https://archives.boost.io/release/1.77.0/source/boost_1_77_0.tar.bz2"}
BOOST_SOURCE_SHA256=${PV_MYSQL_BOOST_SOURCE_SHA256:-fc9f85fc030e233142908241af7a846e60630aa7388de9a5fafb1f3a26840854}
DEPLOYMENT_TARGET=13.0
recipe_dir="$ROOT/release/artifacts/recipes/mysql"
MYSQL_97_APPLECLANG_PATCH="$recipe_dir/patches/mysql-9.7.0-appleclang-parse-options.patch"

need cargo
need cmake
need curl
need dirname
need find
need git
need make
need patch
need perl
need readlink
need tar

case "$PLATFORM" in
  darwin-arm64 | darwin-amd64) need brew ;;
  linux-amd64 | linux-arm64)
    need cc
    need file
    need patchelf
    need readelf
    [ "$(uname -s)" = Linux ] || die "Linux MySQL artifacts require a native Linux runner"
    [ "$(uname -m)" = "$(expected_arch_for_platform "$PLATFORM")" ] || die "MySQL runner architecture does not match $PLATFORM"
    export LC_ALL=C
    ;;
  *) die "unsupported MySQL artifact platform: $PLATFORM" ;;
esac

if [ -z "$PV_COMMIT" ]; then
  PV_COMMIT=$(git -C "$ROOT" rev-parse HEAD)
fi

if [ -z "$BUILD_JOBS" ]; then
  BUILD_JOBS=$(cpu_count 2>/dev/null || printf '%s\n' 2)
fi

if [ -z "$BISON_EXECUTABLE" ]; then
  case "$PLATFORM" in
    darwin-arm64 | darwin-amd64)
      BISON_PREFIX=$(brew --prefix bison 2>/dev/null || true)
      if [ -z "$BISON_PREFIX" ] || [ ! -x "$BISON_PREFIX/bin/bison" ]; then
        brew install bison
        BISON_PREFIX=$(brew --prefix bison)
      fi
      BISON_EXECUTABLE="$BISON_PREFIX/bin/bison"
      ;;
    linux-amd64 | linux-arm64)
      BISON_EXECUTABLE=$(command -v bison) || die "Bison executable not found"
      ;;
  esac
fi
[ -x "$BISON_EXECUTABLE" ] || die "Bison executable not found: $BISON_EXECUTABLE"

download_source() {
  source_archive=$1
  source_url=$2
  source_sha256=$3

  mkdir -p "$(dirname "$source_archive")"
  curl -L --fail --show-error --silent \
    --retry 3 --retry-delay 2 --retry-all-errors \
    --connect-timeout 20 --max-time 1200 \
    "$source_url" -o "$source_archive"
  require_sha256 "$source_archive" "$source_sha256"
}

extract_source() {
  source_name=$1
  source_archive=$2
  source_extract_dir=$3

  rm -rf "$source_extract_dir"
  mkdir -p "$source_extract_dir"
  case "$source_archive" in
    *.tar.bz2 | *.tbz2) tar -xjf "$source_archive" -C "$source_extract_dir" ;;
    *) tar -xzf "$source_archive" -C "$source_extract_dir" ;;
  esac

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

apply_mysql_source_patches() {
  source_dir=$1

  case "$PLATFORM:$PV_UPSTREAM_VERSION" in
    darwin-*:9.7.0)
      # AppleClang 15 rejects MySQL's single-option aggregate initialization.
      patch -d "$source_dir" -p1 <"$MYSQL_97_APPLECLANG_PATCH"
      ;;
  esac
}

copy_install_tree() {
  install_dir=$1
  root_dir=$2

  mkdir -p "$root_dir"
  tar -cf - -C "$install_dir" . | tar -xf - -C "$root_dir"
  find "$root_dir" -type l -exec sh -c '
    for path do
      target=$(readlink "$path") || exit 1
      case "$target" in
        /*) source=$target ;;
        *) source=$(dirname "$path")/$target ;;
      esac
      if [ ! -e "$source" ]; then
        case "$path" in
          */lib/plugin/authentication_fido_client.so)
            rm "$path" || exit 1
            continue
            ;;
        esac
        printf "%s\n" "broken MySQL install symlink: $path -> $target" >&2
        exit 1
      fi
      tmp=$path.pv-copy.$$
      rm "$path" || exit 1
      cp -p "$source" "$tmp" || exit 1
      mv "$tmp" "$path" || exit 1
    done
  ' sh {} +
  find "$root_dir" -type f -links +1 -exec sh -c '
    for path do
      tmp=$path.pv-copy.$$
      cp -p "$path" "$tmp" || exit 1
      mv "$tmp" "$path" || exit 1
    done
  ' sh {} +
  for binary in mysqld mysql mysqladmin; do
    [ -x "$root_dir/bin/$binary" ] || die "MySQL artifact missing bin/$binary"
  done
  case "$PLATFORM" in
    darwin-arm64 | darwin-amd64)
      rewrite_macho_install_names "$root_dir" "$install_dir" "$OPENSSL_PREFIX"
      pv_recipe_ad_hoc_sign_macho_tree "$root_dir"
      for binary in mysqld mysql mysqladmin; do
        pv_recipe_validate_macho_binary "$root_dir/bin/$binary" "$PLATFORM" "$DEPLOYMENT_TARGET"
      done
      if [ -d "$root_dir/lib" ]; then
        find "$root_dir/lib" -type f \( -name '*.dylib' -o -name '*.so' \) | while IFS= read -r library; do
          pv_recipe_validate_macho_binary "$library" "$PLATFORM" "$DEPLOYMENT_TARGET"
        done
      fi
      ;;
    linux-amd64 | linux-arm64)
      mkdir -p "$root_dir/lib"
      libraries=$(pv_recipe_openssl_library_names_for_platform "$PLATFORM")
      for library_name in $libraries; do
        cp "$OPENSSL_PREFIX/lib/$library_name" "$root_dir/lib/$library_name"
      done
      libaio=$(cc -print-file-name=libaio.so.1) || die "failed to locate builder libaio.so.1"
      [ -f "$libaio" ] || die "builder libaio.so.1 not found: $libaio"
      cp "$libaio" "$root_dir/lib/libaio.so.1"
      cp "$OPENSSL_PREFIX/LICENSE.txt" "$root_dir/OPENSSL-LICENSE"
      cp /usr/share/doc/libaio1/copyright "$root_dir/LIBAIO-NOTICE"
      cp /usr/share/common-licenses/LGPL-2.1 "$root_dir/LIBAIO-LICENSE"
      if [ "$PV_TRACK" = "9.7" ]; then
        cp "$source_dir/extra/curl/curl-8.14.1/COPYING" "$root_dir/CURL-LICENSE"
      fi
      cp /usr/share/doc/libtinfo6/copyright "$root_dir/NCURSES-LICENSE"
      pv_recipe_normalize_elf_tree "$root_dir"
      pv_recipe_validate_elf_tree "$root_dir" "$PLATFORM"
      ;;
  esac
  if [ "$PV_TRACK" = "8.4" ]; then
    cp "$source_dir/LICENSE" "$root_dir/LICENSE"
  else
    cp "$recipe_dir/LICENSE" "$root_dir/LICENSE"
  fi
  cp "$recipe_dir/NOTICE" "$root_dir/NOTICE"
}

env_file="$OUT_DIR/work/mysql-$TRACK-$PLATFORM.env"
mkdir -p "$(dirname "$env_file")"
cargo run -p pv-release -- print-recipe-env \
  --mysql "$recipe_dir/recipe.toml" \
  --resource mysql \
  --track "$TRACK" \
  --platform "$PLATFORM" >"$env_file"
# shellcheck source=/dev/null
. "$env_file"
export PV_UPSTREAM_VERSION

artifact_basename=$(artifact_basename mysql "$PV_ARTIFACT_VERSION" "$PV_PLATFORM")
work_dir="$OUT_DIR/work/$artifact_basename"
source_archive="$OUT_DIR/sources/mysql-$PV_UPSTREAM_VERSION.tar.gz"
source_extract_dir="$OUT_DIR/sources/mysql-$PV_UPSTREAM_VERSION-source"
build_dir="$work_dir/build"
install_dir="$work_dir/install"
root_dir="$work_dir/$artifact_basename"
openssl_source_archive="$OUT_DIR/sources/openssl-$OPENSSL_VERSION.tar.gz"
openssl_source_extract_dir="$OUT_DIR/sources/openssl-$OPENSSL_VERSION-source"
boost_source_archive="$OUT_DIR/sources/boost_1_77_0.tar.bz2"
boost_source_extract_dir="$OUT_DIR/sources/boost-1.77.0-source"
archive="$OUT_DIR/$artifact_basename.tar.gz"
record=$(artifact_record_path "$RECORD_DIR" mysql "$PV_TRACK" "$PV_ARTIFACT_VERSION" "$PV_PLATFORM")
object_key=$(artifact_object_key mysql "$PV_TRACK" "$PV_ARTIFACT_VERSION" "$PV_PLATFORM")
record_openssl_source_input=false
record_boost_source_input=false

write_mysql_record() {
  set -- "$record" mysql "$PV_TRACK" "$PV_UPSTREAM_VERSION" "$PV_PV_BUILD_REVISION" "$PV_PLATFORM" "$object_key" "$archive" "$PV_SOURCE_URL" "$PV_SOURCE_SHA256" release/artifacts/recipes/mysql/build.sh "$PV_COMMIT" "$BUILD_RUN_ID" "$PV_MINIMUM_PV_VERSION"
  case "$PLATFORM" in
    linux-amd64 | linux-arm64)
      set -- "$@" --license-file LICENSE --license-file OPENSSL-LICENSE --license-file LIBAIO-LICENSE --license-file NCURSES-LICENSE --notice-file NOTICE --notice-file LIBAIO-NOTICE
      if [ "$PV_TRACK" = "9.7" ]; then
        set -- "$@" --license-file CURL-LICENSE
      fi
      ;;
  esac
  if [ "$record_openssl_source_input" = true ]; then
    set -- "$@" --source-input openssl "$OPENSSL_SOURCE_URL" "$OPENSSL_SOURCE_SHA256"
  fi
  if [ "$record_boost_source_input" = true ]; then
    set -- "$@" --source-input boost "$BOOST_SOURCE_URL" "$BOOST_SOURCE_SHA256"
  fi
  write_record "$@"
}

rm -rf "$work_dir"
mkdir -p "$work_dir" "$OUT_DIR"
if [ -z "$OPENSSL_PREFIX" ]; then
  OPENSSL_PREFIX="$work_dir/openssl-$OPENSSL_VERSION"
  pv_recipe_build_openssl_dependency \
    "$OPENSSL_PREFIX" \
    "$openssl_source_archive" \
    "$openssl_source_extract_dir" \
    "$OPENSSL_SOURCE_URL" \
    "$OPENSSL_SOURCE_SHA256" \
    "$PLATFORM" \
    "$DEPLOYMENT_TARGET" \
    "$BUILD_JOBS" \
    "$OPENSSL_PREFIX/ssl"
  record_openssl_source_input=true
else
  pv_recipe_validate_openssl_prefix "$OPENSSL_PREFIX" "$PLATFORM" "$DEPLOYMENT_TARGET"
fi
download_source "$source_archive" "$PV_SOURCE_URL" "$PV_SOURCE_SHA256"
source_dir=$(extract_source MySQL "$source_archive" "$source_extract_dir")
apply_mysql_source_patches "$source_dir"
if [ "$PV_TRACK" = "8.0" ] && [ -z "$BOOST_PREFIX" ]; then
  download_source "$boost_source_archive" "$BOOST_SOURCE_URL" "$BOOST_SOURCE_SHA256"
  BOOST_PREFIX=$(extract_source Boost "$boost_source_archive" "$boost_source_extract_dir")
  record_boost_source_input=true
fi

set -- \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="$install_dir" \
  -DBISON_EXECUTABLE="$BISON_EXECUTABLE" \
  -DINSTALL_LAYOUT=STANDALONE \
  -DINSTALL_MYSQLTESTDIR= \
  -DINSTALL_STATIC_LIBRARIES=OFF \
  -DMYSQL_DATADIR="$install_dir/data" \
  -DWITH_EDITLINE=bundled \
  -DWITH_ICU=bundled \
  -DWITH_LZ4=bundled \
  -DWITH_NDB=OFF \
  -DWITH_PROTOBUF=bundled \
  -DWITH_ROUTER=OFF \
  -DWITH_SSL="$OPENSSL_PREFIX" \
  -DWITH_UNIT_TESTS=OFF \
  -DWITH_ZLIB=bundled \
  -DWITH_ZSTD=bundled
case "$PLATFORM" in
  darwin-arm64 | darwin-amd64)
    export MACOSX_DEPLOYMENT_TARGET="$DEPLOYMENT_TARGET"
    set -- "$@" -DCMAKE_OSX_DEPLOYMENT_TARGET="$DEPLOYMENT_TARGET"
    ;;
  linux-amd64 | linux-arm64)
    curses_library=$(cc -print-file-name=libtinfo.a) || die "failed to locate builder libtinfo.a"
    [ -f "$curses_library" ] || die "builder libtinfo.a not found: $curses_library"
    set -- "$@" -DWITH_NUMA=OFF -DINSTALL_PRIV_LIBDIR=lib -DCURSES_LIBRARY="$curses_library" -DWITH_TIRPC=bundled
    if [ "$PV_TRACK" = "9.7" ]; then
      set -- "$@" -DWITH_CURL=bundled
    fi
    ;;
esac
if [ "$PV_TRACK" = "8.0" ]; then
  set -- "$@" -DDOWNLOAD_BOOST=0 -DWITH_BOOST="$BOOST_PREFIX"
fi
cmake -S "$source_dir" -B "$build_dir" "$@"
cmake --build "$build_dir" --parallel "$BUILD_JOBS"
cmake --install "$build_dir" --strip

copy_install_tree "$install_dir" "$root_dir"
COPYFILE_DISABLE=1 tar -czf "$archive" -C "$work_dir" "$artifact_basename"
write_mysql_record

PV_UPSTREAM_VERSION="$PV_UPSTREAM_VERSION" \
  cargo run -p pv-release -- validate-archive --archive "$archive" --record "$record" --smoke-hook "$recipe_dir/smoke.sh"
printf '%s\n' "$archive"
