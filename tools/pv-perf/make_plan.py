#!/usr/bin/env python3
"""Seed isolated real PV fixtures and check commands before timing them.

Build native `pv-perf` and `pv-perf-target` and the real release PV first.
No daemon, network, resource downloads, DNS or certificate setup is involved.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

from bench_process import digest, run_owned


STEERING_ENV = ["PHPRC", "PHP_INI_SCAN_DIR", "COMPOSER_HOME", "COMPOSER_CACHE_DIR"]


def execute(argv: list[str], *, environment: dict | None = None,
            cwd: str | None = None, expected_exit: int = 0) -> bytes:
    result = run_owned(argv, env=environment, cwd=cwd, timeout=30)
    if result.returncode != expected_exit:
        raise RuntimeError(f"fixture command {argv} exited {result.returncode}: {result.stderr.decode(errors='replace')}")
    return result.stdout


def make_plan(worker: Path, pv: Path, fixture_root: Path, projects: int,
              extension: bool, smoke: bool = False) -> tuple[dict, dict]:
    target = worker.with_name("pv-perf-target")
    for executable in [worker, pv, target]:
        if not executable.is_file():
            raise FileNotFoundError(executable)
    info = json.loads(execute([str(worker), "seed", str(fixture_root), str(projects),
                               str(target), str(pv)]))
    fixture_root = Path(info["root"])
    (fixture_root / ".pv-perf-fixture").write_text("pv-perf-fixture-v1\n")
    if extension:
        execute([str(worker), "overlay", info["root"]])
    execute([str(worker), "verify", info["root"]])
    environment = os.environ.copy()
    for key in STEERING_ENV:
        environment.pop(key, None)
    environment.update({"HOME": info["home"], "NO_COLOR": "1", "LC_ALL": "C", "TZ": "UTC"})
    probe = json.loads(execute([str(pv), "shim:php", "--pv-perf-probe"],
                              environment=environment, cwd=info["query"]))
    if (Path(probe["executable"]).resolve() != Path(info["php_target"]).resolve()
            or Path(probe["cwd"]).resolve() != Path(info["query"]).resolve()
            or probe["arguments"] != ["--pv-perf-probe"]):
        raise RuntimeError("real PHP shim selected the wrong target/cwd/arguments")
    expected_etc = str(Path(info["home"]) / ".pv/resources/php/8.4/etc")
    expected_scan = expected_etc + "/conf.d"
    if extension:
        expected_scan += os.pathsep + str(Path(info["home"]) / ".pv/config/php-runtimes/8.4+redis/conf.d")
    if (probe["environment"].get("PHPRC") != expected_etc
            or probe["environment"].get("PHP_INI_SCAN_DIR") != expected_scan):
        raise RuntimeError("PHP shim selected the wrong ini or extension environment")
    wrapper_probe = json.loads(execute([info["php_wrapper"], "--pv-perf-probe"],
                                      environment=environment, cwd=info["query"]))
    if wrapper_probe != probe:
        raise RuntimeError("installed shell wrapper and direct shim dispatch differ")
    # A successful marker is insufficient: verify exit-code propagation too.
    for argv in [[str(pv), "shim:php"], [info["php_wrapper"]]]:
        execute(argv + ["--pv-perf-exit=23"], environment=environment,
                cwd=info["query"], expected_exit=23)
    base = {"cwd": info["query"], "env": {"HOME": info["home"], "NO_COLOR": "1",
                                            "LC_ALL": "C", "TZ": "UTC"},
            "unset_env": STEERING_ENV, "cache_state": "process-cold-os-warm",
            "timeout_seconds": 15}
    direct_environment = dict(base["env"])
    direct_environment.update({key: value for key, value in probe["environment"].items()
                               if value is not None})
    marker = "PV_PERF_TARGET_OK\n"
    cases = [
        dict(base, name="php/direct-native-target", argv=[info["php_target"], "-v"],
             env=direct_environment, expected_stdout=marker),
        dict(base, name="php/pv-shim-dispatch", argv=[str(pv), "shim:php", "-v"],
             expected_stdout=marker),
        dict(base, name="php/installed-shell-wrapper", argv=[info["php_wrapper"], "-v"],
             expected_stdout=marker),
    ]
    composer_probe = json.loads(execute([str(pv), "shim:composer", "--pv-perf-probe"],
                                       environment=environment, cwd=info["query"]))
    composer_phar = str(Path(info["home"]) / ".pv/resources/composer/2/releases/2.8.1-pv1/composer.phar")
    if (Path(composer_probe["executable"]).resolve() != Path(info["php_target"]).resolve()
            or composer_probe["arguments"] != [composer_phar, "--pv-perf-probe"]
            or Path(composer_probe["cwd"]).resolve() != Path(info["query"]).resolve()
            or composer_probe["environment"].get("COMPOSER_HOME") != str(Path(info["home"]) / ".pv/composer")):
        raise RuntimeError("Composer shim target/argument/cwd/environment contract differs")
    composer_env = composer_probe["environment"]
    if (composer_env.get("PHPRC") != expected_etc or composer_env.get("PHP_INI_SCAN_DIR") != expected_scan
            or composer_env.get("COMPOSER_CACHE_DIR") != str(Path(info["home"]) / ".pv/composer/cache")
            or (composer_env.get("PATH") or "").split(os.pathsep)[:2] != [
                str(Path(info["home"]) / ".pv/bin"), str(Path(info["home"]) / ".pv/composer/vendor/bin")]):
        raise RuntimeError("Composer shim ini/cache/PATH environment differs")
    if json.loads(execute([info["composer_wrapper"], "--pv-perf-probe"],
                          environment=environment, cwd=info["query"])) != composer_probe:
        raise RuntimeError("Composer installed wrapper differs from direct dispatch")
    composer_environment = dict(base["env"])
    composer_environment.update({key: value for key, value in composer_probe["environment"].items()
                                 if value is not None})
    cases.extend([
        dict(base, name="composer/direct-native-target", argv=[info["php_target"], composer_phar, "--version"],
             env=composer_environment, expected_stdout=marker),
        dict(base, name="composer/pv-shim-dispatch", argv=[str(pv), "shim:composer", "--version"],
             expected_stdout=marker),
        dict(base, name="composer/installed-shell-wrapper", argv=[info["composer_wrapper"], "--version"],
             expected_stdout=marker),
    ])
    expected_project = json.loads(execute([str(worker), "resolve", info["root"], info["query"], "production"]))
    for backend in ["production", "rw", "ro", "ancestors", "json"]:
        cases.append(dict(base, name=f"state/process-{backend}",
                          argv=[str(worker), "resolve", info["root"], info["query"], backend],
                          expected_json=expected_project))
    # First-use state initialization is distinct from cold disk/page-cache behavior.
    reset = [str(Path(sys.executable).resolve()), str(Path(__file__).with_name("reset_case.py").resolve()),
             "--root", info["root"]]
    execute(reset)
    cold_environment = dict(environment, HOME=str(fixture_root / "cold-home"))
    first_json = json.loads(execute([str(pv), "list", "--json"],
                                   environment=cold_environment, cwd=info["query"]))
    if first_json != {"projects": []}:
        raise RuntimeError("fresh-home list must return no registered projects")
    cases.append(dict(base, name="list/first-use-state-initialization",
                      argv=[str(pv), "list", "--json"],
                      env=dict(base["env"], HOME=str(fixture_root / "cold-home")),
                      pre_each=[{"argv": reset}], expected_json=first_json,
                      cache_state="fresh-pv-state-os-warm", samples=30, warmups=1))
    if extension:
        # Keep these in a separate plan/run: resetting one shared overlay during
        # the other cases would contaminate the warm-overlay comparison.
        overlay_case = dict(base, name="php/first-use-overlay", argv=[str(pv), "shim:php", "-v"],
                            pre_each=[{"argv": [str(worker), "reset-overlay", info["root"]]}],
                            expected_stdout=marker, cache_state="missing-overlay-os-warm",
                            samples=2 if smoke else 30, warmups=1)
        (fixture_root / "overlay-first-use-plan.json").write_text(json.dumps(
            {"metadata": {"fixture": info, "state": "missing overlay before each sample",
                          "purpose": "correctness_smoke" if smoke else "benchmark"},
             "cases": [overlay_case]}, indent=2) + "\n")
    metadata = {"fixture": info, "native_target_sha256": digest(target), "pv_sha256": digest(pv),
                "worker_sha256": digest(worker), "snapshot_sha256": digest(Path(info["snapshot"])),
                "php_probe": probe, "composer_probe": composer_probe,
                "db_inspection": json.loads(execute([str(worker), "inspect", info["root"]])),
                "extensions": ["redis"] if extension else [],
                "purpose": "correctness_smoke" if smoke else "benchmark",
                "state_comparison": "Frozen fixture, identical full ProjectRecord projections; no writers.",
                "php_comparison": "Native stand-in measures PV dispatch, not PHP or Composer engine startup."}
    if smoke:
        for case in cases:
            case.update(samples=2, warmups=1)
    return info, {"metadata": metadata, "cases": cases}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, required=True)
    parser.add_argument("--pv", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--projects", type=int, default=32)
    parser.add_argument("--redis", action="store_true")
    parser.add_argument("--smoke", action="store_true",
                        help="check every case with 2 samples and 1 warmup, not a performance run")
    arguments = parser.parse_args()
    info, plan = make_plan(arguments.worker.resolve(), arguments.pv.resolve(),
                           arguments.fixture.resolve(), arguments.projects, arguments.redis,
                           arguments.smoke)
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(json.dumps(plan, indent=2) + "\n")
    (Path(info["root"]) / "fixture.json").write_text(json.dumps(info, indent=2) + "\n")


if __name__ == "__main__":
    main()
