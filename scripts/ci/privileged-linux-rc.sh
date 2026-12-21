#!/usr/bin/env bash
set -euo pipefail

mkdir -p "$PV_RC_EVIDENCE_DIR"
docker build -f scripts/linux/test.Dockerfile --build-arg BASE="$BASE" -t pv-linux-acceptance .

# The disposable Ubuntu runner's executable policy also attaches inside Fedora.
if [[ $BASE == fedora:* && -f /etc/apparmor.d/unix-chkpwd ]]; then
  sudo apparmor_parser --remove /etc/apparmor.d/unix-chkpwd
fi

docker run -d --name pv-linux-acceptance --privileged --cgroupns=private \
  --tmpfs /run --tmpfs /run/lock --tmpfs /tmp:exec \
  --mount "type=bind,src=$GITHUB_WORKSPACE,dst=/src,readonly" \
  --mount "type=bind,src=$RUNNER_TEMP/beta,dst=/inputs,readonly" \
  --mount "type=bind,src=$PV_RC_EVIDENCE_DIR,dst=/evidence" pv-linux-acceptance

cleanup() {
  if [ "$?" -ne 0 ]; then
    docker logs pv-linux-acceptance > "$PV_RC_EVIDENCE_DIR/container.log" 2>&1 || true
    docker exec pv-linux-acceptance journalctl -b --no-pager > "$PV_RC_EVIDENCE_DIR/system-journal.log" 2>&1 || true
  fi
  docker exec pv-linux-acceptance chown -R "$(id -u):$(id -g)" /evidence || true
  docker rm -f pv-linux-acceptance
}
trap cleanup EXIT

docker exec -i pv-linux-acceptance bash -seux <<'GUEST' 2>&1 | tee "$PV_RC_EVIDENCE_DIR/support-gate.log"
for attempt in $(seq 1 60); do
  [ -S /run/dbus/system_bus_socket ] && break
  sleep 1
done
# Preserve the Docker upstream nameserver for the public download host.
upstream=$(grep -m1 "^nameserver " /etc/resolv.conf | cut -d" " -f2)
mkdir -p /etc/systemd/resolved.conf.d
printf "[Resolve]\nDNS=%s\n" "$upstream" > /etc/systemd/resolved.conf.d/docker.conf
printf "nameserver 127.0.0.53\n" > /etc/resolv.conf
systemctl restart systemd-resolved.service
if [ -f /usr/lib/systemd/system/NetworkManager.service ]; then systemctl start NetworkManager; fi
loginctl enable-linger dev
systemctl start user@1000.service
chown dev:dev /evidence
systemd-run --wait --pipe --collect --unit=pv-linux-acceptance --uid=dev \
  --property=KillMode=control-group --property=RuntimeMaxSec=4200 --property=TimeoutStopSec=10 \
  --working-directory=/src --setenv=HOME=/home/dev --setenv=SHELL=/bin/bash \
  --setenv=XDG_RUNTIME_DIR=/run/user/1000 --setenv=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus \
  --setenv=PV_ACCEPTANCE_INPUT_DIR=/inputs \
  --setenv=PV_ACCEPTANCE_EVIDENCE_DIR=/evidence python3 scripts/ci/linux_acceptance.py
GUEST
