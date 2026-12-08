# Compression progress benchmark

The [benchmark runner](../bench/xc_progress.py) compares `--progress=auto`
against `--progress=never` with stderr attached to a 104-column Linux
pseudo-terminal in both cases. It builds deterministic input sets beforehand,
warms each case once, then alternates modes. The launcher reports the
compressor's peak resident memory through `wait4` without inheriting the
Python fixture generator's memory high-water mark. Terminal latency is
measured from launch to the first byte of the initial progress frame.

```sh
cargo build --locked --release
python3 bench/xc_progress.py --mib 64 --small-files 4096 --repeat 5 --format tar.zst
python3 bench/xc_progress.py --mib 256 --small-files 4096 --repeat 3 --format tar.zst
```

### Example run on Linux x86-64

Throughput and render overhead use median wall times. RSS is the highest
observed across repeats with progress enabled. Small changes of either sign
can be timing noise and are not a speedup or regression claim.

| Corpus | Payload | Throughput off → on (MiB/s) | Peak RSS on (MiB) | First progress (ms) | Wall-time change |
| --- | ---: | ---: | ---: | ---: | ---: |
| One repetitive file | 64 MiB | 3134 → 3085 | 11.2 | 3.37 | +1.6% |
| 4096 small files | 16 MiB | 15.4 → 15.4 | 12.6 | 3.24 | +0.2% |
| Repetitive and random files | 64 MiB | 2077 → 2080 | 11.2 | 2.98 | −0.2% |
| One repetitive file | 256 MiB | 3894 → 3836 | 11.2 | 2.91 | +1.5% |
| Repetitive and random files | 256 MiB | 2509 → 2493 | 11.0 | 3.39 | +0.6% |

The many-file case is consistent with traversal and per-file overhead, but
the benchmark does not attribute time to individual operations. Quadrupling
the fixed-entry-count workloads did not materially raise
peak RSS for tar.zst creation on this host. This is evidence for that writer
and corpus, not a bound for all codecs or decoders.

## Native streaming size sweep

[The sweep](../bench/streaming.py) exercises plain tar and gzip, bzip2, xz,
and Zstandard in both binaries. It covers tar creation, listing and
filesystem extraction, plus `xc` raw compression/decompression and
`xct` comparison, extraction to stdout, and plain tar deletion as a filter.

```sh
cargo build --locked --release
python3 bench/streaming.py --sizes 16 64 --repeat 2
python3 bench/streaming.py --sizes 64 256 --codecs none zst --volumes --repeat 2
```

Each run uses the same two entry names and a larger deterministic payload
with half repetitive and half pseudorandom bytes in each MiB. The command
uses `-` for archive input or output and the harness redirects those
descriptors to files. `xct --no-seek` forces sequential reads even when the
harness supplies a regular file. This isolates the archive path from the
throughput of a separate pipeline producer. Progress is disabled. SHA-256
checks of extracted and decoded data, plus listing checks, run outside the
timing. Throughput counts uncompressed payload MiB per wall-clock second.
Peak RSS is the largest reading across repeats and is reported by Linux
`wait4`. It does not include filesystem page cache or another process
in a pipeline. [Linux resource accounting](https://man7.org/linux/man-pages/man2/getrusage.2.html).

### Measured result

The [16-to-64 MiB data](streaming-baseline.tsv) has 49 paired paths.
The [64-to-256 MiB data](streaming-large-baseline.tsv) has 23 paired paths
for plain tar and Zstandard plus named GNU volumes with an 8 MiB target
per volume. Both used release binaries on Linux x86-64 (Ryzen 9 7900X)
with scratch files on tmpfs. The throughput values are for this host and
input mix, not storage-device benchmarks.

| Native codec | Highest peak RSS at 64 MiB | Largest RSS increase from 16 to 64 MiB |
| --- | ---: | ---: |
| Plain tar | 6.95 MiB | 0.41 MiB |
| gzip | 7.77 MiB | 0.18 MiB |
| bzip2 | 12.06 MiB | 0.35 MiB |
| xz | 98.98 MiB | 0.09 MiB |
| Zstandard | 10.64 MiB | 0.32 MiB |

The largest peak and largest increase need not come from the same
operation. The xz writer at its default preset is the most memory-heavy
native path in the sample, but its peak stayed near 100 MiB at both
sizes. In the 64-to-256 MiB sweep the largest increase was 0.25 MiB.
`xct --delete -f -` stayed near 3 MiB, and named-volume extraction
went from 3.08 to 3.15 MiB.

## Seekable tar.zst

`xc create` writes a `.tar.zst` as independent frames with a seek table
([browsing](browsing.md#seekable-tarzst)). Each frame starts without
history, which costs ratio, and more so at higher levels with their larger
windows. The frame size therefore grows with the level, and fewer threads
compress larger frames, to keep compression memory near 2 GiB:

| Level | Frame | Threads on 32 processors |
|---|---:|---:|
| 0–5 | 16 MiB | 32 |
| 6–12 | 32 MiB | 21 |
| 13–22 | 64 MiB | 10 |

[The measurements](../bench/results/seekable-frames-csearchv3.txt) compress
the first 2 GiB of a 12.7 GB source-tree tar on a 32-processor Linux host,
against one `zstd -T0` stream of the same level:

| Level | Frame | Size against one stream | xc time | `zstd -T0` time | xc peak RSS | `zstd -T0` peak RSS |
|---|---:|---:|---:|---:|---:|---:|
| 3 | 4 MiB | +3.0% | | | | |
| 3 | 16 MiB (default) | +0.25% | 2.5 s | 0.6 s | 213 MiB | |
| 9 | 16 MiB | +1.9% | | | | |
| 9 | 32 MiB (default) | +0.8% | 2.3 s | 1.6 s | 697 MiB | 507 MiB |
| 19 | 16 MiB | +5.2% | | | | |
| 19 | 32 MiB | +2.7% | | | | |
| 19 | 64 MiB (default) | +1.4% | 64.9 s | 62.1 s | 1.6 GiB | 1.9 GiB |

xc's times include building the tar around the slice. The slice is unusually
repetitive (it compresses 14× at level 3). On the whole tree, 1,818,242
entries written by `xc create` at level 3, the seekable file was 2,925,561,065
bytes against 2,924,845,973 for one `zstd -3 -T0` stream of the same tar:
0.02% larger.

Reading the last member of that archive:

| Command | Time |
|---|---:|
| `tar --zstd -xOf` | 4.0 s |
| `xc cat`, first time (builds and caches the index) | 5.1 s |
| `xc cat`, index cached | 0.22 s |

Most of the cached 0.22 s is loading the 357 MB index cache of 1.8M entries.
Decoding the member's 16 MiB frame is a small part of it. Building the
index decodes every frame here, because a tree of small files has a header
in every frame; the frames are decoded on one thread.

## Resource limits and test scope

These fixed-entry-count sweeps check whether process memory grows with
payload size. They do not establish constant memory as the number of
files grows. Writers keep traversal metadata, and readers can allocate
for extension headers, sparse maps, and link bookkeeping. Ordinary
payload copying uses 64 KiB chunks, while archive writers and readers
use the codec's buffers and state. Creating to a named destination
adds a temporary file for publication, not an in-memory copy. Named
tar mutation copies indexed record spans and can grow in memory with
member count. The pipe delete filter instead buffers one output record
and a bounded metadata prefix, not the member body. On native
reads the XZ decoder has a 256 MiB liblzma memory limit and the Zstandard
decoder rejects windows larger than 128 MiB. Those caps are codec
settings, not caps on the entire process's RSS.

Regression fixtures reject truncated native codec footers on both raw
and tar inputs, a bad Zstandard checksum, oversized decoder windows, and
a PAX header larger than the parser limit. Named raw decompression does
not replace or publish an output on those decoder failures. External
filters, ZIP, 7z, and RAR are not included in the native streaming
sweep. Seekable backends use different memory and staging strategies,
as described in [the backend notes](container-backends.md).
