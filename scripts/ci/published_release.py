"""Install published PV downloads and check the resulting machine on disposable RC runners."""

import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[2]
RECIPES = ROOT / "release/artifacts/recipes"
HOME = Path.home() / ".pv"
PV = HOME / "bin/pv"
CPU = "arm64" if platform.machine() in ("arm64", "aarch64") else "amd64"
TARGET = f"{platform.system().lower()}-{CPU}"


def run(*command, **options):
    print("+", *command, flush=True)
    subprocess.run(command, check=True, **options)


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
    return report["managed_resources"]


def resource_catalog(inputs):
    catalog = json.loads((inputs / "resources.json").read_text())
    return {entry["name"]: entry for entry in catalog["resources"]}


def smoke_resources(inputs, beta):
    resources = resource_catalog(inputs)
    app_version = version(beta["version"])
    tracks = {}
    # Ask PV to choose the actual build, including the matching PHP pair.
    for name, resource in resources.items():
        for track in resource["tracks"]:
            versions = {
                asset["artifact_version"]: asset["upstream_version"]
                for asset in track["artifacts"]
                if asset["platform"] in (TARGET, "any") and not asset.get("revoked")
                and version(asset.get("minimum_pv_version", "0.0.0")) <= app_version
            }
            if not versions:
                continue
            tracks[name, track["name"]] = versions
            if track["name"] != resource["default_track"] and name != "frankenphp":
                run(PV, f"{name}:install", track["name"])

    installed = {(item["resource"], item["track"]): item for item in verify_beta(inputs, beta)}
    assert installed.keys() == tracks.keys(), f"unexpected tracks: {installed.keys() ^ tracks.keys()}"
    php = Path(installed["php", resources["php"]["default_track"]]["current_artifact_path"]) / "bin/php"
    extensions = (inputs / "php-extensions").read_text().strip()
    for (name, track), item in installed.items():
        hook = "php" if name == "frankenphp" else name
        environment = dict(
            os.environ,
            PV_UPSTREAM_VERSION=tracks[name, track][item["current_artifact_version"]],
            PV_EXPECTED_EXTENSIONS=extensions,
            PV_COMPOSER_SMOKE_PHP=str(php),
            PV_POSTGRES_PLATFORM=TARGET,
            PV_POSTGRES_EXTENSION_CATALOG=str(RECIPES / f"postgres/catalogs/{track}.txt"),
        )
        run("sh", RECIPES / hook / "smoke.sh", item["current_artifact_path"],
            env=environment, timeout=180)


def version(text):
    return tuple(map(int, text.split(".")))


def verify_project():
    body = subprocess.check_output([
        "curl", "--noproxy", "*", "--fail", "--silent", "--show-error",
        "--retry", "30", "--retry-delay", "1", "--retry-all-errors", "--max-time", "5",
        "https://pv-upgrade.test/",
    ])
    assert body == b"upgrade-ok", "the linked project did not serve its PHP response"


def wait_for(label, check, seconds=120):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(1)
    raise RuntimeError(f"{label} timed out after {seconds}s")


def wait_for_services(label, inputs):
    php_track = resource_catalog(inputs)["php"]["default_track"]
    wait_for(label, lambda: https_ready(php_track))


def https_ready(php_track):
    result = subprocess.run(["curl", "--noproxy", "*", "--fail", "--silent", "--show-error",
                             "--max-time", "5", "https://pv-acceptance.test/"],
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    if result.returncode:
        return False
    try:
        body = json.loads(result.stdout)
    except json.JSONDecodeError:
        return False
    assert body["php"].startswith(f"{php_track}."), f"expected PHP {php_track}, got {body['php']}"
    assert {"pdo_mysql", "pdo_pgsql", "redis"} <= set(body["extensions"])
    if not (body["redis"] and body["mailpit"] and body["rustfs"]):
        return False
    print(json.dumps(body, indent=2), flush=True)
    return True


def test_services(inputs):
    project = Path.home() / "pv-acceptance"
    (project / "public").mkdir(parents=True)
    shutil.copyfile(ROOT / "scripts/ci/release-project.yml", project / "pv.yml")
    shutil.copyfile(ROOT / "scripts/ci/release-project.php", project / "public/index.php")
    run(PV, "link", project, "--hostname", "pv-acceptance.test")
    wait_for_services("system-trusted HTTPS and resources", inputs)
    wildcard = subprocess.check_output([
        "curl", "--noproxy", "*", "-fsS", "--max-time", "10", "https://tenant.pv-acceptance.test/",
    ])
    assert json.loads(wildcard)["host"] == "tenant.pv-acceptance.test"
    redirect = subprocess.check_output([
        "curl", "--noproxy", "*", "-sSI", "--max-time", "10", "http://pv-acceptance.test/",
    ])
    assert b"https://pv-acceptance.test/" in redirect


def main(inputs):
    if HOME.exists() or HOME.is_symlink():
        raise SystemExit("Published RC checks require a fresh disposable user")
    beta = json.loads((inputs / "app.json").read_text())
    installer = ["bash", inputs / "install", "--yes", "--no-path"]
    run(*installer, "--channel", "beta", "--no-setup")
    verify_install(beta)
    run(PV, "uninstall", "--prune", "--force")
    assert not HOME.exists(), "uninstall before setup left state behind"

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
    smoke_resources(inputs, beta)
    test_services(inputs)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
