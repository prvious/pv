#!/usr/bin/env python3
"""Time real child processes from an explicit plan; never invokes a shell.

Each sample includes spawn -> exec -> target exit -> wait/pipe collection.
Warmups warm the OS/fixture, not the address space of the next child process.
This is a proposed harness. Shipping this source does not imply PV was measured.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import random
import shutil
import signal
import statistics
import subprocess
import sys
import time
from pathlib import Path


def digest(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            hasher.update(block)
    return hasher.hexdigest()


def run_owned(argv: list[str], *, cwd: str | None = None,
              env: dict | None = None, timeout: float = 15) -> subprocess.CompletedProcess:
    """Own a fresh process group so a timed-out target cannot leave pipe holders.

    Session creation is part of every timed invocation, including direct-target
    baselines. This harness targets PV's supported macOS/Linux benchmark hosts.
    """
    if os.name != "posix":
        raise OSError("the process benchmark requires macOS or Linux")
    with subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          start_new_session=True) as process:
        try:
            stdout, stderr = process.communicate(timeout=timeout)
        except BaseException as error:
            # This group was created by this invocation; never discover targets
            # through a PID file or process-name scan.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            stdout, stderr = process.communicate()
            if isinstance(error, subprocess.TimeoutExpired):
                error.output, error.stderr = stdout, stderr
            raise
        return subprocess.CompletedProcess(argv, process.returncode, stdout, stderr)


def run_case(case: dict, *, timed: bool = True) -> dict:
    environment = os.environ.copy()
    for key in case.get("unset_env", []):
        environment.pop(key, None)
    environment.update({str(key): str(value) for key, value in case.get("env", {}).items()})
    argv = case["argv"]
    if not isinstance(argv, list) or not argv or not all(isinstance(x, str) for x in argv):
        raise ValueError("argv must be a nonempty JSON string array")
    if not Path(argv[0]).is_absolute():
        raise ValueError("argv[0] must be absolute so execution and binary hashes agree")
    started = time.perf_counter_ns()
    try:
        completed = run_owned(argv, cwd=case.get("cwd"), env=environment,
                              timeout=case.get("timeout_seconds", 15))
        elapsed = time.perf_counter_ns() - started
        valid = completed.returncode == case.get("expected_exit", 0)
        reason = None if valid else "unexpected_exit"
        # Assertions deliberately occur after stopping the timer.
        if "expected_stdout" in case and completed.stdout != case["expected_stdout"].encode():
            valid, reason = False, "stdout_mismatch"
        if "expected_json" in case:
            try:
                if json.loads(completed.stdout) != case["expected_json"]:
                    valid, reason = False, "json_mismatch"
            except (ValueError, UnicodeDecodeError):
                valid, reason = False, "invalid_json"
        record = {"elapsed_ns": elapsed if timed else None,
                  "valid": valid, "censored": False, "reason": reason,
                  "exit_code": completed.returncode,
                  "stdout_sha256": hashlib.sha256(completed.stdout).hexdigest()}
        if not valid:
            record["stdout"] = completed.stdout.decode(errors="replace")[:4096]
            record["stderr"] = completed.stderr.decode(errors="replace")[:4096]
        return record
    except subprocess.TimeoutExpired as error:
        return {"elapsed_ns": time.perf_counter_ns() - started if timed else None,
                "valid": False, "censored": True, "reason": "timeout", "exit_code": None,
                "stdout": (error.output or b"").decode(errors="replace")[:4096],
                "stderr": (error.stderr or b"").decode(errors="replace")[:4096]}
    except OSError as error:
        return {"elapsed_ns": time.perf_counter_ns() - started if timed else None,
                "valid": False, "censored": False, "reason": str(error), "exit_code": None}


def prepare(case: dict) -> None:
    for command in case.get("pre_each", []):
        setup = dict(command)
        setup.setdefault("env", case.get("env", {}))
        setup.setdefault("unset_env", case.get("unset_env", []))
        setup.setdefault("cwd", case.get("cwd"))
        record = run_case(setup, timed=False)
        if not record["valid"]:
            raise RuntimeError(f"Preparation failed for {case['name']}: {record}")


def nearest_rank(values: list[int], fraction: float) -> int:
    return sorted(values)[max(0, math.ceil(len(values) * fraction) - 1)]


def summarize(records: list[dict]) -> dict:
    failed = sum(not record["valid"] for record in records)
    summary = {"attempts": len(records), "errors": failed,
               "timeouts": sum(record.get("censored", False) for record in records),
               "eligible_for_comparison": bool(records) and failed == 0}
    # Never make failure-heavy runs look faster by discarding their failures.
    if not records or failed:
        return summary
    values = [record["elapsed_ns"] for record in records]
    summary.update({"median_ns": statistics.median(values), "minimum_ns": min(values),
                    "maximum_ns": max(values), "p95_ns": nearest_rank(values, .95)})
    if len(values) >= 1000:
        summary["p99_ns"] = nearest_rank(values, .99)
    else:
        summary["p99_ns"] = None
        summary["p99_note"] = "Not reported below 1000 individual requests."
    return summary


def machine_metadata(plan: dict) -> dict:
    executables = {}
    for case in plan["cases"]:
        candidate = case["argv"][0]
        resolved = shutil.which(candidate) or candidate
        path = Path(resolved)
        if path.is_file():
            executables[str(path.resolve())] = digest(path)
    return {"recorded_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "os": platform.platform(), "machine": platform.machine(),
            "processor": platform.processor(), "logical_cpus": os.cpu_count(),
            "python": sys.version, "executable_sha256": executables,
            "clock": vars(time.get_clock_info("perf_counter")),
            "git_sha": os.environ.get("GITHUB_SHA"),
            "github_run_id": os.environ.get("GITHUB_RUN_ID"),
            "runner_label": os.environ.get("PV_PERF_RUNNER_LABEL"),
            "plan_metadata": plan.get("metadata", {})}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=300)
    parser.add_argument("--warmups", type=int, default=20)
    parser.add_argument("--seed", type=int, default=20261201)
    arguments = parser.parse_args()
    if arguments.samples < 1 or arguments.warmups < 0:
        parser.error("samples must be positive and warmups nonnegative")
    plan = json.loads(arguments.plan.read_text())
    names = [case["name"] for case in plan["cases"]]
    if not names or len(names) != len(set(names)):
        parser.error("case names must be nonempty and unique")
    for case in plan["cases"]:
        if case.get("samples", arguments.samples) < 1 or case.get("warmups", arguments.warmups) < 0:
            parser.error("all case sample counts must be positive; warmups nonnegative")
    arguments.output.mkdir(parents=True, exist_ok=False)
    (arguments.output / "plan.json").write_text(json.dumps(plan, indent=2) + "\n")
    metadata = machine_metadata(plan)
    metadata.update({"samples_per_case_default": arguments.samples,
                     "warmups_per_case_default": arguments.warmups,
                     "order_seed": arguments.seed, "plan_sha256": digest(arguments.plan),
                     "timing_scope": "spawn with new session, target execution, exit, pipe collection, wait"})
    (arguments.output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    results = {name: [] for name in names}
    cases = plan["cases"]
    generator = random.Random(arguments.seed)
    try:
        for case in cases:
            for _ in range(case.get("warmups", arguments.warmups)):
                prepare(case)
                observed = run_case(case, timed=False)
                if not observed["valid"]:
                    raise RuntimeError(f"Warmup failed for {case['name']}: {observed}")
        counts = {case["name"]: case.get("samples", arguments.samples) for case in cases}
        with (arguments.output / "raw.jsonl").open("w") as stream:
            for block in range(max(counts.values())):
                order = [case for case in cases if block < counts[case["name"]]]
                generator.shuffle(order)
                for case in order:
                    prepare(case)
                    record = run_case(case)
                    record.update({"case": case["name"], "block": block,
                                   "cache_state": case.get("cache_state",
                                       "process-cold-os-warm" if case.get("warmups", arguments.warmups)
                                       else "new-process-cache-uncontrolled")})
                    results[case["name"]].append(record)
                    stream.write(json.dumps(record) + "\n")
                    stream.flush()
        summary = {name: summarize(records) for name, records in results.items()}
        (arguments.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        return int(any(not item["eligible_for_comparison"] for item in summary.values()))
    except Exception as error:
        (arguments.output / "failure.json").write_text(json.dumps({"error": str(error)}, indent=2) + "\n")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
