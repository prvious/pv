#!/usr/bin/env python3
"""Reset only the disposable first-use home inside a marked perf fixture."""
import argparse
import shutil
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True)
    arguments = parser.parse_args()
    root = arguments.root.resolve(strict=True)
    marker = root / ".pv-perf-fixture"
    if not marker.is_file() or marker.read_text() != "pv-perf-fixture-v1\n":
        parser.error("refusing an unmarked fixture root")
    destination = root / "cold-home"
    if destination.is_symlink():
        parser.error("refusing a symlinked first-use home")
    if destination.exists():
        shutil.rmtree(destination)
    destination.mkdir(mode=0o700)


if __name__ == "__main__":
    main()
