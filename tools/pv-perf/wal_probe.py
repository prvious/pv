#!/usr/bin/env python3
"""Correctness probe for PV's WAL lifecycle; never a performance benchmark.

All writes and writable-open/drop cycles use the real Rust pv-perf worker.
Python's system SQLite supplies only explicitly read-only observers. File sizes
are not disk-I/O byte counters, and worker elapsed times are diagnostic only.
Use a disposable fixture: this probe toggles its selected track and restores 8.4.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import platform
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

from bench_process import run_owned


class ProbeFailure(RuntimeError):
    pass


def file_state(path: Path) -> dict:
    try:
        information = path.stat()
    except FileNotFoundError:
        return {"exists": False, "size_bytes": None}
    return {"exists": True, "size_bytes": information.st_size}


class Probe:
    def __init__(self, worker: Path, fixture: dict, expect_persistent: bool):
        self.worker = worker.resolve(strict=True)
        self.root = Path(fixture["root"]).resolve(strict=True)
        self.database = Path(fixture["database"]).resolve(strict=True)
        self.query = fixture["query"]
        if not self.database.is_relative_to(self.root):
            raise ProbeFailure("fixture database must be inside its disposable root")
        self.expect_persistent = expect_persistent
        self.connections: list[sqlite3.Connection] = []
        self.report = {
            "kind": "wal_correctness_probe",
            "performance_measurement": False,
            "expect_persistent_wal": expect_persistent,
            "worker": str(self.worker),
            "worker_sha256": hashlib.sha256(self.worker.read_bytes()).hexdigest(),
            "fixture": fixture,
            "observer_python": sys.version,
            "observer_sqlite_version": sqlite3.sqlite_version,
            "observer_sqlite_note": "System SQLite, not necessarily PV's bundled SQLite version.",
            "platform": platform.platform(),
            "timing_note": "Command durations are diagnostics, not benchmark samples or speed assertions.",
            "file_size_note": "stat sizes in bytes, not bytes read from disk or checkpoint progress counters.",
            "phases": [],
            "commands": [],
            "checks": [],
            "passed": False,
        }

    def check(self, name: str, condition: bool, observed=None, expected=None) -> None:
        self.report["checks"].append({
            "name": name, "passed": condition, "observed": observed, "expected": expected,
        })
        if not condition:
            raise ProbeFailure(name)

    def phase(self, name: str, **extra) -> dict:
        record = {
            "name": name,
            "files": {
                "database": file_state(self.database),
                "wal": file_state(Path(str(self.database) + "-wal")),
                "shm": file_state(Path(str(self.database) + "-shm")),
            },
            **extra,
        }
        self.report["phases"].append(record)
        return record

    def expect_quiescent(self, phase: dict) -> None:
        if not self.expect_persistent:
            return  # Baseline records observed deletion/retention; no head-only invariant.
        files = phase["files"]
        valid = (files["wal"]["exists"] and files["wal"]["size_bytes"] == 0
                 and files["shm"]["exists"])
        self.check(phase["name"] + ": persistent sidecars and empty WAL", valid, files,
                   "WAL exists with zero bytes; SHM exists")

    def command(self, operation: str, *arguments: str) -> dict:
        argv = [str(self.worker), operation, str(self.root), *arguments]
        started = time.perf_counter_ns()
        record = {"argv": argv}
        try:
            completed = run_owned(argv, timeout=30)
            record.update(exit_code=completed.returncode,
                          stdout=completed.stdout.decode(errors="replace")[:4096],
                          stderr=completed.stderr.decode(errors="replace")[:4096])
        except (subprocess.TimeoutExpired, OSError) as error:
            record.update(exit_code=None, error=f"{type(error).__name__}: {error}")
            if isinstance(error, subprocess.TimeoutExpired):
                record.update(stdout=(error.output or b"").decode(errors="replace")[:4096],
                              stderr=(error.stderr or b"").decode(errors="replace")[:4096])
            raise
        finally:
            record["diagnostic_elapsed_ns"] = time.perf_counter_ns() - started
            self.report["commands"].append(record)
        self.check(operation + ": worker succeeded", completed.returncode == 0,
                   completed.returncode, 0)
        output = json.loads(completed.stdout)
        self.check(operation + ": returned a project", isinstance(output, dict),
                   type(output).__name__, "object")
        return output

    def write(self, track: str) -> dict:
        result = self.command("write-track", self.query, track)
        self.check("writer acknowledges " + track, result.get("desired_php_track") == track,
                   result.get("desired_php_track"), track)
        return result

    def observe(self) -> sqlite3.Connection:
        # Never use immutable=1: this database changes while the observer is alive.
        connection = sqlite3.connect(self.database.as_uri() + "?mode=ro", uri=True,
                                     isolation_level=None, timeout=0.25)
        self.connections.append(connection)
        cursor = connection.execute("PRAGMA journal_mode")
        rows = cursor.fetchall()
        cursor.close()
        self.check("fixture uses WAL", rows == [("wal",)], rows, [["wal"]])
        return connection

    def track(self, connection: sqlite3.Connection, project_path: str) -> str:
        # Fetch all rows and finalize the statement. Only explicit BEGIN should
        # keep a snapshot pinned; an accidentally live cursor would invalidate
        # the intended idle-connection control.
        cursor = connection.execute(
            "SELECT desired_php_track FROM projects WHERE path = ?", (project_path,),
        )
        rows = cursor.fetchall()
        cursor.close()
        self.check("observer found one project", len(rows) == 1, len(rows), 1)
        return rows[0][0]

    def fresh_sees(self, track: str, backend: str = "production") -> dict:
        output = self.command("cycle", self.query, backend)
        self.check("fresh " + backend + " sees " + track,
                   output.get("desired_php_track") == track,
                   output.get("desired_php_track"), track)
        return output

    def run(self) -> None:
        normalized = self.write("8.4")
        project_path = normalized["path"]
        # Capture before opening Python: a new observer can itself affect the
        # presence of SQLite's sidecars on the pre-PR baseline.
        self.expect_quiescent(self.phase("quiescent_after_real_writer_drop"))

        idle = self.observe()
        self.check("idle observer initially sees 8.4", self.track(idle, project_path) == "8.4")
        self.check("idle observer has no explicit transaction", not idle.in_transaction)
        self.phase("idle_read_only_connection_retained")
        self.write("8.5")
        self.expect_quiescent(self.phase("writer_dropped_with_idle_read_only_connection"))
        self.check("idle reader sees next committed state", self.track(idle, project_path) == "8.5")
        self.fresh_sees("8.5")
        idle.close()
        self.connections.remove(idle)
        self.phase("idle_observer_closed")

        self.write("8.4")
        self.expect_quiescent(self.phase("normalized_before_snapshot"))
        pinned = self.observe()
        pinned.execute("BEGIN").close()
        original = self.track(pinned, project_path)  # BEGIN alone does not pin a snapshot.
        self.check("snapshot initially sees 8.4", original == "8.4", original, "8.4")
        self.check("explicit snapshot is active", pinned.in_transaction)
        self.phase("begin_plus_select_pins_snapshot", observed_track=original)

        self.write("8.5")
        blocked = self.phase("writer_dropped_while_snapshot_pinned")
        wal = blocked["files"]["wal"]
        self.check("pinned reader prevents WAL truncation",
                   wal["exists"] and wal["size_bytes"] > 0, wal,
                   "WAL exists and contains the committed update")
        self.check("pinned reader still sees old state", self.track(pinned, project_path) == "8.4")
        self.fresh_sees("8.5")
        self.phase("old_snapshot_and_fresh_worker_agree_with_isolation")

        pinned.execute("COMMIT").close()
        self.check("snapshot transaction released", not pinned.in_transaction)
        self.phase("snapshot_released_read_only_connection_still_open")
        # Explicitly use RW, even when production now chooses RO. The PR's Drop
        # hook must get a later writable close to retry its best-effort checkpoint.
        self.fresh_sees("8.5", backend="rw")
        self.expect_quiescent(self.phase("later_writable_open_drop_catches_up"))
        self.check("released observer sees new state", self.track(pinned, project_path) == "8.5")
        pinned.close()
        self.connections.remove(pinned)
        self.phase("all_observers_closed")
        self.fresh_sees("8.5", backend="rw")
        self.expect_quiescent(self.phase("final_quiescent_writable_drop"))
        self.report["passed"] = True

    def cleanup(self) -> None:
        for connection in self.connections:
            connection.close()
        self.connections.clear()
        try:
            self.write("8.4")
            self.report["restored_track"] = "8.4"
        except Exception as error:
            self.report["cleanup_error"] = f"{type(error).__name__}: {error}"
            self.report["passed"] = False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True, help="seed metadata JSON file")
    parser.add_argument("--output", type=Path, required=True, help="diagnostic JSON file")
    parser.add_argument("--expect-persistent-wal", action="store_true",
                        help="assert PR 522's persistent-sidecar/empty-quiescent-WAL invariants")
    arguments = parser.parse_args()
    fixture = json.loads(arguments.fixture.read_text())
    probe = Probe(arguments.worker, fixture, arguments.expect_persistent_wal)
    try:
        probe.run()
    except Exception as error:
        probe.report["error"] = f"{type(error).__name__}: {error}"
    finally:
        probe.cleanup()
        arguments.output.parent.mkdir(parents=True, exist_ok=True)
        arguments.output.write_text(json.dumps(probe.report, indent=2) + "\n")
    return 0 if probe.report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
