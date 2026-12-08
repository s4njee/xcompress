#!/usr/bin/env python3
"""Measure native tar and raw streaming paths on Linux at multiple input sizes."""

import argparse
from contextlib import ExitStack
import csv
import hashlib
import os
from pathlib import Path
import random
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile

from xc_progress import MIB, build_launcher


CODECS = {"none": [], "gz": ["-z"], "bz2": ["-j"], "xz": ["-J"], "zst": ["--zstd"]}
PAYLOAD = "payload"
MARKER = "marker"
LISTING = b"payload\nmarker\n"


def digest(stream):
    result = hashlib.sha256()
    for block in iter(lambda: stream.read(MIB), b""):
        result.update(block)
    return result.digest()


def file_digest(path):
    with path.open("rb") as stream:
        return digest(stream)


def make_payload(path, mib):
    pattern = b"xc native streaming benchmark payload\n"
    repeated = (pattern * (MIB // len(pattern) + 1))[:MIB // 2]
    rng = random.Random(673)
    check = hashlib.sha256()
    with path.open("wb") as payload:
        for _ in range(mib):
            for block in (repeated, rng.randbytes(MIB // 2)):
                payload.write(block)
                check.update(block)
    return check.digest()


class Sweep:
    def __init__(self, root, launcher, rows, mib, repeat):
        self.root = root
        self.launcher = launcher
        self.rows = rows
        self.mib = mib
        self.repeat = repeat
        self.stats = root / "stats"
        self.expected = make_payload(root / PAYLOAD, mib)
        (root / MARKER).write_bytes(b"marker used for filtering\n")
        self.env = {**os.environ, "LC_ALL": "C", "TZ": "UTC"}
        self.env.pop("TAPE", None)
        self.env.pop("TAR_OPTIONS", None)

    def check_payload(self, path):
        if file_digest(path) != self.expected:
            raise RuntimeError(f"decoded payload differs: {path}")

    def check_list(self, path):
        if path.read_bytes() != LISTING:
            raise RuntimeError(f"archive listing differs: {path}")

    def check_extract(self, path):
        self.check_payload(path / PAYLOAD)
        if (path / MARKER).read_bytes() != (self.root / MARKER).read_bytes():
            raise RuntimeError(f"extracted marker differs: {path}")
        shutil.rmtree(path)

    def check_delete(self, path):
        # Independent parser for the rewritten uncompressed archive.
        with tarfile.open(path, "r:") as archive:
            names = archive.getnames()
            if names != [PAYLOAD]:
                raise RuntimeError(f"unexpected members in rewritten archive: {names}")
            with archive.extractfile(PAYLOAD) as data:
                if digest(data) != self.expected:
                    raise RuntimeError("delete filtering changed the retained member")

    def measure(self, frontend, operation, codec, command, *,
                source=None, sink=None, prepare=None, verify=None):
        seconds, peaks = [], []
        for _ in range(self.repeat):
            if prepare:
                prepare()
            with ExitStack() as files:
                input_fd = files.enter_context(source.open("rb")) if source else subprocess.DEVNULL
                output_fd = files.enter_context(sink.open("wb")) if sink else subprocess.DEVNULL
                child = subprocess.run(
                    [self.launcher, self.stats, *command], cwd=self.root, env=self.env,
                    stdin=input_fd, stdout=output_fd, stderr=subprocess.PIPE,
                )
            if child.returncode:
                error = child.stderr.decode("utf-8", "replace").strip()
                raise RuntimeError(f"{command!r} exited {child.returncode}: {error}")
            elapsed, rss = self.stats.read_text(encoding="ascii").split()[:2]
            seconds.append(float(elapsed))
            peaks.append(int(rss))
            if verify:
                verify()
        elapsed = statistics.median(seconds)
        self.rows.writerow([frontend, operation, codec, self.mib, self.repeat,
                            f"{elapsed:.6f}", f"{self.mib / elapsed:.1f}", max(peaks)])
        sys.stdout.flush()

    def xc_archive(self, binary, codec):
        fmt = "tar" if codec == "none" else f"tar.{codec}"
        archive = self.root / "xc.tar"
        listing = self.root / "members"
        extracted = self.root / "extracted"
        self.measure("xc", "tar-create", codec,
                     [binary, "--progress=never", "create", "-", "--format", fmt, PAYLOAD, MARKER],
                     sink=archive)
        self.measure("xc", "tar-list", codec, [binary, "list", "-"], source=archive,
                     sink=listing, verify=lambda: self.check_list(listing))
        self.measure("xc", "tar-extract", codec, [binary, "extract", "-", "-C", extracted],
                     source=archive, prepare=extracted.mkdir,
                     verify=lambda: self.check_extract(extracted))
        archive.unlink()

    def xc_raw(self, binary, codec):
        archive = self.root / "raw"
        decoded = self.root / "decoded"
        self.measure("xc", "raw-compress", codec,
                     [binary, "--progress=never", "compress", "-", "-", "--format", codec],
                     source=self.root / PAYLOAD, sink=archive)
        self.measure("xc", "raw-decompress", codec, [binary, "decompress", "-", "-"],
                     source=archive, sink=decoded, verify=lambda: self.check_payload(decoded))
        decoded.unlink()
        archive.unlink()

    def xct_archive(self, binary, codec):
        archive = self.root / "xct.tar"
        listing = self.root / "members"
        extracted = self.root / "extracted"
        stdout = self.root / "stdout"
        flags = CODECS[codec]
        read = ["-f", "-", "--no-seek", *flags]
        self.measure("xct", "tar-create", codec, [binary, "-c", "-f", "-", *flags, PAYLOAD, MARKER],
                     sink=archive)
        self.measure("xct", "tar-list", codec, [binary, "-t", *read], source=archive,
                     sink=listing, verify=lambda: self.check_list(listing))
        self.measure("xct", "tar-extract", codec, [binary, "-x", *read, "-C", extracted],
                     source=archive, prepare=extracted.mkdir,
                     verify=lambda: self.check_extract(extracted))
        self.measure("xct", "tar-extract-stdout", codec, [binary, "-xO", *read, PAYLOAD],
                     source=archive, sink=stdout, verify=lambda: self.check_payload(stdout))
        self.measure("xct", "tar-compare", codec, [binary, "-d", *read], source=archive)
        stdout.unlink()
        if codec == "none":
            rewritten = self.root / "rewritten"
            self.measure("xct", "tar-delete-filter", codec,
                         [binary, "--delete", "-f", "-", MARKER], source=archive,
                         sink=rewritten, verify=lambda: self.check_delete(rewritten))
            rewritten.unlink()
        archive.unlink()

    def xct_volumes(self, binary):
        volumes = self.root / "volumes"
        volumes.mkdir()
        listing = self.root / "members"
        extracted = self.root / "extracted"
        # Capacity includes a margin for continuation headers and record padding.
        volume_names = [
            volumes / f"part-{index:03}.tar" for index in range(self.mib // 8 + 4)
        ]
        args = ["-M", "-b", "16"]
        for name in volume_names:
            args.extend(["-f", name])
        self.measure("xct", "volume-create", "none",
                     [binary, "-c", *args, "-L", "8192", PAYLOAD, MARKER])
        self.measure("xct", "volume-list", "none", [binary, "-t", *args],
                     sink=listing, verify=lambda: self.check_list(listing))
        self.measure("xct", "volume-extract", "none", [binary, "-x", *args, "-C", extracted],
                     prepare=extracted.mkdir, verify=lambda: self.check_extract(extracted))
        self.measure("xct", "volume-compare", "none", [binary, "-d", *args])
        shutil.rmtree(volumes)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--xc-binary", type=Path, default=Path("target/release/xc"))
    parser.add_argument("--xct-binary", type=Path, default=Path("target/release/xct"))
    parser.add_argument("--frontend", choices=["both", "xc", "xct"], default="both")
    parser.add_argument("--sizes", type=int, nargs="+", default=[16, 64], metavar="MIB")
    parser.add_argument("--codecs", choices=list(CODECS), nargs="+", default=list(CODECS))
    parser.add_argument("--volumes", action="store_true", help="also measure GNU volumes in named files")
    parser.add_argument("--repeat", type=int, default=1)
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("this benchmark requires Linux wait4 and ru_maxrss")
    if min(*args.sizes, args.repeat) <= 0:
        parser.error("sizes and repeat count must be positive")
    xc = args.xc_binary.resolve(strict=True) if args.frontend != "xct" else None
    xct = args.xct_binary.resolve(strict=True) if args.frontend != "xc" else None
    rows = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    rows.writerow(["frontend", "operation", "codec", "payload_mib", "repeat", "median_seconds",
                   "median_payload_mib_per_sec", "peak_rss_kib"])
    with tempfile.TemporaryDirectory(prefix="xc-streaming-") as temp:
        root = Path(temp)
        launcher = build_launcher(root)
        for mib in args.sizes:
            bench = Sweep(root, launcher, rows, mib, args.repeat)
            for codec in args.codecs:
                if xc:
                    bench.xc_archive(xc, codec)
                    if codec != "none":
                        bench.xc_raw(xc, codec)
                if xct:
                    bench.xct_archive(xct, codec)
            if xct and args.volumes:
                bench.xct_volumes(xct)


if __name__ == "__main__":
    main()
