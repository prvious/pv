#!/usr/bin/env bash

set -u
set +e

PV_RC_EVIDENCE_DIR="${PV_RC_EVIDENCE_DIR:-${RUNNER_TEMP:?}/pv-privileged-rc-evidence}"
mkdir -p "$PV_RC_EVIDENCE_DIR"

failure_count=0

record_blocked() {
  local label=$1
  local reason=$2
  printf 'blocked: %s\n' "$reason" > "$PV_RC_EVIDENCE_DIR/$label.status"
  printf '::error title=%s::%s\n' "$label" "$reason"
  failure_count=$((failure_count + 1))
}

record_status() {
  local label=$1
  local required=$2
  shift 2
  printf 'command: %s\n' "$*" > "$PV_RC_EVIDENCE_DIR/$label.status"
  "$@" > "$PV_RC_EVIDENCE_DIR/$label.out" 2> "$PV_RC_EVIDENCE_DIR/$label.err"
  local status=$?
  printf 'exit_status: %s\n' "$status" >> "$PV_RC_EVIDENCE_DIR/$label.status"
  if [ "$status" -ne 0 ] && [ "$required" = "required" ]; then
    printf '::error title=%s failed::exit status %s\n' "$label" "$status"
    failure_count=$((failure_count + 1))
  fi
  return "$status"
}

require_output_contains() {
  local label=$1
  local expected=$2
  if grep -Fq "$expected" "$PV_RC_EVIDENCE_DIR/$label.out"; then
    return 0
  fi
  printf 'expected: %s\n' "$expected" > "$PV_RC_EVIDENCE_DIR/$label.assertion"
  printf '::error title=%s output missing expected body::%s\n' "$label" "$expected"
  failure_count=$((failure_count + 1))
  return 1
}

collect_file() {
  local label=$1
  local path=$2
  if [ -e "$path" ]; then
    sudo sh -c 'cat "$1" > "$2" 2> "$3"' sh "$path" "$PV_RC_EVIDENCE_DIR/$label.out" "$PV_RC_EVIDENCE_DIR/$label.err"
    printf 'path: %s\nexit_status: %s\n' "$path" "$?" > "$PV_RC_EVIDENCE_DIR/$label.status"
  else
    printf 'missing: %s\n' "$path" > "$PV_RC_EVIDENCE_DIR/$label.status"
  fi
}

assert_system_ca() {
  local hashes state=absent
  [[ $PV_CA_SHA256 =~ ^[[:xdigit:]]{64}$ ]] || return 1
  hashes=$(security find-certificate -a -Z /Library/Keychains/System.keychain) || return 1
  if grep -Fxiq "SHA-256 hash: $PV_CA_SHA256" <<< "$hashes"; then
    state=present
  fi
  printf '%s %s\n' "$PV_CA_SHA256" "$state"
  [ "$state" = "$1" ]
}

PV_OPENSSL_CA=

find_pv_openssl_ca() {
  local certificate="$HOME/.pv/certificates/ca.pem"
  local hash path
  hash=$(/usr/bin/openssl x509 -in "$certificate" -noout -subject_hash) || return 1
  for path in /etc/ssl/certs/"$hash".*; do
    if [[ ${path##*.} =~ ^[0-9]+$ ]] && [ -f "$path" ] && [ ! -L "$path" ] &&
      cmp -s "$path" <(/usr/bin/openssl x509 -in "$certificate"); then
      PV_OPENSSL_CA=$path
      return 0
    fi
  done
  return 1
}

assert_pv_openssl_ca() {
  find_pv_openssl_ca || return 1
  printf '%s\n' "$PV_OPENSSL_CA"
  [ "$(stat -f '%u:%Lp' "$PV_OPENSSL_CA")" = "0:644" ]
}

# The daemon also restores the OpenSSL certificate on the existing health tick.
wait_for_pv_openssl_ca() {
  local deadline=$((SECONDS + 40))
  until find_pv_openssl_ca; do
    [ "$SECONDS" -le "$deadline" ] || return 1
    sleep 1
  done
  assert_pv_openssl_ca
}

wait_for_pv_jobs_idle() {
  local deadline=$((SECONDS + 90))
  local jobs_file="$PV_RC_EVIDENCE_DIR/jobs-idle.json"
  local jobs_error="$PV_RC_EVIDENCE_DIR/jobs-idle.err"

  while [ "$SECONDS" -le "$deadline" ]; do
    pv jobs --json > "$jobs_file" 2> "$jobs_error"
    local status=$?
    if [ "$status" -eq 0 ] && python3 -c 'import json, sys; jobs = json.load(open(sys.argv[1], encoding="utf-8")).get("jobs", []); sys.exit(0 if all(job.get("status") != "running" for job in jobs) else 1)' "$jobs_file"; then
      cat "$jobs_file"
      return 0
    fi
    sleep 2
  done

  cat "$jobs_error" >&2
  cat "$jobs_file"
  return 1
}

launch_agent_lists_gateway_sockets() {
  local printed
  printed=$(launchctl print "gui/$(id -u)/com.prvious.pv.daemon") || return 1
  printf '%s\n' "$printed"
  grep -Eq 'GatewayHttp([^s]|$)' <<< "$printed" && grep -Fq GatewayHttps <<< "$printed"
}

ROOT_PORT_80_HOLDER_PID=
ROOT_PORT_80_HOLDER_PID_FILE="$PV_RC_EVIDENCE_DIR/root-port-80-holder.pid"

# Holds 127.0.0.1:80 as root for up to 120 s and records the listener's own pid.
start_root_port_80_holder() {
  sudo python3 -c 'import os, socket, sys, time
listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
listener.bind(("127.0.0.1", 80))
listener.listen()
with open(sys.argv[1] + ".tmp", "w") as pid_file:
    pid_file.write(str(os.getpid()))
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
time.sleep(120)' "$ROOT_PORT_80_HOLDER_PID_FILE" &
  local deadline=$((SECONDS + 10))
  until [ -s "$ROOT_PORT_80_HOLDER_PID_FILE" ]; do
    [ "$SECONDS" -le "$deadline" ] || return 1
    sleep 0.2
  done
  ROOT_PORT_80_HOLDER_PID=$(cat "$ROOT_PORT_80_HOLDER_PID_FILE")
  printf 'pid: %s\n' "$ROOT_PORT_80_HOLDER_PID"
}

stop_root_port_80_holder() {
  sudo kill "$ROOT_PORT_80_HOLDER_PID"
}

gateway_failed_on_port_80() {
  pv status --json > "$PV_RC_EVIDENCE_DIR/root-holder-status.json"
  python3 -c 'import json, sys
runtimes = json.load(open(sys.argv[1], encoding="utf-8"))["runtimes"]
gateway = next(runtime for runtime in runtimes if runtime["subject"] == "gateway")
print(gateway)
sys.exit(0 if gateway["status"] == "failed" and "Port 80" in (gateway["message"] or "") else 1)' "$PV_RC_EVIDENCE_DIR/root-holder-status.json"
}

DNS_PORT_BEFORE_REPAIR=
DNS_PORT_HOLDER_PID=

record_dns_port() {
  DNS_PORT_BEFORE_REPAIR=$(pv dns:status | sed -n 's/^DNS port: \([0-9][0-9]*\)$/\1/p')
  [ -n "$DNS_PORT_BEFORE_REPAIR" ] || return 1
  printf 'port: %s\n' "$DNS_PORT_BEFORE_REPAIR"
}

resolver_port() {
  sed -n 's/^port //p' /etc/resolver/test 2>/dev/null
}

# The daemon repairs /etc/resolver/test on its next health tick, every 30 s.
wait_for_resolver_port() {
  local expected=$1
  local deadline=$((SECONDS + 40))
  until [ "$(resolver_port)" = "$expected" ]; do
    [ "$SECONDS" -le "$deadline" ] || return 1
    sleep 1
  done
  cat /etc/resolver/test
}

wait_for_moved_resolver_port() {
  local deadline=$((SECONDS + 40))
  local port
  while [ "$SECONDS" -le "$deadline" ]; do
    port=$(resolver_port)
    if [ -n "$port" ] && [ "$port" != "$DNS_PORT_BEFORE_REPAIR" ]; then
      cat /etc/resolver/test
      return 0
    fi
    sleep 1
  done
  return 1
}

# Holds PV's DNS port over TCP as the user for up to 120 s.
start_dns_port_holder() {
  python3 -c 'import socket, sys, time
listener = socket.socket()
listener.bind(("127.0.0.1", int(sys.argv[1])))
listener.listen()
time.sleep(120)' "$DNS_PORT_BEFORE_REPAIR" &
  DNS_PORT_HOLDER_PID=$!
  sleep 1
  kill -0 "$DNS_PORT_HOLDER_PID"
}

check_project_request() {
  local label=$1
  shift
  record_status "$label" required "$@" &&
    record_status "$label-response" required jq -e '.host == "pv-acceptance.test"' "$PV_RC_EVIDENCE_DIR/$label.out"
}

record_project_tls_metadata() {
  openssl x509 \
    -in "$1" \
    -noout \
    -text \
    -subject \
    -issuer \
    -startdate \
    -enddate
}

assert_project_tls_lifetime() {
  local certificate=$1
  if [ -z "$certificate" ]; then
    return 1
  fi

  LC_ALL=C python3 - "$certificate" <<'PY'
import datetime
import subprocess
import sys

output = subprocess.check_output(
    ["openssl", "x509", "-in", sys.argv[1], "-noout", "-startdate", "-enddate"],
    text=True,
)
dates = {}
for line in output.splitlines():
    name, value = line.split("=", 1)
    dates[name] = datetime.datetime.strptime(
        value.strip().rsplit(" ", 1)[0], "%b %d %H:%M:%S %Y"
    )

lifetime = dates["notAfter"] - dates["notBefore"]
print(f"lifetime_seconds={int(lifetime.total_seconds())}")
print(f"lifetime_days={lifetime.total_seconds() / 86400:.6f}")
if lifetime > datetime.timedelta(days=366):
    raise SystemExit("Project TLS certificate lifetime exceeds 366 days")
PY
}

assert_helper_installation_contract() {
  local owner_uid
  local owner_gid
  owner_uid=$(id -u) || return 1
  owner_gid=$(id -g) || return 1

  [ "$(sudo stat -f '%u:%g:%Lp' /Library/PrivilegedHelperTools/com.prvious.pv.helper)" = "0:0:755" ] || return 1
  [ "$(sudo stat -f '%u:%g:%Lp' /Library/LaunchDaemons/com.prvious.pv.helper.plist)" = "0:0:644" ] || return 1
  [ "$(sudo stat -f '%u:%g:%Lp' "/Library/Application Support/PV/helper.json")" = "0:0:644" ] || return 1
  [ "$(sudo stat -f '%u:%g:%Lp' "/Library/Application Support/PV")" = "0:0:755" ] || return 1
  [ "$(sudo stat -f '%u:%g:%Lp' /var/run/com.prvious.pv.helper.sock)" = "$owner_uid:$owner_gid:600" ] || return 1

  sudo python3 - "$owner_uid" <<'PY' || return 1
import json
import sys

with open("/Library/Application Support/PV/helper.json", encoding="utf-8") as file:
    metadata = json.load(file)

assert set(metadata) == {"owner_uid", "helper_version", "protocol_version"}
assert metadata["owner_uid"] == int(sys.argv[1])
assert isinstance(metadata["helper_version"], str) and metadata["helper_version"]
assert isinstance(metadata["protocol_version"], int) and metadata["protocol_version"] > 0
PY

  sudo python3 - "$owner_uid" "$owner_gid" <<'PY' || return 1
import plistlib
import sys

with open("/Library/LaunchDaemons/com.prvious.pv.helper.plist", "rb") as file:
    plist = plistlib.load(file)

assert set(plist) == {
    "Label", "ProgramArguments", "Sockets", "KeepAlive", "RunAtLoad", "ProcessType", "StandardErrorPath"
}
assert plist["Label"] == "com.prvious.pv.helper"
assert plist["ProgramArguments"] == [
    "/Library/PrivilegedHelperTools/com.prvious.pv.helper"
]
assert plist["KeepAlive"] is False
assert plist["RunAtLoad"] is False
assert plist["ProcessType"] == "Interactive"
assert plist["StandardErrorPath"] == "/var/log/com.prvious.pv.helper.err.log"
assert set(plist["Sockets"]) == {"Control"}
socket = plist["Sockets"]["Control"]
assert socket == {
    "SockPathName": "/var/run/com.prvious.pv.helper.sock",
    "SockPathOwner": int(sys.argv[1]),
    "SockPathGroup": int(sys.argv[2]),
    "SockPathMode": 0o600,
}
PY
}

helper_transaction_files_absent() {
  local path
  for path in \
    /Library/PrivilegedHelperTools/.com.prvious.pv.helper.candidate \
    /Library/PrivilegedHelperTools/.com.prvious.pv.helper.rollback \
    "/Library/Application Support/PV/.helper.json.candidate" \
    "/Library/Application Support/PV/.helper.json.rollback" \
    /Library/LaunchDaemons/.com.prvious.pv.helper.candidate.plist \
    /Library/LaunchDaemons/.com.prvious.pv.helper.rollback.plist
  do
    sudo test ! -e "$path" || return 1
  done
}

record_status environment evidence sw_vers
record_status sudo-preflight required sudo -n true || {
  record_blocked sudo-required "passwordless sudo is unavailable on this runner"
  exit 1
}

# The Postgres smoke hook checks the Mach-O deployment target from its recipe.
# shellcheck source=/dev/null
source release/artifacts/recipes/postgres/openssl.env
export PV_POSTGRES_DEPLOYMENT_TARGET
record_status published-release required python3 scripts/ci/published_release.py "$RUNNER_TEMP/beta" || exit 1
export PATH="$HOME/.pv/bin:$PATH"

record_status helper-executable required sudo test -x /Library/PrivilegedHelperTools/com.prvious.pv.helper
collect_file helper-launch-daemon /Library/LaunchDaemons/com.prvious.pv.helper.plist
collect_file helper-metadata "/Library/Application Support/PV/helper.json"
record_status helper-socket required sudo test -S /var/run/com.prvious.pv.helper.sock
record_status helper-launchd required sudo launchctl print system/com.prvious.pv.helper
record_status helper-installation-contract required assert_helper_installation_contract
record_status helper-replacement-bootout required sudo launchctl bootout system/com.prvious.pv.helper
record_status helper-replacement-setup required pv setup --yes --no-path
record_status helper-replacement-contract required assert_helper_installation_contract
record_status helper-replacement-transaction-cleanup required helper_transaction_files_absent
collect_file helper-stderr-log /var/log/com.prvious.pv.helper.err.log
collect_file gateway-caddyfile "$HOME/.pv/config/gateway/Caddyfile"
collect_file gateway-runtime-pid "$HOME/.pv/run/gateway.pid"
collect_file gateway-runtime-metadata "$HOME/.pv/run/gateway.json"

collect_file resolver-system /etc/resolver/test
record_status resolver-status required pv dns:status
record_status ca-status required pv ca:status
record_status openssl-ca-installed required assert_pv_openssl_ca
record_status ca-verify evidence security verify-cert -c "$HOME/.pv/certificates/ca.pem" -p ssl -L
collect_file launch-agent-plist "$HOME/Library/LaunchAgents/com.prvious.pv.daemon.plist"
record_status launch-agent-print required launch_agent_lists_gateway_sockets

record_status setup-reconciliation-idle required wait_for_pv_jobs_idle
PROJECT_TLS_CERT=$(pv project:env pv-acceptance.test --json | jq -er '.VITE_DEV_SERVER_CERT')
record_status project-tls-path required test -f "$PROJECT_TLS_CERT"
collect_file project-tls-leaf "$PROJECT_TLS_CERT"
record_status project-tls-metadata evidence record_project_tls_metadata "$PROJECT_TLS_CERT"
record_status project-tls-system-policy required security verify-cert -c "$PROJECT_TLS_CERT" -p ssl -s pv-acceptance.test -L
record_status project-tls-lifetime required assert_project_tls_lifetime "$PROJECT_TLS_CERT"
record_status status-json required pv status --json
check_project_request serve-http curl --fail --show-error --silent --location --retry 6 --retry-delay 2 --cacert "$HOME/.pv/certificates/ca.pem" http://pv-acceptance.test/
check_project_request serve-https curl --fail --show-error --silent --retry 6 --retry-delay 2 https://pv-acceptance.test/
check_project_request php-stream-https env -u SSL_CERT_FILE -u SSL_CERT_DIR php -n <<'PHP'
<?php
    $body = file_get_contents("https://pv-acceptance.test/");
    if ($body === false) { exit(1); }
    echo $body;
PHP
check_project_request php-curl-https env -u SSL_CERT_FILE -u SSL_CERT_DIR php -n <<'PHP'
<?php
    $handle = curl_init("https://pv-acceptance.test/");
    curl_setopt($handle, CURLOPT_RETURNTRANSFER, true);
    $body = curl_exec($handle);
    if ($body === false) { fwrite(STDERR, curl_error($handle)); exit(1); }
    echo $body;
PHP
if [ -n "$PV_OPENSSL_CA" ]; then
  record_status openssl-ca-deleted required sudo rm -- "$PV_OPENSSL_CA"
  record_status openssl-ca-repaired required wait_for_pv_openssl_ca
  record_status ca-untrust required pv ca:untrust
  record_status openssl-ca-untrusted required test ! -e "$PV_OPENSSL_CA"
  record_status ca-retrust required pv ca:trust
  record_status openssl-ca-retrusted required assert_pv_openssl_ca
fi
record_status daemon-restart required pv daemon:restart
record_status restart-reconciliation-idle required wait_for_pv_jobs_idle
record_status post-restart-status-json required pv status --json
check_project_request post-restart-serve-http curl --fail --show-error --silent --location --retry 6 --retry-delay 2 --cacert "$HOME/.pv/certificates/ca.pem" http://pv-acceptance.test/
check_project_request post-restart-serve-https curl --fail --show-error --silent --retry 6 --retry-delay 2 https://pv-acceptance.test/
record_status port-80-listener evidence sudo lsof -nP -iTCP:80 -sTCP:LISTEN
record_status port-443-listener evidence sudo lsof -nP -iTCP:443 -sTCP:LISTEN
record_status root-holder-daemon-disable required pv daemon:disable
record_status root-holder-start required start_root_port_80_holder
record_status root-holder-daemon-enable required pv daemon:enable
record_status root-holder-reconciliation-idle required wait_for_pv_jobs_idle
record_status root-holder-gateway-failed required gateway_failed_on_port_80
record_status root-holder-doctor evidence pv doctor
require_output_contains root-holder-doctor "pid $ROOT_PORT_80_HOLDER_PID"
record_status root-holder-stop required stop_root_port_80_holder
record_status root-holder-daemon-restart required pv daemon:restart
record_status root-holder-reconciliation-after-restart required wait_for_pv_jobs_idle
check_project_request root-holder-serve-https curl --fail --show-error --silent --retry 6 --retry-delay 2 https://pv-acceptance.test/
record_status dns-port-before-repair required record_dns_port
record_status dns-resolver-deleted required sudo rm -f /etc/resolver/test
record_status dns-resolver-repaired required wait_for_resolver_port "$DNS_PORT_BEFORE_REPAIR"
record_status dns-holder-daemon-disable required pv daemon:disable
record_status dns-holder-start required start_dns_port_holder
record_status dns-holder-daemon-enable required pv daemon:enable
record_status dns-port-moved required wait_for_moved_resolver_port
record_status dns-moved-lookup required dscacheutil -q host -a name pv-acceptance.test && require_output_contains dns-moved-lookup "ip_address: 127.0.0.1"
record_status dns-holder-stop required kill "$DNS_PORT_HOLDER_PID"
record_status update-check required pv update --check --json
record_status diagnostics required pv doctor
record_status jobs evidence pv jobs
record_status logs evidence pv logs --all

# Pruning deletes the local CA, so identify it while both copies still exist.
PV_CA_SHA256=$(/usr/bin/openssl x509 -in "$HOME/.pv/certificates/ca.pem" -noout -sha256 -fingerprint | sed 's/.*=//;s/://g')
record_status ca-keychain-installed required assert_system_ca present
record_status uninstall required pv uninstall --prune --force
record_status prune-home required test ! -e "$HOME/.pv"
collect_file resolver-after-uninstall /etc/resolver/test
record_status resolver-removed required test ! -e /etc/resolver/test
record_status ca-trust-removed required assert_system_ca absent
if [ -n "$PV_OPENSSL_CA" ]; then
  record_status openssl-ca-removed required test ! -e "$PV_OPENSSL_CA"
fi
record_status launch-agent-removed required test ! -e "$HOME/Library/LaunchAgents/com.prvious.pv.daemon.plist"
record_status helper-executable-removed required sudo test ! -e /Library/PrivilegedHelperTools/com.prvious.pv.helper
record_status helper-launch-daemon-removed required sudo test ! -e /Library/LaunchDaemons/com.prvious.pv.helper.plist
record_status helper-metadata-removed required sudo test ! -e "/Library/Application Support/PV/helper.json"
record_status helper-socket-removed required sudo test ! -e /var/run/com.prvious.pv.helper.sock
record_status helper-stderr-log-removed required sudo test ! -e /var/log/com.prvious.pv.helper.err.log
record_status helper-support-directory-removed required sudo test ! -e "/Library/Application Support/PV"

{
  printf 'failure_count=%s\n' "$failure_count"
  find "$PV_RC_EVIDENCE_DIR" -maxdepth 1 -type f -print | sort
} > "$PV_RC_EVIDENCE_DIR/summary.txt"

if [ "$failure_count" -ne 0 ]; then
  exit 1
fi
