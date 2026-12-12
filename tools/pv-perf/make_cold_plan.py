#!/usr/bin/env python3
"""Create an optional Linux kernel-cache eviction plan from a verified warm plan.

The eviction request happens before EVERY sample and outside its timing window.
No warmup is allowed. Results must remain in a separate hardware/cache series.
"""
import argparse
import json
import shutil
import sys
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--disposable-dedicated-runner", action="store_true", required=True)
    arguments = parser.parse_args()
    if arguments.samples < 1:
        parser.error("samples must be positive")
    sudo = shutil.which("sudo")
    if sudo is None:
        parser.error("sudo is required; do not silently substitute warm-cache measurements")
    helper = Path(__file__).with_name("evict_linux_caches.py").resolve()
    eviction = {"argv": [str(Path(sudo).resolve()), "-n", str(Path(sys.executable).resolve()),
                         str(helper), "--disposable-dedicated-runner"],
                "timeout_seconds": 60}
    original = json.loads(arguments.plan.read_text())
    keep = {"php/direct-native-target", "php/pv-shim-dispatch", "php/installed-shell-wrapper",
            "state/process-production", "state/process-json"}
    cases = []
    for case in original["cases"]:
        if case["name"] in keep:
            cases.append(dict(case, name=case["name"] + "/kernel-cache-eviction-requested",
                              pre_each=[eviction], samples=arguments.samples, warmups=0,
                              cache_state="kernel-cache-eviction-requested"))
    if len(cases) != len(keep):
        parser.error("source plan lacks one of the required cold comparison cases")
    plan = {"metadata": dict(original.get("metadata", {}),
                             cache_protocol="Linux sync + drop_caches=3 before every timed process",
                             cache_limit="Does not flush SSD/controller cache; Python launcher warms its own pages"),
            "cases": cases}
    arguments.output.write_text(json.dumps(plan, indent=2) + "\n")


if __name__ == "__main__":
    main()
