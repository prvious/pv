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
OPENSSL_VERSION=3.5.7
OPENSSL_SOURCE_URL=${PV_MYSQL_OPENSSL_SOURCE_URL:-"https://github.com/openssl/openssl/releases/download/openssl-$OPENSSL_VERSION/openssl-$OPENSSL_VERSION.tar.gz"}
OPENSSL_SOURCE_SHA256=${PV_MYSQL_OPENSSL_SOURCE_SHA256:-a8c0d28a529ca480f9f36cf5792e2cd21984552a3c8e4aa11a24aa31aeac98e8}
BOOST_SOURCE_URL=${PV_MYSQL_BOOST_SOURCE_URL:-"https://archives.boost.io/release/1.77.0/source/boost_1_77_0.tar.bz2"}
BOOST_SOURCE_SHA256=${PV_MYSQL_BOOST_SOURCE_SHA256:-fc9f85fc030e233142908241af7a846e60630aa7388de9a5fafb1f3a26840854}
DEPLOYMENT_TARGET=13.0
recipe_dir="$ROOT/release/artifacts/recipes/mysql"

need cargo
need cmake
need curl
need dirname
need find
need git
need make
need perl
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
[ -x "$BISON_EXECUTABLE" ] || die "Bison executable not found: $BISON_EXECUTABLE"

copy_install_tree() {
  install_dir=$1
  root_dir=$2

  fido="$install_dir/lib/plugin/authentication_fido_client.so"
  if [ -L "$fido" ] && [ ! -e "$fido" ]; then
    rm "$fido"
  fi
  cp -RpL "$install_dir" "$root_dir"
  for binary in mysqld mysql mysqladmin; do
    [ -x "$root_dir/bin/$binary" ] || die "MySQL artifact missing bin/$binary"
  done
  case "$PLATFORM" in
    darwin-arm64 | darwin-amd64)
      rewrite_macho_install_names "$root_dir" "$install_dir" "$OPENSSL_PREFIX"
      pv_recipe_ad_hoc_sign_macho_tree "$root_dir"
      for binary in mysqld mysql mysqladmin; do
        validate_macho_binary "$root_dir/bin/$binary" "$PLATFORM" "$DEPLOYMENT_TARGET"
      done
      if [ -d "$root_dir/lib" ]; then
        find "$root_dir/lib" -type f \( -name '*.dylib' -o -name '*.so' \) | while IFS= read -r library; do
          validate_macho_binary "$library" "$PLATFORM" "$DEPLOYMENT_TARGET"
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
  set -- "$@" --source-input openssl "$OPENSSL_SOURCE_URL" "$OPENSSL_SOURCE_SHA256"
  if [ "$PV_TRACK" = "8.0" ]; then
    set -- "$@" --source-input boost "$BOOST_SOURCE_URL" "$BOOST_SOURCE_SHA256"
  fi
  write_record "$@"
}

rm -rf "$work_dir"
mkdir -p "$work_dir" "$OUT_DIR"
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
download_source "$source_archive" "$PV_SOURCE_URL" "$PV_SOURCE_SHA256"
source_dir=$(extract_source MySQL "$source_archive" "$source_extract_dir")
if [ "$PV_TRACK" = "8.0" ]; then
  download_source "$boost_source_archive" "$BOOST_SOURCE_URL" "$BOOST_SOURCE_SHA256"
  BOOST_PREFIX=$(extract_source Boost "$boost_source_archive" "$boost_source_extract_dir")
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
    if [ "$PV_UPSTREAM_VERSION" = "9.7.0" ]; then
      # MySQL's tag_plain.h uses std::is_trivial_v without including <type_traits>.
      export CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }-include type_traits"
    fi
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
