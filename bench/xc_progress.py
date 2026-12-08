#!/usr/bin/env python3
"""Compare xc's live terminal progress against --progress=never on Linux."""

import argparse
import csv
import errno
import fcntl
import os
from pathlib import Path
import random
import shlex
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

MIB = 1024 * 1024


def build_launcher(root):
    launcher = root / "waitrss"
    source_file = Path(__file__).with_name("waitrss.c").resolve()
    compiler = shlex.split(os.environ.get("CC", "cc"))
    subprocess.run([*compiler, "-O2", "-Wall", "-Wextra", "-Werror",
                    "-o", launcher, source_file], check=True)
    return launcher


def prepare(root, mib, small_files):
    """Write reproducible corpora outside the timed runs."""
    pattern = b"xc benchmark payload\n"
    repetitive = (pattern * (MIB // len(pattern) + 1))[:MIB]
    rng = random.Random(673)
    payload = root / "mixed"
    payload.mkdir()
    small = root / "small"
    small.mkdir()

    with (root / "large").open("wb") as output:
        for _ in range(mib):
            output.write(repetitive)
    with (payload / "repeated").open("wb") as flat, (payload / "random").open("wb") as noise:
        for _ in range(mib // 2):
            flat.write(repetitive)
        for _ in range(mib - mib // 2):
            noise.write(rng.randbytes(MIB))
    for index in range(small_files):
        (small / f"{index:06}").write_bytes(repetitive[:4096])

    return {"large": mib * MIB, "small": small_files * 4096, "mixed": mib * MIB}


def run(launcher, binary, root, source, archive_format, mode, columns):
    """Drain a real progress terminal and collect the child's own RSS."""
    master, slave = os.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, columns, 0, 0))
    archive = root / "out"
    stats = root / "stats"
    env = {**os.environ, "TERM": "xterm-256color", "NO_COLOR": "1"}
    env.pop("COLUMNS", None)
    first_draw = None
    captured = bytearray()
    start = time.perf_counter()
    try:
        child = subprocess.Popen(
            [launcher, stats, binary, "create", archive.name, "--format", archive_format, "--overwrite",
             "--progress", mode, source],
            cwd=root,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=slave,
        )
    except BaseException:
        os.close(master)
        raise
    finally:
        os.close(slave)

    def drain():
        nonlocal first_draw
        with os.fdopen(master, "rb", buffering=0) as terminal:
            while True:
                try:
                    chunk = terminal.read(4096)
                except OSError as error:
                    if error.errno != errno.EIO:  # Linux PTY hangup
                        raise
                    break
                if not chunk:
                    break
                if first_draw is None:
                    first_draw = time.perf_counter() - start
                captured.extend(chunk)
                del captured[:-4096]

    reader = threading.Thread(target=drain)
    reader.start()
    child.wait()
    reader.join()
    if child.returncode != 0:
        raise RuntimeError(captured.decode("utf-8", "replace"))
    if (mode == "never") != (first_draw is None):
        raise RuntimeError(f"unexpected progress output for mode {mode}")
    archive_size = archive.stat().st_size
    archive.unlink()
    elapsed, rss = stats.read_text(encoding="ascii").split()[:2]
    stats.unlink()
    return float(elapsed), int(rss), first_draw, archive_size


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/xc"))
    parser.add_argument("--mib", type=int, default=64, help="MiB in the large and mixed corpora")
    parser.add_argument("--small-files", type=int, default=4096)
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--columns", type=int, default=104)
    parser.add_argument("--format", default="tar.zst", help="xc create format")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("this benchmark requires Linux ru_maxrss and PTYs")
    if min(args.mib, args.small_files, args.repeat, args.columns) <= 0:
        parser.error("sizes, repeat count and terminal width must be positive")
    if args.columns > 65_535:
        parser.error("terminal width must fit in 16 bits")
    binary = args.binary.resolve(strict=True)

    columns = [
        "format", "case", "mode", "input_bytes", "archive_bytes", "median_seconds",
        "median_mib_per_sec", "peak_rss_kib", "median_first_progress_ms", "overhead_pct",
    ]
    writer = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    writer.writerow(columns)
    with tempfile.TemporaryDirectory(prefix="xc-bench-") as temp:
        root = Path(temp)
        launcher = build_launcher(root)
        for source, size in prepare(root, args.mib, args.small_files).items():
            run(launcher, binary, root, source, args.format, "never", args.columns)
            results = {"never": [], "auto": []}
            for index in range(args.repeat):
                order = ("never", "auto") if index % 2 == 0 else ("auto", "never")
                for mode in order:
                    results[mode].append(run(launcher, binary, root, source, args.format, mode, args.columns))
            baseline = statistics.median(sample[0] for sample in results["never"])
            for mode, samples in results.items():
                elapsed = statistics.median(sample[0] for sample in samples)
                rss = max(sample[1] for sample in samples)
                draws = [sample[2] for sample in samples if sample[2] is not None]
                sizes = {sample[3] for sample in samples}
                if len(sizes) != 1:
                    raise RuntimeError(f"archive size changed between runs: {sizes}")
                writer.writerow([
                    args.format, source, mode, size, sizes.pop(), f"{elapsed:.4f}",
                    f"{size / MIB / elapsed:.1f}", rss,
                    f"{statistics.median(draws) * 1000:.2f}" if draws else "",
                    f"{(elapsed / baseline - 1) * 100:.1f}" if mode == "auto" else "",
                ])


if __name__ == "__main__":
    main()
