#!/bin/sh
set -eu

artifact_root=$1
caddy_binary="$artifact_root/bin/caddy"
expected_version=${PV_UPSTREAM_VERSION:-2.11.4}
pid=
tmp_dir=

die() {
  printf '%s\n' "Caddy smoke failed: $*" >&2
  exit 43
}

need() {
  command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

available_port() {
  python3 - <<'PY'
import socket

with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
    sock.bind(("127.0.0.1", 0))
    print(sock.getsockname()[1])
PY
}

actual_caddy_version() {
  "$caddy_binary" version | awk '
    {
      for (field_index = 1; field_index <= NF; field_index++) {
        version = $field_index
        if (version ~ /^v?[0-9]+[.][0-9]+[.][0-9]+$/) {
          sub(/^v/, "", version)
          print version
          exit
        }
      }
    }
  '
}

print_caddy_log() {
  if [ -n "$caddy_log" ] && [ -s "$caddy_log" ]; then
    printf '%s\n' "Caddy output:" >&2
    sed 's/^/  /' "$caddy_log" >&2
  fi
}

stop_caddy() {
  if ! kill -0 "$pid" 2>/dev/null; then
    wait "$pid" 2>/dev/null || true
    return 0
  fi

  if kill -TERM "$pid" 2>/dev/null; then
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
      if ! kill -0 "$pid" 2>/dev/null; then
        wait "$pid" 2>/dev/null || true
        return 0
      fi
      sleep 0.1
    done
  elif ! kill -0 "$pid" 2>/dev/null; then
    wait "$pid" 2>/dev/null || true
    return 0
  fi

  printf '%s\n' "Caddy did not stop after TERM; sending KILL" >&2
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  if kill -0 "$pid" 2>/dev/null; then
    print_caddy_log
    printf '%s\n' "Caddy smoke failed: could not reap the server" >&2
    return 1
  fi
  return 0
}

# Invoked by the EXIT trap below.
# shellcheck disable=SC2329
cleanup() {
  exit_status=$?
  cleanup_status=0
  if [ -n "$pid" ]; then
    if ! stop_caddy; then
      cleanup_status=1
    fi
    pid=
  fi
  if [ -n "$tmp_dir" ]; then
    if ! rm -rf "$tmp_dir"; then
      cleanup_status=1
    fi
    tmp_dir=
  fi
  if [ "$cleanup_status" -ne 0 ]; then
    printf '%s\n' "Caddy smoke failed: cleanup did not complete reliably" >&2
    [ "$exit_status" -ne 0 ] || exit_status=44
  fi
  exit "$exit_status"
}

[ -x "$caddy_binary" ] || die "missing executable bin/caddy in $artifact_root"
[ "$expected_version" = "2.11.4" ] || die "expected Caddy smoke version 2.11.4, got $expected_version"

need awk
need curl
need grep
need mktemp
need python3
need sed
need sleep

actual_version=$(actual_caddy_version)
[ "$actual_version" = "$expected_version" ] || die "version mismatch: expected $expected_version, got ${actual_version:-<unknown>}"

"$caddy_binary" list-modules | grep -Fx 'http.handlers.reverse_proxy' >/dev/null ||
  die "missing reverse proxy module"

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/pv-caddy-smoke.XXXXXX")
storage_dir="$tmp_dir/storage"
config_path="$tmp_dir/Caddyfile"
caddy_log="$tmp_dir/caddy.log"
trap cleanup 0

https_port=$(available_port)
mkdir -p "$storage_dir"
cat >"$config_path" <<EOF
{
	admin off
	persist_config off
	auto_https disable_redirects
	skip_install_trust
	storage file_system {
		root "$storage_dir"
	}
}

https://127.0.0.1:$https_port {
	tls internal
	respond /health "pv-caddy" 200
}
EOF

"$caddy_binary" validate --config "$config_path" --adapter caddyfile
"$caddy_binary" run --config "$config_path" --adapter caddyfile >"$caddy_log" 2>&1 &
pid=$!

for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
  if [ "$(curl --fail --silent --insecure "https://127.0.0.1:$https_port/health")" = "pv-caddy" ]; then
    stop_caddy
    pid=
    exit 0
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    print_caddy_log
    die "Caddy exited before the HTTPS health check passed"
  fi
  sleep 0.2
done

print_caddy_log
die "HTTPS health check did not become ready"
