# xc — feature ideas beyond tar

Date: 2026-12-08. This list comes from the codec benchmark on `~/Projects/csearchv3`: a
12,666,880,000-byte tar holding 1,343,819 files and 472,330 directories. The scripts are
[`bench/codec_sweep.py`](bench/codec_sweep.py) and [`bench/codec_report.py`](bench/codec_report.py),
and the results are in [`bench/results/`](bench/results/). It complements [backlog.md](backlog.md),
which makes xc an engine a GUI can embed, and [plan.md](plan.md), which covers `xct` parity. Items
already in those files are linked, not repeated.

The format matches [backlog.md](backlog.md): **Why**, **Scope**, **Done when**, a priority (**P0**
sets xc apart, **P1** is worth doing, **P2** is depth) and a size (**S** is days, **M** is one to
two weeks, **L** is several weeks). Items marked *experiment* end in a measurement, and their
result decides whether more code follows.

Baseline from the benchmark (compression ratio, then wall time to compress / decompress):

| Setting | Ratio | Compress | Decompress | Peak memory |
|---|---:|---:|---:|---:|
| zstd -3 | 4.441× | 3.6 s | ~3 s | small |
| zstd -19 | 4.960× | 319 s | ~3 s | 2.4 GiB to compress |
| xz -9e | 5.091× | 561 s | 3–5 s | up to 12 GiB |
| bzip3 tool, 32 MiB blocks, 16 jobs | 5.113× | 95 s | 46 s | — |
| xc bzip3 `--level 32` (one thread) | 5.113× | 375 s | 459 s | ~200 MiB |
| bzip3 tool, 511 MiB blocks, 5 jobs | **5.237×** | 187 s | 173 s | 13–15 GiB |
| `tar -xf` to NVMe | — | — | 33.9 s | 2 MiB |
| `xc extract` to NVMe, after the directory-queue fix | — | — | 51.3 s | 223 MiB |

---

## E1 — Speed and ratio

### SPD-1 — Multi-threaded bzip3 · P1 · M

**Why:** xc's bzip3 writes one stream of blocks on one thread. It took 375 s to compress and
459 s to decompress csearchv3. The bzip3 tool took 95 s and 46 s with the same 32 MiB blocks and
the same 5.113× ratio. bzip3 decodes about as slowly as it encodes, so threading the decode
side matters as much as the encode side.

**Scope:** encode and decode blocks on a thread pool and write them in order, with a per-job
thread budget and bounded memory (threads × block × the codec's ~7× working set). The output
stays readable by the `bzip3` tool, and xc reads multi-block files from that tool in parallel.
This belongs with [CRT-3](backlog.md), which covers zstd, xz and gzip.

**Done when:** compressing and decompressing csearchv3 at 32 MiB blocks take within 1.5× of the
`bzip3 -j16` times on the same machine; the output is byte-identical for any thread count; and
`bzip3 -d` reads it.

### SPD-2 — Larger bzip3 blocks within a memory budget · P2 · S

**Why:** 511 MiB blocks gave the best ratio of every codec tried (5.237×, against 5.113× at
32 MiB), but each job needs about 7× its block size in memory. xc caps blocks at 32 MiB
(`BZIP3_MAX_BLOCK_MIB`).

**Scope:** allow blocks up to 511 MiB. The engine chooses the thread count from a memory budget,
as `codec_sweep.py` does: jobs = budget ÷ (7 × block). It refuses a block size that does not fit
the budget even on one thread, and says why.

**Done when:** `--level 511` works; peak memory stays within the budget (checked with
`bench/waitrss`); and the capabilities query reports the new range.

### SPD-3 — Parallel extraction · P0 · L

**Why:** the clearest way to be faster than tar at what people do most. Even after the
directory-queue fix, xc extracts csearchv3 in 51.3 s against tar's 33.9 s, and most of that is
kernel time creating 1.3M files (35 s of system CPU). tar is single-threaded. File creation in
different directories scales across threads on ext4, btrfs and XFS.

**Scope:** decode the stream on one thread and hand file creation and writes to a pool, grouped
by parent directory so that each directory has one writer. Directory metadata is still applied
last, through the directory queue in `entry/extract.rs`. Confinement, conflict policies and
cancellation stay as they are. Large files might be written with `copy_file_range` or a bigger
buffer. Profile first: the 3× user CPU against tar may be per-entry overhead (opening each
directory to record its device and inode), not I/O.

**Done when:** extracting csearchv3 to NVMe from `.tar` and `.tar.zst` beats `tar -xf`, and the
benchmark is written down in `docs/performance.md`; the extraction tests, path-safety tests
included, pass unchanged; a fault injected at any write still leaves a reported partial result.

### CMP-1 — Order files for solid compression · P1 · S · *experiment*

**Why:** the benchmark tar was sorted by name. Grouping members by type, then by name (what 7-Zip
does in solid archives), puts similar content in the same bzip3 block or the same LZ window.
Block-sorting codecs such as bzip3 should gain the most.

**Scope:** rerun `codec_sweep.py` on tars of the same tree in three orders: by name, by extension
then name, and by extension then size. Use zstd -19, xz -9, and bzip3 at 32 and 511 MiB. If the
gain is worth it, add `--order type` to `xc create`, with the walker sorting each directory's
batch.

**Done when:** the results are in `bench/results/` and summarized here, with a decision.

### CMP-2 — Long-range matching and whole-file dedup · P1 · S · *experiment*

**Why:** csearchv3 holds copied environments and repeated data files far apart in the stream,
beyond zstd's default window. We never measured `zstd --long`. If zstd -19 with a 2 GiB window
gets close to xz or bzip3, it would do so at a fraction of their decompression time.

**Scope:** add `--long=27` and `--long=31` settings to the sweep at zstd -3, -9 and -19. Count
whole-file duplicates in the tree by hash. If they are a large share, try writing repeats as
tar hard links before compressing, and measure that too.

**Done when:** the results are in `bench/results/`, with a decision on whether `xc create` should
turn on long mode or dedup for some preset ([USE-5](#use-5--presets-backed-by-measurements--p1--s)).

### CMP-3 — Choose a codec from a time budget · P2 · M

**Why:** people know how long they are willing to wait, not which level of which codec fits in
that time.

**Scope:** `xc create --budget 60s` compresses samples of the input with candidate codecs and
levels, predicts the ratio and time of each, and picks the best ratio that fits. It builds on
[CRT-7](backlog.md) (size and time estimates) and xb's calibration (LIB-17 in
`plan-library.md`).

**Done when:** on csearchv3 and two other corpora, the chosen setting finishes within the budget
plus 20%, and its ratio is within 2% of the best setting that would have fit.

---

## E2 — What sets xc apart

### SEEK-1 — Open a compressed tar like a ZIP · P0 · M

**Why:** a `.tar.zst` is one stream, so reading a single file from the end of a 12 GB archive
decodes everything before it. ZIP doesn't have this problem, and it is the main reason people
reach for ZIP. Independent zstd frames plus the
[zstd seekable format](https://github.com/facebook/zstd/blob/dev/contrib/seekable_format/zstd_seekable_compression_format.md)
seek table fix it, and the output stays an ordinary `.tar.zst` that `zstd -d` and `tar` read.

**Scope:**

- `xc create x.tar.zst` writes frames of a fixed amount of input, each with zstd's content
  checksum, and ends with the seek table in a skippable frame. Frames compress on a thread pool,
  which also delivers [CRT-3](backlog.md) for tar.zst. The frame size and thread count are
  settings; `--no-seekable` writes one stream.
- `browse::ArchiveIndex` reads the seek table and validates it against the file. It then indexes
  by decoding only the frames that hold tar headers. Reading a member decodes only the frames it
  spans, and seeks backwards as well as forwards. Archives without a table fall back to
  decoding from the start.
- `Access` reports what a framed member costs, and `xc info` shows the frame count.
- `xc cat ARCHIVE MEMBER` writes one member to standard output, through the index cache.
- Also read seek tables written by other tools (`t2sz`, the zstd contrib tool).

This is the tar.zst part of LIB-2, LIB-3 and LIB-6 in `plan-library.md`, shaped so that xb can
reuse it.

**Done when:**

- `zstd -t`, `zstd -dc | tar -t` and GNU tar `--zstd` accept every output.
- The ratio cost of the default frame size on csearchv3 is measured and under 1% at levels 3
  and 19.
- Reading one member from the end of csearchv3 takes under 100 ms, against a full decode today.
- Reading a member decodes no frames other than its own (checked by a test hook).
- A damaged or lying seek table fails with `Corrupt`, or falls back to a sequential read; it
  never returns wrong bytes.

**Progress (2026-12-08).** `xc create` and `Convert` now write every
`.tar.zst` in the seekable format (`codec/seekable.rs`). Frames are 16, 32
or 64 MiB of tar depending on the level, compressed on a thread pool sized
to keep memory near 2 GiB. The output is byte-identical for any thread
count, and `zstd -t` and GNU tar `--zstd` read it (CLI test).
`browse::framed` reads the table, its own or one with checksums as zstd's
contrib tool writes it. It ignores a table that does not add up to the
file, and fails with `Corrupt` when a frame is not what the table says.
Opening skips frames without headers. A member reads and seeks from its
own frames: `Access::Framed`, `MemberReader::seeks_anywhere`, and
`ArchiveInfo::frames` (shown by `xc info`). `xc cat` is in. Numbers are in
[docs/performance.md](docs/performance.md#seekable-tarzst):

- On the whole of csearchv3 at level 3, the file is 0.02% larger than one
  `zstd -3 -T0` stream.
- On a 2 GiB slice, the seekable file is larger than one stream by 0.25%
  at level 3, 0.8% at level 9 and 1.4% at level 19. At level 19 that
  misses the 1% target. Larger frames would meet it at the cost of
  memory and per-read decoding.
- Reading the last member takes 0.22 s from the cached index, against
  4.0 s for `tar -xOf`. That misses the 100 ms target: most of the time is
  loading the 357 MB index cache.

Remaining:

- A faster cached index: mmap it, or load names lazily.
- Decode frames on several threads while indexing. The first open of
  csearchv3 takes 5.1 s, because every frame holds a header.
- `--no-seekable`, frame size and thread count in the `Create` request and
  the CLI. They are fixed for now.
- `xc list` through the index for seekable archives.
- A round trip with a file written by `t2sz` itself; today's test covers a
  hand-built table with checksums.

### USE-1 — `xc grep` inside archives · P1 · M

**Why:** searching logs or code that are archived today means extracting them first or chaining
`tar -xOf … | grep`, which loses member names.

**Scope:** `xc grep PATTERN ARCHIVE…` searches members' contents, prints `archive:member:line`,
and supports `-i`, `-l`, `-c`, `-n`, member globs, and archives inside archives
([BRW-8](backlog.md)). It skips binary members unless `-a` is given. It uses the visiting API,
reads each stream once, and searches members in parallel where the format allows (ZIP, seekable
tar).

**Done when:** results match `tar -xO` piped through `grep` on the fixtures, and it searches
csearchv3's `.tar.zst` at close to its decompression speed.

### USE-2 — Compare two archives · P2 · M

**Why:** "what changed between these two releases or backups?" Comparing an archive with the
filesystem is [VER-5](backlog.md). Comparing two archives isn't covered.

**Scope:** `xc diff A B` lists members that were added, removed or changed (contents, mode,
owner, times, link target), in any pair of formats. Contents are compared by stored CRC-32 when
both archives have one, and otherwise by hashing. `--content` prints a text diff of changed text
members.

**Done when:** comparing an archive with a copy converted to another format reports no changes;
fixtures with each kind of change report exactly that change.

### USE-3 — Tab completion of member paths · P2 · S

**Why:** `xc extract big.tar.zst src/<TAB>` should complete paths inside the archive.

**Scope:** completion scripts for bash, zsh and fish that call a hidden `xc complete` command. It
answers from the index cache ([BRW-2](backlog.md)) and gives up quietly if the archive isn't
cached and would take more than a moment to index.

**Done when:** completion of a cached csearchv3 index answers in under 100 ms.

### USE-4 — Commands without a verb · P2 · S

**Why:** `xc foo.tar.zst` should extract, and `xc dir/` should create `dir.tar.zst`. Tools such
as ouch, atool and dtrx made people expect this.

**Scope:** with no subcommand, an archive argument means extract with smart "Extract here"
([EXT-6](backlog.md)), and a directory argument means create `<name>.tar.zst` next to it. Anything
ambiguous fails with a hint, never a guess that writes files.

**Done when:** both shortcuts are documented in `man xc`, and an argument that is neither an
archive nor a directory is refused.

### USE-5 — Presets backed by measurements · P1 · S

**Why:** this refines [CRT-2](backlog.md) with real numbers. Users pick "fast" or "smallest", not
"zstd level 19 with a 64 MiB window".

**Scope:** `--fast`, `--balanced` and `--smallest` map, for tar, to the settings the benchmarks
support. Today that is zstd -3 (4.44× in 3.6 s), zstd -19 or xz -6 depending on CMP-2, and
bzip3 with large blocks once SPD-1 and SPD-2 land. The preset table cites the result files it
comes from.

**Done when:** each preset's ratio and time on csearchv3 are in `docs/performance.md`, and the
presets are re-checked whenever a codec item above changes them.

### USE-6 — See before you extract, and undo · P1

**Why:** a dry run that shows conflicts, plus extraction that rolls back on failure, makes
"extract" safe to try. Both are already in the backlog as [EXT-2](backlog.md) (plan and
preflight) and [EXT-3](backlog.md) (transactional extraction). They are listed here because they
are part of what sets xc apart: tar offers neither.

---

## Not planned here

- **Mounting archives as a filesystem** is an explicit non-goal in [backlog.md](backlog.md); FUSE
  belongs to xb. SEEK-1 provides what a mount would need.
- **Prior art to measure against:** ouch, atool and dtrx for convenience; ratarmount, pixz and the
  zstd seekable format for random access.
