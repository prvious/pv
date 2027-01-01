#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$(dirname "$0")/../common.sh"

artifact_root=$1
postgres="$artifact_root/bin/postgres"
initdb="$artifact_root/bin/initdb"
pg_ctl="$artifact_root/bin/pg_ctl"
psql="$artifact_root/bin/psql"
pg_dump="$artifact_root/bin/pg_dump"
pg_restore="$artifact_root/bin/pg_restore"
extension_catalog=${PV_POSTGRES_EXTENSION_CATALOG:-}
admin_user=postgres
admin_password=password
platform=${PV_POSTGRES_PLATFORM:-}
deployment_target=${PV_POSTGRES_DEPLOYMENT_TARGET:-}

run_psql() (
  database=$1
  sql=$2
  PGPASSWORD="$admin_password" "$psql" \
    -X \
    -h 127.0.0.1 \
    -p "$port" \
    -U "$admin_user" \
    -d "$database" \
    -v ON_ERROR_STOP=1 \
    -qAt \
    -c "$sql"
)

wait_until_ready() {
  for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    if run_psql postgres 'SELECT 1' >/dev/null 2>"$tmpdir/select.err"; then
      return
    fi
    sleep 1
  done

  printf '%s\n' "Postgres smoke failed to become ready; log follows:" >&2
  [ ! -f "$log_file" ] || cat "$log_file" >&2
  [ ! -f "$tmpdir/select.err" ] || cat "$tmpdir/select.err" >&2
  exit 44
}

validate_packaged_macho_tree() {
  for relative_path in \
    bin/postgres bin/initdb bin/pg_ctl bin/psql bin/pg_dump bin/pg_restore \
    lib/libcrypto.3.dylib lib/libssl.3.dylib \
    lib/postgresql/pg_trgm.dylib lib/postgresql/pgcrypto.dylib \
    lib/postgresql/sslinfo.dylib lib/postgresql/vector.dylib; do
    pv_recipe_is_macho "$artifact_root/$relative_path" || die "Postgres archive missing Mach-O file $relative_path"
  done

  find "$artifact_root/bin" "$artifact_root/lib" -type f | while IFS= read -r macho; do
    pv_recipe_is_macho "$macho" || continue
    validate_macho_binary "$macho" "$platform" "$deployment_target"
    codesign --verify "$macho"
  done
}

# Invoked by the EXIT trap below.
# shellcheck disable=SC2329
cleanup() {
  status=$?
  trap - 0 1 2 3 15

  if [ "$started" = true ] && ! "$pg_ctl" -D "$datadir" -m fast stop >/dev/null; then
    printf '%s\n' "Postgres smoke cleanup failed to stop the server" >&2
    [ "$status" -ne 0 ] || status=46
  fi

  if [ "$status" -ne 0 ]; then
    [ ! -f "$log_file" ] || cat "$log_file" >&2
    printf '%s\n' "Postgres smoke files retained at $tmpdir" >&2
  else
    rm -rf "$tmpdir"
  fi
  exit "$status"
}

for executable in "$postgres" "$initdb" "$pg_ctl" "$psql"; do
  [ -x "$executable" ] || {
    printf '%s\n' "missing executable $executable" >&2
    exit 42
  }
done

need diff
need file
need find
need mktemp
need python3
[ -n "$platform" ] || die "missing PV_POSTGRES_PLATFORM for packaged artifact validation"
case "$platform" in
  darwin-arm64 | darwin-amd64)
    need codesign
    need lipo
    need otool
    [ -n "$deployment_target" ] || die "missing PV_POSTGRES_DEPLOYMENT_TARGET for packaged Mach-O validation"
    ;;
  linux-amd64 | linux-arm64) need readelf ;;
  *) die "unsupported Postgres smoke platform: $platform" ;;
esac
[ -f "$extension_catalog" ] || {
  printf '%s\n' "missing Postgres extension catalog: $extension_catalog" >&2
  exit 42
}

tmpdir=$(mktemp -d)
datadir="$tmpdir/data"
log_file="$tmpdir/postgres.log"
password_file="$tmpdir/initdb-password"
actual_available="$tmpdir/available-extensions.txt"
actual_installed="$tmpdir/installed-extensions.txt"
port=$(available_port)
started=false

trap cleanup 0 1 2 3 15

case "$platform" in
  darwin-arm64 | darwin-amd64) validate_packaged_macho_tree ;;
  linux-amd64 | linux-arm64)
    libraries=$(pv_recipe_openssl_library_names_for_platform "$platform")
    for library in $libraries; do
      [ -f "$artifact_root/lib/$library" ] || die "Postgres archive missing lib/$library"
    done
    for module in pg_trgm pgcrypto sslinfo vector; do
      [ -f "$artifact_root/lib/postgresql/$module.so" ] || die "Postgres archive missing lib/postgresql/$module.so"
    done
    pv_recipe_validate_elf_tree "$artifact_root" "$platform"
    ;;
esac

printf '%s\n' "$admin_password" >"$password_file"
"$initdb" \
  -D "$datadir" \
  --username "$admin_user" \
  --pwfile "$password_file" \
  --auth-host scram-sha-256 \
  --auth-local trust \
  --no-locale \
  --encoding UTF8 >/dev/null
rm "$password_file"
printf '%s\n' \
  "listen_addresses = '127.0.0.1'" \
  "port = $port" \
  "unix_socket_directories = ''" >"$datadir/postgresql.conf"
"$pg_ctl" -D "$datadir" -l "$log_file" start >/dev/null
started=true
wait_until_ready

run_psql postgres "CREATE TABLE restore_smoke(value text); INSERT INTO restore_smoke VALUES ('compressed round trip')" >/dev/null
(
  set -- --host=127.0.0.1 --port="$port" --username="$admin_user" --dbname=postgres --no-password
  export PGPASSWORD="$admin_password"
  "$pg_dump" "$@" --format=custom --compress=gzip:6 --table=restore_smoke --file="$tmpdir/restore.dump"
  run_psql postgres 'DROP TABLE restore_smoke' >/dev/null
  "$pg_restore" "$@" --exit-on-error "$tmpdir/restore.dump"
)

run_psql postgres 'COPY (SELECT name FROM pg_available_extensions ORDER BY name) TO STDOUT' >"$actual_available"
diff -u "$extension_catalog" "$actual_available"
run_psql postgres 'COPY (SELECT extname FROM pg_extension ORDER BY extname) TO STDOUT' >"$actual_installed"
printf '%s\n' plpgsql >"$tmpdir/expected-installed-extensions.txt"
diff -u "$tmpdir/expected-installed-extensions.txt" "$actual_installed"

while IFS= read -r extension; do
  [ "$extension" != plpgsql ] || continue
  database="smoke_$extension"
  run_psql postgres "CREATE DATABASE \"$database\"" >/dev/null
  if [ "$extension" = earthdistance ]; then
    run_psql "$database" 'CREATE EXTENSION earthdistance CASCADE' >/dev/null
  else
    run_psql "$database" "CREATE EXTENSION \"$extension\"" >/dev/null
  fi

  # These calls require the OpenSSL providers bundled with the artifact.
  if [ "$extension" = pgcrypto ]; then
    run_psql "$database" "SELECT digest('pv', 'sha256'), gen_salt('md5'),
      pgp_sym_decrypt(pgp_sym_encrypt('pv', 'secret', 'cipher-algo=aes256'), 'secret')" >/dev/null
  fi

  run_psql postgres "DROP DATABASE \"$database\"" >/dev/null
done <"$extension_catalog"

"$pg_ctl" -D "$datadir" -m fast stop >/dev/null
started=false
exit 0
