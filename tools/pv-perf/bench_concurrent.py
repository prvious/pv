#!/usr/bin/env python3
"""Concurrent independent PV state worker processes, including error outcomes.

This models bursts of CLI/shim state requests. It is NOT a persistent-daemon
throughput benchmark: each measured operation launches a fresh native worker.
No file/map cache is admitted to the mixed-writer workload.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import subprocess
import threading
import time
from pathlib import Path

from bench_process import machine_metadata, run_owned, summarize


def get_json(argv: list[str]) -> dict:
    try:
        result = run_owned(argv, timeout=30)
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"{error}: "
                           f"stdout={(error.output or b'').decode(errors='replace')[:4096]!r}; "
                           f"stderr={(error.stderr or b'').decode(errors='replace')[:4096]!r}") from error
    if result.returncode != 0:
        raise RuntimeError(f"worker command {argv} exited {result.returncode}: "
                           f"stdout={result.stdout.decode(errors='replace')[:4096]!r}; "
                           f"stderr={result.stderr.decode(errors='replace')[:4096]!r}")
    try:
        return json.loads(result.stdout)
    except ValueError as error:
        raise ValueError(f"worker command {argv} returned invalid JSON: "
                         f"stdout={result.stdout.decode(errors='replace')[:4096]!r}; "
                         f"stderr={result.stderr.decode(errors='replace')[:4096]!r}") from error


def semantic_project(project: dict) -> dict:
    # write-track legitimately updates this audit field. Keep every identity,
    # desired-state, runtime, extension and config field in the comparison.
    if (not isinstance(project, dict)
            or any(not isinstance(project.get(key), str) or not project[key] for key in ("id", "path"))):
        raise ValueError("worker must return a nonempty project object")
    return {key: value for key, value in project.items() if key != "updated_at"}


def experiment(worker: str, fixture: dict, readers: int, requests: int, mixed: bool,
               deadline_seconds: int) -> dict:
    root, query = fixture["root"], fixture["query"]
    # Normalize before each cell so prior mixed work cannot affect its fixture.
    get_json([worker, "write-track", root, query, "8.4"])
    expected = semantic_project(get_json([worker, "resolve", root, query, "production"]))
    # Only one DB-derived field changes. Record both complete legal outputs.
    get_json([worker, "write-track", root, query, "8.5"])
    alternate = semantic_project(get_json([worker, "resolve", root, query, "production"]))
    if expected.get("desired_php_track") != "8.4" or alternate.get("desired_php_track") != "8.5":
        raise ValueError("setup writes did not establish the two expected tracks")
    get_json([worker, "write-track", root, query, "8.4"])
    gate = threading.Barrier(readers + int(mixed) + 1)
    stop_at = [0]

    def participant(role: str, index: int) -> list[dict]:
        records = []
        gate.wait()
        for request in range(requests):
            if time.perf_counter_ns() >= stop_at[0]:
                records.append({"role": role, "participant": index, "request": request,
                                "valid": False, "censored": True,
                                "reason": "suite_deadline", "elapsed_ns": None})
                break
            argv = ([worker, "resolve", root, query, "production"] if role == "reader"
                    else [worker, "write-track", root, query, "8.5" if request % 2 == 0 else "8.4"])
            started = time.perf_counter_ns()
            completed = None
            try:
                completed = run_owned(argv, timeout=5)
                finished = time.perf_counter_ns()
                parsed = json.loads(completed.stdout) if completed.returncode == 0 else None
                valid = completed.returncode == 0
                if valid:
                    selected = semantic_project(parsed)
                    if role == "reader":
                        valid = selected == expected or (mixed and selected == alternate)
                    else:
                        requested = alternate if request % 2 == 0 else expected
                        valid = selected == requested
                record = {"start_ns": started, "end_ns": finished,
                          "elapsed_ns": finished - started, "valid": valid,
                          "exit_code": completed.returncode, "censored": False,
                          "reason": None if valid else "exit_or_semantic_failure"}
                if not valid:
                    record["stderr"] = completed.stderr.decode(errors="replace")[:4096]
                    record["stdout"] = completed.stdout.decode(errors="replace")[:4096]
            except (subprocess.TimeoutExpired, OSError, ValueError) as error:
                finished = time.perf_counter_ns()
                record = {"start_ns": started, "end_ns": finished,
                          "elapsed_ns": finished - started, "valid": False,
                          "censored": isinstance(error, subprocess.TimeoutExpired),
                          "reason": str(error),
                          "exit_code": completed.returncode if completed is not None else None}
                if isinstance(error, subprocess.TimeoutExpired):
                    record["stdout"] = (error.output or b"").decode(errors="replace")[:4096]
                    record["stderr"] = (error.stderr or b"").decode(errors="replace")[:4096]
                elif completed is not None:
                    record["stdout"] = completed.stdout.decode(errors="replace")[:4096]
                    record["stderr"] = completed.stderr.decode(errors="replace")[:4096]
            record.update({"role": role, "participant": index, "request": request})
            records.append(record)
        return records

    with concurrent.futures.ThreadPoolExecutor(max_workers=readers + int(mixed)) as pool:
        futures = [pool.submit(participant, "reader", index) for index in range(readers)]
        if mixed:
            futures.append(pool.submit(participant, "writer", 0))
        started = time.perf_counter_ns()
        stop_at[0] = started + deadline_seconds * 1_000_000_000
        gate.wait()
        records = [record for future in futures for record in future.result()]
        finished = time.perf_counter_ns()
    # Read-after-ack correctness: a new process must observe the final committed state.
    final_track = "8.5" if mixed and (requests - 1) % 2 == 0 else "8.4"
    expected_final = alternate if final_track == "8.5" else expected
    final_error = None
    try:
        final_valid = semantic_project(get_json(
            [worker, "resolve", root, query, "production"])) == expected_final
    except (subprocess.SubprocessError, OSError, ValueError, RuntimeError) as error:
        final_valid = False
        final_error = f"{type(error).__name__}: {error}"
    reader_rows = [row for row in records if row["role"] == "reader"]
    writer_rows = [row for row in records if row["role"] == "writer"]
    writers_with_interval = [row for row in writer_rows if "start_ns" in row]
    overlap = sum(any(reader.get("start_ns", 0) < writer["end_ns"] and
                      reader.get("end_ns", 0) > writer["start_ns"]
                      for writer in writers_with_interval) for reader in reader_rows)
    eligible = final_valid and all(row["valid"] for row in records)
    return {"readers": readers, "writers": int(mixed), "requests_per_participant": requests,
            "scope": "fresh-process request includes spawn/new session, open, resolve/write, drop, exit",
            "duration_ns": finished - started, "reader_summary": summarize(reader_rows),
            "writer_summary": summarize(writer_rows) if mixed else None,
            "read_requests_overlapping_writer_process": overlap,
            "overlap_note": "Process intervals; does not prove every lookup overlapped a transaction.",
            "requests_per_second": len(reader_rows) / ((finished - started) / 1e9) if eligible else None,
            "final_read_after_write_valid": final_valid,
            "final_read_after_write_error": final_error,
            "eligible_for_comparison": eligible,
            "raw": records}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True, help="seed metadata JSON")
    parser.add_argument("--readers", default="1,4,16")
    parser.add_argument("--requests", type=int, default=50)
    parser.add_argument("--deadline-seconds", type=int, default=120)
    parser.add_argument("--output", type=Path, required=True)
    arguments = parser.parse_args()
    counts = [int(value) for value in arguments.readers.split(",")]
    if min(counts) < 1 or arguments.requests < 1 or arguments.deadline_seconds < 1:
        parser.error("counts and deadlines must be positive")
    worker = str(arguments.worker.resolve())
    fixture = json.loads(arguments.fixture.read_text())
    arguments.output.mkdir(parents=True, exist_ok=False)
    metadata = machine_metadata({"cases": [{"argv": [worker]}], "metadata": fixture})
    (arguments.output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    results = []
    failure = {}
    try:
        for readers in counts:
            for mixed in (False, True):
                result = experiment(worker, fixture, readers, arguments.requests, mixed,
                                    arguments.deadline_seconds)
                name = f"readers-{readers}-writers-{int(mixed)}"
                (arguments.output / f"{name}.json").write_text(json.dumps(result, indent=2) + "\n")
                results.append({key: value for key, value in result.items() if key != "raw"})
    except Exception as error:
        failure["error"] = f"{type(error).__name__}: {error}"
    finally:
        # Re-export because timestamps changed even after restoring selected track.
        try:
            restored = semantic_project(get_json(
                [worker, "write-track", fixture["root"], fixture["query"], "8.4"]))
            if restored.get("desired_php_track") != "8.4":
                raise ValueError("cleanup did not restore track 8.4")
            get_json([worker, "refresh", fixture["root"]])
        except Exception as error:
            failure["cleanup_error"] = f"{type(error).__name__}: {error}"
        (arguments.output / "summary.json").write_text(json.dumps(results, indent=2) + "\n")
        if failure:
            (arguments.output / "failure.json").write_text(json.dumps(failure, indent=2) + "\n")
    return int(bool(failure) or any(not result["eligible_for_comparison"] for result in results))


if __name__ == "__main__":
    raise SystemExit(main())
