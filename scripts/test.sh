#!/bin/sh
# Runs `cargo nextest run` with the tests' temporary files on a RAM disk. Arguments go to nextest.
#
# PV syncs every file it writes to the drive. A Mac's drive completes a few hundred of those syncs
# a second however many tests are waiting, so the tests queue for it. A sync to memory returns at
# once. Other systems run nextest unchanged.
set -eu

# 4 GiB in 512-byte sectors. macOS takes the memory only as the tests fill it.
ram_disk_sectors=8388608
device=

# Invoked by the EXIT trap below.
# shellcheck disable=SC2329
cleanup() {
  [ -n "$device" ] || return 0
  # A process a test left behind can still hold a file on the disk, which stops a plain eject.
  diskutil eject "$device" >/dev/null 2>&1 ||
    { diskutil unmountDisk force "$device" >/dev/null 2>&1 && diskutil eject "$device" >/dev/null 2>&1; } ||
    printf '%s\n' "couldn't eject the tests' RAM disk; run: diskutil eject $device" >&2
}

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$(uname -s)" = Darwin ]; then
  # Tests reserve ports with lock files under the temporary directory. The RAM disk links to the
  # usual one, so a run somewhere else at the same time is never handed the same port.
  port_locks=${TMPDIR:-$(getconf DARWIN_USER_TEMP_DIR)}
  port_locks=${port_locks%/}/pv-test-ports
  mkdir -p "$port_locks"
  port_locks=$(CDPATH='' cd -- "$port_locks" && pwd)

  # macOS 27 deprecates the hdiutil form, and earlier releases have no other.
  device=$(diskutil image attach --noMount "ram://$ram_disk_sectors" 2>/dev/null ||
    hdiutil attach -nomount "ram://$ram_disk_sectors")
  device=${device%%[[:space:]]*}
  volume="pv-test-$$"
  diskutil erasevolume APFS "$volume" "$device" >/dev/null
  TMPDIR="/Volumes/$volume"
  ln -s "$port_locks" "$TMPDIR/pv-test-ports"
  export TMPDIR

  # On the RAM disk a test spends about half its time waiting for a process or a file event, so
  # twice as many tests as cores finish sooner. --test-threads still overrides this.
  NEXTEST_TEST_THREADS=${NEXTEST_TEST_THREADS:-$(($(sysctl -n hw.ncpu) * 2))}
  export NEXTEST_TEST_THREADS
fi

cargo nextest run "$@"
