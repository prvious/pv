"""Behavioral regression tests for the harness, using synthetic workers only.

These results validate error handling. They are not PV performance measurements.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

import bench_concurrent
import bench_process


class SyntheticWorker:
    """Model the two legal committed outputs and controlled worker failures."""

    def __init__(self, *, ignore_measured_writes=False, reader_output=None):
        self.track = "8.4"
        self.writes = 0
        self.calls = 0
        self.ignore_measured_writes = ignore_measured_writes
        self.reader_output = reader_output
        self.lock = threading.Lock()

    def __call__(self, argv, **kwargs):
        with self.lock:
            self.calls += 1
            if argv[1] == "write-track":
                self.writes += 1
                if self.writes <= 3 or not self.ignore_measured_writes:
                    self.track = argv[-1]
            output = json.dumps({"id": "synthetic-project", "path": "/synthetic/project",
                                 "desired_php_track": self.track,
                                 "php_extensions": ["redis"],
                                 "updated_at": str(self.calls)}).encode()
            if (argv[1] == "resolve" and self.reader_output is not None
                    and threading.current_thread() is not threading.main_thread()):
                output = self.reader_output
            return subprocess.CompletedProcess(argv, 0, output, b"synthetic diagnostic")


class ConcurrentTests(unittest.TestCase):
    def run_experiment(self, worker, *, mixed=True):
        with mock.patch.object(bench_concurrent, "run_owned", side_effect=worker):
            return bench_concurrent.experiment(
                "/synthetic/worker", {"root": "/synthetic", "query": "/synthetic/project"},
                readers=1, requests=2, mixed=mixed, deadline_seconds=30,
            )

    def test_zero_exit_writer_must_acknowledge_requested_state(self):
        result = self.run_experiment(SyntheticWorker(ignore_measured_writes=True))
        # An even number of silently ignored writes leaves the final state at
        # 8.4, so the final read alone cannot detect the missed 8.5 update.
        self.assertTrue(result["final_read_after_write_valid"])
        self.assertEqual(result["writer_summary"]["errors"], 1)
        self.assertFalse(result["eligible_for_comparison"])
        self.assertIsNone(result["requests_per_second"])
        self.assertNotIn("median_ns", result["writer_summary"])

    def test_valid_writes_allow_only_the_audit_timestamp_to_change(self):
        result = self.run_experiment(SyntheticWorker())
        self.assertTrue(result["eligible_for_comparison"])
        self.assertEqual(result["reader_summary"]["errors"], 0)
        self.assertEqual(result["writer_summary"]["errors"], 0)
        self.assertTrue(result["final_read_after_write_valid"])

    def test_malformed_or_incomplete_project_is_recorded_with_diagnostics(self):
        wrong_extensions = json.dumps({"id": "synthetic-project", "path": "/synthetic/project",
                                       "desired_php_track": "8.4", "php_extensions": []}).encode()
        for output in (b"[]", b"null", b"{", b'{"id":"synthetic-project"}', wrong_extensions):
            with self.subTest(output=output):
                result = self.run_experiment(SyntheticWorker(reader_output=output), mixed=False)
                self.assertFalse(result["eligible_for_comparison"])
                self.assertEqual(result["reader_summary"]["errors"], 2)
                for row in result["raw"]:
                    self.assertEqual(row["exit_code"], 0)
                    self.assertEqual(row["stdout"], output.decode())
                    self.assertEqual(row["stderr"], "synthetic diagnostic")

    def test_primary_and_cleanup_failures_are_both_saved(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixture = root / "fixture.json"
            fixture.write_text(json.dumps({"root": str(root), "query": str(root)}))
            output = root / "results"
            argv = ["bench_concurrent.py", "--worker", sys.executable,
                    "--fixture", str(fixture), "--output", str(output), "--readers", "1"]
            with (mock.patch.object(sys, "argv", argv),
                  mock.patch.object(bench_concurrent, "machine_metadata", return_value={}),
                  mock.patch.object(bench_concurrent, "experiment", side_effect=RuntimeError("primary failure")),
                  mock.patch.object(bench_concurrent, "get_json", side_effect=RuntimeError("cleanup failure"))):
                self.assertEqual(bench_concurrent.main(), 1)
            self.assertEqual(json.loads((output / "failure.json").read_text()), {
                "error": "RuntimeError: primary failure", "cleanup_error": "RuntimeError: cleanup failure",
            })
            self.assertEqual(json.loads((output / "summary.json").read_text()), [])


@unittest.skipUnless(os.name == "posix", "benchmark process groups require macOS or Linux")
class ProcessTests(unittest.TestCase):
    def test_frozen_json_requires_full_projection_equality(self):
        expected = {"id": "synthetic-project", "path": "/synthetic/project",
                    "desired_php_track": "8.4", "php_extensions": ["redis"], "updated_at": "before"}
        observed = dict(expected, updated_at="after")
        case = {"argv": [str(Path(sys.executable).resolve()), "-c",
                         "import sys; print(sys.argv[1])", json.dumps(observed)],
                "expected_json": expected}
        result = bench_process.run_case(case)
        self.assertFalse(result["valid"])
        self.assertEqual(result["reason"], "json_mismatch")
        self.assertEqual(json.loads(result["stdout"]), observed)
        self.assertFalse(bench_process.summarize([result])["eligible_for_comparison"])

    def test_timeout_kills_owned_descendant_pipe_holder_and_retains_output(self):
        child = 'import time; print("descendant-ready", flush=True); time.sleep(8)'
        parent = ("import subprocess, sys, time; "
                  f"subprocess.Popen([sys.executable, '-c', {child!r}]); "
                  "print('parent-ready', flush=True); "
                  "print('timeout diagnostic', file=sys.stderr, flush=True); time.sleep(8)")
        started = time.monotonic()
        result = bench_process.run_case({"argv": [str(Path(sys.executable).resolve()), "-c", parent],
                                         "timeout_seconds": 1})
        elapsed = time.monotonic() - started
        self.assertFalse(result["valid"])
        self.assertTrue(result["censored"])
        self.assertEqual(result["reason"], "timeout")
        self.assertIn("descendant-ready", result["stdout"])
        self.assertIn("timeout diagnostic", result["stderr"])
        # This is a harness cleanup deadline, not a performance threshold for PV.
        # Killing only the parent would wait for the 8-second descendant sleep.
        self.assertLess(elapsed, 6)


if __name__ == "__main__":
    unittest.main()
