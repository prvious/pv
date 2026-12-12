#!/bin/sh
set -eu

artifact_root=$1
rustfs_binary="$artifact_root/bin/rustfs"
expected_version=${PV_UPSTREAM_VERSION:-}
pid=
tmp_dir=

need() {
  command -v "$1" >/dev/null 2>&1 || {
    printf '%s\n' "missing required command: $1" >&2
    exit 42
  }
}

available_port() {
  python3 - <<'PY'
import socket

with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
    sock.bind(("127.0.0.1", 0))
    print(sock.getsockname()[1])
PY
}

actual_rustfs_version() {
  "$rustfs_binary" --version | awk '$1 == "rustfs" { print $2; exit }'
}

# Invoked by the EXIT trap below.
# shellcheck disable=SC2329
cleanup() {
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  if [ -n "$tmp_dir" ]; then
    rm -rf "$tmp_dir"
  fi
}

wait_for_stop() {
  remaining=100
  while [ "$remaining" -gt 0 ]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || true
      pid=
      return 0
    fi
    sleep 0.1
    remaining=$((remaining - 1))
  done
  return 1
}

stop_rustfs() {
  if ! kill -0 "$pid" 2>/dev/null; then
    printf '%s\n' "RustFS smoke failed: server exited before clean shutdown" >&2
    exit 46
  fi
  kill "$pid" 2>/dev/null || {
    printf '%s\n' "RustFS smoke failed: could not request server shutdown" >&2
    exit 46
  }
  if ! wait_for_stop; then
    printf '%s\n' "RustFS smoke failed: server did not stop cleanly" >&2
    exit 46
  fi
}

[ -x "$rustfs_binary" ] || {
  printf '%s\n' "missing executable bin/rustfs in $artifact_root" >&2
  exit 42
}
[ -n "$expected_version" ] || {
  printf '%s\n' "PV_UPSTREAM_VERSION is required for RustFS smoke" >&2
  exit 42
}

need awk
need mktemp
need python3
need sleep

actual_version=$(actual_rustfs_version)
[ "$actual_version" = "$expected_version" ] || {
  printf '%s\n' "RustFS version mismatch: expected $expected_version, got ${actual_version:-<unknown>}" >&2
  exit 43
}

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/pv-rustfs-smoke.XXXXXX")
data_dir="$tmp_dir/data"
log_file="$tmp_dir/rustfs.log"
api_port=$(available_port)
console_port=$(available_port)
access_key=pvsmokeaccess
secret_key=pvsmokesecret1234567890
bucket=pv-smoke-bucket
mkdir -p "$data_dir"
trap cleanup 0

"$rustfs_binary" server \
  --address "127.0.0.1:$api_port" \
  --console-address "127.0.0.1:$console_port" \
  --access-key "$access_key" \
  --secret-key "$secret_key" \
  "$data_dir" >"$log_file" 2>&1 &
pid=$!

# A signed bucket creation also checks S3 readiness. The Ubuntu 22.04 builder's
# curl cannot sign this request with the required x-amz-content-sha256 header.
python3 - "127.0.0.1:$api_port" "$bucket" "$access_key" "$secret_key" <<'PY'
import hashlib
import hmac
import sys
import time
import urllib.request

host, bucket, access_key, secret_key = sys.argv[1:]
path = f"/{bucket}"
amz_date = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
date = amz_date[:8]
scope = f"{date}/us-east-1/s3/aws4_request"
payload_hash = hashlib.sha256(b"").hexdigest()
signed_headers = "host;x-amz-content-sha256;x-amz-date"
canonical_request = "\n".join([
    "PUT", path, "",
    f"host:{host}",
    f"x-amz-content-sha256:{payload_hash}",
    f"x-amz-date:{amz_date}", "",
    signed_headers, payload_hash,
])
request_hash = hashlib.sha256(canonical_request.encode()).hexdigest()
string_to_sign = f"AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{request_hash}"
key = ("AWS4" + secret_key).encode()
for part in scope.split("/"):
    key = hmac.digest(key, part.encode(), "sha256")
signature = hmac.digest(key, string_to_sign.encode(), "sha256").hex()
request = urllib.request.Request(f"http://{host}{path}", method="PUT", headers={
    "Authorization": (
        f"AWS4-HMAC-SHA256 Credential={access_key}/{scope}, "
        f"SignedHeaders={signed_headers}, Signature={signature}"
    ),
    "x-amz-content-sha256": payload_hash,
    "x-amz-date": amz_date,
})

for _ in range(20):
    try:
        with urllib.request.urlopen(request, timeout=3) as response:
            if 200 <= response.status < 300:
                break
            last_error = f"HTTP {response.status}"
    except OSError as error:
        last_error = error
    time.sleep(1)
else:
    print(f"RustFS bucket creation failed: {last_error}", file=sys.stderr)
    sys.exit(43)
PY

stop_rustfs
