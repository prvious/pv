#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "$(dirname "$0")/../common.sh"

artifact_root=$1
mysqld="$artifact_root/bin/mysqld"
mysql="$artifact_root/bin/mysql"
mysqladmin="$artifact_root/bin/mysqladmin"

for executable in "$mysqld" "$mysql" "$mysqladmin"; do
  [ -x "$executable" ] || {
    printf '%s\n' "missing executable $executable" >&2
    exit 42
  }
done

need mktemp
need python3

tmpdir=$(mktemp -d)
datadir="$tmpdir/data"
socket_path="$tmpdir/mysql.sock"
pid_file="$tmpdir/mysqld.pid"
port=$(available_port)
server_pid=

trap 'if [ -n "$server_pid" ]; then "$mysqladmin" --protocol=tcp --host=127.0.0.1 --port="$port" --user=root shutdown >/dev/null 2>&1 || true; wait "$server_pid" 2>/dev/null || true; fi; rm -rf "$tmpdir"' 0 1 2 3 15

"$mysqld" \
  --no-defaults \
  --initialize-insecure \
  --basedir="$artifact_root" \
  --datadir="$datadir" \
  --log-error="$tmpdir/init.err"

"$mysqld" \
  --no-defaults \
  --basedir="$artifact_root" \
  --datadir="$datadir" \
  --socket="$socket_path" \
  --port="$port" \
  --bind-address=127.0.0.1 \
  --pid-file="$pid_file" \
  --mysqlx=OFF \
  --log-error="$tmpdir/mysqld.err" &
server_pid=$!

for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
  if "$mysqladmin" --protocol=tcp --host=127.0.0.1 --port="$port" --user=root ping >/dev/null 2>&1; then
    "$mysql" --protocol=tcp --host=127.0.0.1 --port="$port" --user=root --execute='SELECT 1' >/dev/null
    case "${PV_UPSTREAM_VERSION:-}:$(uname -s)" in
      9.7.*:Linux)
        # The static curl provider must retain both shipped telemetry modules.
        "$mysql" --protocol=tcp --host=127.0.0.1 --port="$port" --user=root \
          --plugin-dir="$artifact_root/lib/plugin" --telemetry-client \
          -e "INSTALL COMPONENT 'file://component_telemetry'; UNINSTALL COMPONENT 'file://component_telemetry';"
        ;;
    esac
    "$mysqladmin" --protocol=tcp --host=127.0.0.1 --port="$port" --user=root shutdown
    wait "$server_pid"
    server_pid=
    exit 0
  fi
  sleep 1
done

printf '%s\n' "MySQL smoke failed to become ready; log follows:" >&2
if [ -f "$tmpdir/mysqld.err" ]; then
  cat "$tmpdir/mysqld.err" >&2
fi
exit 44
