"""Run the Linux support gate on a disposable machine as its ordinary test user."""

import json
import os
from pathlib import Path
import shutil
import subprocess

from published_release import wait_for, wait_for_services


ROOT = Path(__file__).resolve().parents[2]
HOME = Path.home()
PV_HOME = HOME / ".pv"
INPUTS = Path(os.environ["PV_ACCEPTANCE_INPUT_DIR"])
EVIDENCE = Path(os.environ["PV_ACCEPTANCE_EVIDENCE_DIR"])
PV = PV_HOME / "bin/pv"
PORTS_SETTING = Path("/etc/sysctl.d/99-pv-ports.conf")
UNPRIVILEGED_PORT_START = Path("/proc/sys/net/ipv4/ip_unprivileged_port_start")
DNS_UNIT = Path("/etc/systemd/system/pv-dns.service")


def run(label, *command, timeout=120):
    print(f"Checking {label}", flush=True)
    log_path = EVIDENCE / f"{label}.log"
    with log_path.open("wb") as output:
        result = subprocess.run(command, timeout=timeout,
                                stdout=output, stderr=subprocess.STDOUT, check=False)
    if result.returncode:
        raise RuntimeError(f"{label} failed ({result.returncode}); see {label}.log")
    return log_path.read_text()


def runtime_pids():
    records = {}
    for path in (PV_HOME / "run").rglob("*.json"):
        record = json.loads(path.read_text())
        if "pid" in record and "command" in record:
            pid = record["pid"]
            assert Path(f"/proc/{pid}/exe").exists(), f"runtime is absent: {path}"
            records[str(path.relative_to(PV_HOME))] = pid
    assert len(records) >= 7, "expected Gateway, PHP and all five resources"
    return records


def reconciliation_ready(previous_jobs):
    jobs = json.loads(run("jobs-after-restart", str(PV), "jobs", "--json"))["jobs"]
    new_jobs = [job for job in jobs if job["scope"] == "system" and job["id"] not in previous_jobs]
    for job in new_jobs:
        assert job["status"] != "failed", f"restart reconciliation failed: {job['error']}"
    return bool(new_jobs) and all(job["status"] == "succeeded" for job in new_jobs)


def pv_processes():
    processes = []
    for path in Path("/proc").glob("[0-9]*/exe"):
        try:
            executable = os.readlink(path)
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
        if executable.startswith(str(PV_HOME) + "/"):
            processes.append(path.parent.name)
    return processes


def install():
    # Docker starts a container's network namespace at 0; a distribution starts at 1024.
    run("unprivileged-ports-default", "sudo", "-n", "sh", "-c",
        f"echo 1024 > {UNPRIVILEGED_PORT_START}")
    run("published-release", "python3", str(ROOT / "scripts/ci/published_release.py"),
        str(INPUTS), timeout=2400)


def test_domain_resolves():
    result = subprocess.run(["getent", "ahostsv4", "probe.test"], stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, check=False)
    return result.returncode == 0 and "127.0.0.1" in result.stdout


def dns_repaired():
    return DNS_UNIT.exists() and test_domain_resolves()


def unprivileged_port_start():
    return UNPRIVILEGED_PORT_START.read_text().strip()


def system_acceptance():
    run("helper-active", "systemctl", "is-active", "pv-helper.socket")
    assert PORTS_SETTING.read_text() == "# Managed by PV\nnet.ipv4.ip_unprivileged_port_start=80\n"
    assert unprivileged_port_start() == "80"
    run("dns-active", "systemctl", "is-active", "pv-dns.service")
    assert "127.0.0.1" in run("getaddrinfo", "getent", "ahostsv4", "probe.test")
    run("resolved-query", "resolvectl", "query", "probe.test")
    run("daemon-active", "systemctl", "--user", "is-active", "pv-daemon.service")
    trust = run("browser-trust", "certutil", "-d", f"sql:{HOME / '.pki/nssdb'}", "-L")
    assert "PV Local Development CA " in trust and "C,," in trust
    run("doctor", str(PV), "doctor", "--json")
    before = runtime_pids()
    previous_jobs = {job["id"] for job in json.loads(
        run("jobs-before-restart", str(PV), "jobs", "--json"))["jobs"]}
    run("daemon-restart", str(PV), "daemon:restart")
    wait_for("restart reconciliation", lambda: reconciliation_ready(previous_jobs))
    wait_for_services("HTTPS after daemon restart", INPUTS)
    assert runtime_pids() == before, "daemon restart replaced a managed runtime"
    # The daemon's health tick, every 30 s, puts PV's DNS routing back.
    run("dns-unit-stop", "sudo", "-n", "systemctl", "stop", "pv-dns.service")
    run("dns-unit-delete", "sudo", "-n", "rm", "-f", str(DNS_UNIT))
    run("dns-unit-reload", "sudo", "-n", "systemctl", "daemon-reload")
    wait_for("DNS repaired by the daemon", dns_repaired, 40)
    run("daemon-disable", str(PV), "daemon:disable", timeout=60)
    run("enable-after-stop", str(PV), "daemon:enable", timeout=300)
    wait_for_services("resources after stop", INPUTS)
    previous = runtime_pids()
    manager = f"user@{os.getuid()}.service"
    run("logout", "sudo", "-n", "systemctl", "stop", manager)
    wait_for("all PV processes stopped at logout", lambda: not pv_processes(), 30)
    run("login", "sudo", "-n", "systemctl", "start", manager)
    wait_for_services("resources after login", INPUTS)
    assert runtime_pids() != previous, "login did not recreate stopped runtimes"
    public_ca = "".join((PV_HOME / "certificates/ca.pem").read_text().splitlines()[1:-1])
    run("uninstall", str(PV), "uninstall", "--prune", "--force", timeout=180)
    assert not PV_HOME.exists(), "PV home remains after prune"
    assert not pv_processes(), "PV processes remain after uninstall"
    for path in ["/usr/local/libexec/pv", "/var/lib/pv", "/run/pv-helper.sock", "/var/log/pv-helper.err.log",
                 str(HOME / ".config/systemd/user/pv-daemon.service")]:
        assert not Path(path).exists(), f"PV installation remains: {path}"
    for directory in ["/etc/systemd/system", "/run/systemd/system"]:
        assert not list(Path(directory).rglob("pv-*.service")), "PV service remains"
        assert not list(Path(directory).rglob("pv-*.socket")), "PV socket remains"
    assert not PORTS_SETTING.exists(), "PV's port setting remains"
    assert unprivileged_port_start() == "1024"
    for directory in ["/usr/local/share/ca-certificates", "/etc/pki/ca-trust/source/anchors"]:
        assert not list(Path(directory).glob("pv-local-ca-*")), "PV CA anchor remains"
    for bundle in ["/etc/ssl/certs/ca-certificates.crt",
                   "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem"]:
        if Path(bundle).exists():
            assert public_ca not in "".join(Path(bundle).read_text().split()), "PV CA remains trusted"
    assert "pv0" not in run("links-after-uninstall", "ip", "-j", "link", "show")
    trust = run("browser-after-uninstall", "certutil", "-d", f"sql:{HOME / '.pki/nssdb'}", "-L")
    assert "PV Local Development CA " not in trust


def main():
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    try:
        run("user-manager", "systemctl", "--user", "show-environment")
        run("resolved-active", "systemctl", "is-active", "systemd-resolved.service")
        install()
        system_acceptance()
    except Exception:
        if (PV_HOME / "logs").is_dir():
            shutil.copytree(PV_HOME / "logs", EVIDENCE / "pv-logs", dirs_exist_ok=True)
        raise
    print("Linux support gate passed", flush=True)


if __name__ == "__main__":
    main()
