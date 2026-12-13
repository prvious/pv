"""Temporary CI measurement. Usage: measure-host.py <binary to copy> <directory>..."""
import concurrent.futures
import fcntl
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

binary, directories = sys.argv[1], sys.argv[2:]
print(f"MEASURE host: {sys.platform}, {os.cpu_count()} CPUs")


def sync(fd):
    if sys.platform == "darwin":
        fcntl.fcntl(fd, fcntl.F_FULLFSYNC)
    else:
        os.fsync(fd)


def write_and_sync(path):
    start = time.perf_counter()
    fd = os.open(path, os.O_WRONLY | os.O_CREAT, 0o600)
    os.write(fd, b"x" * 200)
    sync(fd)
    os.close(fd)
    os.unlink(path)
    return (time.perf_counter() - start) * 1000


def run(path, *arguments):
    start = time.perf_counter()
    subprocess.run([path, *arguments], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return (time.perf_counter() - start) * 1000


for directory in directories:
    with tempfile.TemporaryDirectory(dir=directory) as scratch:
        serial = [write_and_sync(f"{scratch}/s{index}") for index in range(100)]
        print(
            f"MEASURE sync {directory}: 1 thread median {statistics.median(serial):.2f} ms, "
            f"{1000 / statistics.mean(serial):.0f}/s"
        )
        for threads in (4, 8):
            start = time.perf_counter()
            with concurrent.futures.ThreadPoolExecutor(threads) as pool:
                times = list(pool.map(lambda index: write_and_sync(f"{scratch}/p{threads}-{index}"), range(threads * 50)))
            elapsed = time.perf_counter() - start
            print(
                f"MEASURE sync {directory}: {threads} threads median {statistics.median(times):.2f} ms, "
                f"{len(times) / elapsed:.0f}/s total"
            )

with tempfile.TemporaryDirectory() as scratch:
    first, second = [], []
    for index in range(5):
        script = f"{scratch}/script{index}"
        with open(script, "w") as file:
            file.write(f"#!/bin/sh\n# {index} {time.time()}\nexit 0\n")
        os.chmod(script, 0o755)
        first.append(run(script))
        second.append(run(script))
    print(f"MEASURE new script: first run median {statistics.median(first):.1f} ms, second {statistics.median(second):.1f} ms")
    first, second = [], []
    for index in range(3):
        copy = f"{scratch}/copy{index}"
        shutil.copy2(binary, copy)
        first.append(run(copy, "--version"))
        second.append(run(copy, "--version"))
    size = os.path.getsize(binary) / 1e6
    print(f"MEASURE copied {size:.0f} MB binary: first run median {statistics.median(first):.1f} ms, second {statistics.median(second):.1f} ms")
