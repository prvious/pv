"""Install published PV downloads and check the resulting machine on disposable RC runners."""

import hashlib
import json
from pathlib import Path
import platform
import subprocess
import sys
from tempfile import TemporaryDirectory


HOME = Path.home() / ".pv"
PV = HOME / "bin/pv"
CPU = "arm64" if platform.machine() in ("arm64", "aarch64") else "amd64"
TARGET = f"{platform.system().lower()}-{CPU}"


def run(*command):
    print("+", *command, flush=True)
    subprocess.run(command, check=True)


def verify_install(manifest):
    asset = next(asset for asset in manifest["assets"] if asset["platform"] == TARGET)
    release = HOME / "bin/releases" / manifest["version"]
    assert PV.resolve() == release / "pv", "unexpected active app version"
    for name, download in [("pv", asset), ("pv-helper", asset["helper"])]:
        path = release / name
        assert hashlib.sha256(path.read_bytes()).hexdigest() == download["sha256"], path


def verify_beta(inputs, manifest):
    verify_install(manifest)
    report = json.loads(subprocess.check_output([PV, "update", "--check", "--json"]))
    print(json.dumps(report, indent=2), flush=True)
    assert report["app"]["status"] == "current" and report["app"]["helper"]["status"] == "current"
    assert report["app"]["latest_version"] == manifest["version"]
    assert report["managed_resources"] and all(
        resource["status"] == "current" for resource in report["managed_resources"]
    ), "installed resources differ from beta"
    catalog = (HOME / "downloads/manifest-beta.json").read_bytes()
    assert catalog == (inputs / "resources.json").read_bytes(), (
        "the catalog used by PV differs from the candidate"
    )


def verify_project():
    body = subprocess.check_output([
        "curl", "--noproxy", "*", "--fail", "--silent", "--show-error",
        "--retry", "30", "--retry-delay", "1", "--retry-all-errors", "--max-time", "5",
        "https://pv-upgrade.test/",
    ])
    assert body == b"upgrade-ok", "the linked project did not serve its PHP response"


def main(inputs):
    if HOME.exists():
        raise SystemExit("Published RC checks require a fresh disposable user")
    beta = json.loads((inputs / "app.json").read_text())
    installer = ["bash", inputs / "install", "--yes", "--no-path"]
    previous = inputs / "previous.json"
    if previous.exists():
        stable = json.loads(previous.read_text())
        if any(asset["platform"] == TARGET for asset in stable["assets"]):
            run(*installer)
            verify_install(stable)
            with TemporaryDirectory(dir=Path.home()) as project:
                public = Path(project) / "public"
                public.mkdir()
                (Path(project) / "pv.yml").write_text("root: public\n")
                (public / "index.php").write_text("<?php echo 'upgrade-ok';")
                run(PV, "link", project, "--hostname", "pv-upgrade.test")
                verify_project()
                run(PV, "update", "--channel", "beta")
                verify_beta(inputs, beta)
                verify_project()
                run(PV, "uninstall", "--prune", "--force")
            assert not HOME.exists(), "upgraded install left state behind"

    run(*installer, "--channel", "beta")
    verify_install(beta)
    run(PV, "update")
    verify_beta(inputs, beta)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
