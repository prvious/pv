#!/usr/bin/env python3
"""Optional privileged, dedicated-runner-only kernel-cache eviction.

Never called by the default workflow. Run outside the measured interval.
This evicts Linux page/dentry/inode caches, not SSD/controller caches; record
the cold state as 'kernel-cache-eviction-requested', and keep a separate series.
"""
import argparse
import os
import sys
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--disposable-dedicated-runner", action="store_true", required=True)
    parser.parse_args()
    if not sys.platform.startswith("linux") or os.geteuid() != 0:
        parser.error("requires a privileged, disposable dedicated Linux runner")
    os.sync()
    Path("/proc/sys/vm/drop_caches").write_text("3\n")


if __name__ == "__main__":
    main()
