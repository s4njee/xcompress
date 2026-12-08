#!/usr/bin/env python3
"""Sweep zstd, xz and bzip3 settings over one real directory tree.

The tree is packed once into an uncompressed tar (untimed), so every codec
reads the same byte stream and the numbers measure the codec rather than the
filesystem walk. Each setting is then timed twice through the waitrss launcher:

  archive  codec < tree.tar > tree.tar.EXT
  extract  codec -d < tree.tar.EXT > /dev/null

zstd, xz and bzip3 run as their own CLIs on many cores; xc-bzip3 is xc's
built-in single-threaded bzip3 codec.

Extraction writes to /dev/null so the decoder is measured, not the scratch
disk; every codec still verifies its own checksums while decoding.

Results are appended to a CSV, one row per setting, and settings already in
the CSV are skipped, so an interrupted sweep resumes where it stopped.
"""

import argparse
import csv
import os
from pathlib import Path
import shutil
import subprocess
import sys

from xc_progress import build_launcher

FIELDS = [
    "codec", "setting", "threads", "original_bytes", "compressed_bytes", "ratio",
    "archive_elapsed_s", "archive_cpu_s", "archive_user_s", "archive_sys_s", "archive_rss_mib",
    "extract_elapsed_s", "extract_cpu_s", "extract_user_s", "extract_sys_s", "extract_rss_mib",
]

ZSTD_LEVELS = [1, 3, 5, 7, 9, 12, 15, 17, 19, 20, 22]
XZ_PRESETS = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "9e"]
# bzip3 runs through xc (built with --features experimental-bzip3). Its
# "level" is the block size in MiB; bigger blocks compress better, and xc caps
# them at 32 MiB, so 32 is the best-ratio setting. xc's codec is one thread.
XC_BZIP3_BLOCKS_MIB = [1, 4, 8, 16, 32]
# The bzip3 CLI takes blocks up to 511 MiB, its best-ratio setting; 32 lines
# up with xc's best. Each thread holds a block at roughly 4.5x (encode) to
# 6.5x (decode) its size, so jobs are capped to keep the sweep out of swap.
BZIP3_BLOCKS_MIB = [32, 128, 256, 511]
BZIP3_MAX_JOBS = 16
BZIP3_MEMORY_MIB = 20 * 1024


def configs(xc):
    for level in ZSTD_LEVELS:
        ultra = ["--ultra"] if level > 19 else []
        yield dict(
            codec="zstd", setting=f"-{level}", ext="zst", threads=0,
            archive=["zstd", "-q", "-c", "-T0", *ultra, f"-{level}"],
            extract=["zstd", "-q", "-d", "-c"])
    for preset in XZ_PRESETS:
        yield dict(
            codec="xz", setting=f"-{preset}", ext="xz", threads=0,
            archive=["xz", "-q", "-c", "-T0", f"-{preset}"],
            extract=["xz", "-q", "-d", "-c", "-T0"])
    for block in XC_BZIP3_BLOCKS_MIB:
        yield dict(
            codec="xc-bzip3", setting=f"--level {block}", ext="bz3", threads=1,
            archive=[xc, "compress", "--progress", "never", "--format", "bz3",
                     "--level", str(block), "-", "-"],
            extract=[xc, "decompress", "--progress", "never", "-", "-"])
    for block in BZIP3_BLOCKS_MIB:
        jobs = max(1, min(BZIP3_MAX_JOBS, BZIP3_MEMORY_MIB // (7 * block)))
        yield dict(
            codec="bzip3", setting=f"-b {block}", ext="bz3", threads=jobs,
            archive=["bzip3", "-e", "-c", "-b", str(block), "-j", str(jobs)],
            extract=["bzip3", "-d", "-c", "-j", str(jobs)])


def measure(launcher, stats, command, source, target):
    executable = shutil.which(command[0])
    if executable is None:
        sys.exit(f"{command[0]} is not installed")
    with open(source, "rb") as stdin, open(target, "wb") as stdout:
        result = subprocess.run([launcher, stats, executable, *command[1:]],
                                stdin=stdin, stdout=stdout)
    if result.returncode != 0:
        raise RuntimeError(f"{' '.join(command)} exited with {result.returncode}")
    elapsed, rss_kib, user, system = stats.read_text(encoding="ascii").split()
    user, system = float(user), float(system)
    return dict(elapsed_s=round(float(elapsed), 3), cpu_s=round(user + system, 3),
                user_s=round(user, 3), sys_s=round(system, 3),
                rss_mib=round(int(rss_kib) / 1024, 1))


def pack(tree, tar):
    if tar.exists():
        return
    print(f"packing {tree} into {tar} (untimed)", flush=True)
    partial = tar.with_suffix(".tar.partial")
    subprocess.run(["tar", "--sort=name", "-C", str(tree.parent), "-cf", str(partial),
                    tree.name], check=True)
    partial.rename(tar)


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tree", type=Path, help="directory to benchmark")
    parser.add_argument("--work", type=Path, required=True,
                        help="scratch directory for the tar and the archives")
    parser.add_argument("--results", type=Path, required=True, help="CSV to append to")
    parser.add_argument("--only", nargs="*", default=[],
                        help="run only these codecs or codec:setting pairs, e.g. zstd xz:-9e")
    parser.add_argument("--xc", type=Path, default=Path("target/release/xc"),
                        help="xc binary built with --features experimental-bzip3")
    parser.add_argument("--keep", action="store_true", help="keep each archive after extracting")
    args = parser.parse_args()

    tree = args.tree.expanduser().resolve()
    args.work.mkdir(parents=True, exist_ok=True)
    tar = args.work / f"{tree.name}.tar"
    pack(tree, tar)
    original = tar.stat().st_size
    launcher = build_launcher(args.work)
    stats = args.work / "stats"

    done = set()
    if args.results.exists():
        with args.results.open(newline="") as existing:
            done = {(row["codec"], row["setting"]) for row in csv.DictReader(existing)}
    else:
        args.results.parent.mkdir(parents=True, exist_ok=True)
        with args.results.open("w", newline="") as fresh:
            csv.DictWriter(fresh, FIELDS).writeheader()

    for config in configs(str(args.xc.resolve())):
        key = (config["codec"], config["setting"])
        wanted = not args.only or config["codec"] in args.only \
            or f"{config['codec']}:{config['setting']}" in args.only
        if key in done or not wanted:
            continue
        archive = args.work / f"{tree.name}.tar.{config['ext']}"
        print(f"{config['codec']:>5} {config['setting']:<7} archive ...", end="", flush=True)
        packed = measure(launcher, stats, config["archive"], tar, archive)
        size = archive.stat().st_size
        print(f" {packed['elapsed_s']:8.1f}s  ratio {original / size:6.3f}  extract ...",
              end="", flush=True)
        unpacked = measure(launcher, stats, config["extract"], archive, os.devnull)
        print(f" {unpacked['elapsed_s']:7.1f}s", flush=True)
        if not args.keep:
            archive.unlink()

        row = dict(codec=config["codec"], setting=config["setting"], threads=config["threads"],
                   original_bytes=original, compressed_bytes=size,
                   ratio=round(original / size, 4))
        row.update({f"archive_{k}": v for k, v in packed.items()})
        row.update({f"extract_{k}": v for k, v in unpacked.items()})
        with args.results.open("a", newline="") as out:
            csv.DictWriter(out, FIELDS).writerow(row)


if __name__ == "__main__":
    main()
