<div align="center">

<img src="docs/assets/xc-icon-dark.png" alt="xc icon" width="128" height="128">

# xcompress

**`xc`: one archiver for tar, ZIP, 7z and RAR.**<br>
Create, list, browse and extract with one command, a live progress view, and extraction that stays inside its destination.<br>
Ships with **`xct`**, a Rust port of the GNU tar command line.

[![CI](https://github.com/s4njee/xcompress/actions/workflows/ci.yml/badge.svg)](https://github.com/s4njee/xcompress/actions/workflows/ci.yml)
[![Rust 2024](https://img.shields.io/badge/Rust-2024%20edition-b7410e?logo=rust&logoColor=white)](Cargo.toml)
[![MSRV 1.85](https://img.shields.io/badge/MSRV-1.85-b7410e?logo=rust&logoColor=white)](Cargo.toml)
[![Platform](https://img.shields.io/badge/platform-Linux%20x86--64-555?logo=linux&logoColor=white)](docs/install.md)
[![Version](https://img.shields.io/badge/version-0.1.0-DC143C)](Cargo.toml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
<br>
[![Formats](https://img.shields.io/badge/formats-tar%20%C2%B7%20zip%20%C2%B7%207z%20%C2%B7%20rar-2ea44f)](docs/formats.md)
[![Codecs](https://img.shields.io/badge/codecs-gzip%20%C2%B7%20bzip2%20%C2%B7%20xz%20%C2%B7%20zstd-8A2BE2)](docs/formats.md)
[![Seekable zstd](https://img.shields.io/badge/tar.zst-seekable-DC143C)](docs/browsing.md)
[![GNU tar oracle](https://img.shields.io/badge/tested%20against-GNU%20tar%201.35-e67e22)](docs/interoperability.md)
[![Tests](https://img.shields.io/badge/tests-333%20passing-success)](#testing)
[![NO_COLOR](https://img.shields.io/badge/NO__COLOR-respected-555)](https://no-color.org/)

[Motivation](#motivation) ·
[Quick start](#quick-start) ·
[Formats](#formats) ·
[Usage](#usage) ·
[xct](#xct-gnu-tar-compatibility-preview) ·
[How it works](#how-it-works) ·
[Performance](#performance) ·
[Roadmap](#roadmap)

<br>

<img src="docs/assets/xc-demo.gif" alt="Terminal recording: xc creates a tar.gz from a 240 MiB tree with a live spinner row and crimson progress bar that turns green when done, creates a seekable tar.zst, shows xc info, reads one file with xc cat, extracts and verifies it with diff, then shows an error with its cause" width="900">

<sub>Real, unedited recording of <code>xc 0.1.0</code> in a 100×24 terminal: 48 source files and a 240 MiB server log (240.8 MiB, 56 entries) on NVMe, Ryzen 9 7950X.<br>
<a href="docs/assets/xc-demo.mp4">Watch it as MP4</a> · recorded with <a href="scripts/record-demo.py"><code>scripts/record-demo.py</code></a></sub>

</div>

---

## Motivation

Archiving on Unix usually means four tools and four sets of flags: `tar` for tarballs,
`zip`/`unzip`, `7z` and `unrar`, plus `pv` if you want to see how far along you are. Each has its
own idea of what is safe. GNU tar replaces existing files when it extracts, `tar -cf` leaves a
half-written archive behind when it is interrupted, and whether an archive can write outside the
directory you extract into depends on the tool and its version.

xc started from three wishes:

- **One small command set for every format.** `xc create`, `list`, `info`, `cat` and `extract`.
  The output name chooses the format, and reading detects it from the bytes, not the extension.
- **Safe by default, honest while it works.** Extraction is confined to its destination and keeps
  existing files unless you ask otherwise. Archives are published only when complete. Progress
  counts real payload bytes and never reaches 100% before the archive is finalized.
- **An engine, not only a command.** Everything lives in `xc-core`, a library with jobs, typed
  progress events, cancellation and typed errors, and no terminal I/O, so that a GUI can browse
  and extract archives with the same code the CLI uses.

Along the way it removes a limit that tar has always had. To read one file from a `.tar.gz` you
decode everything before it. xc writes `.tar.zst` as **seekable** zstd, a stream of independent
frames with a seek table at the end, so `xc cat` and a GUI can open one member the way they
would open a ZIP entry, while `zstd -d` and GNU tar still read the file as an ordinary
`.tar.zst`.

For scripts that already speak tar, **`xct`** runs on the same engine with GNU tar 1.35's command
line, tested option by option against the real thing.

|  | The usual tools | **xc** |
|---|---|---|
| Commands | a different tool and flag set per format | **`xc create` / `list` / `extract`** for every format |
| Choosing a format | flags such as `-z`, `-j`, `-J`, `--zstd`, or a different tool | **the output suffix**, or `--format` |
| Reading | you say what the archive is | **detected from its contents**, even without an extension |
| One file from a `.tar.zst` | decode everything before it | **decode only its frames** (seekable zstd) |
| Progress | none, or `pv` on the byte stream | **current file and a total bar** with rate, time left and live compression ratio |
| Errors | one line of text | **the error and each of its causes**, crimson on a terminal, plain in logs |
| Existing files on extract | replaced by default (GNU tar) | **kept by default**; `--overwrite` to replace |
| Extraction safety | varies by tool | **confined to the destination**: unsafe paths and link targets are refused, and destination symlinks are not followed outside the root |
| Failed or cancelled create | `tar -cf` leaves a partial archive behind | **published only when complete**, through a same-directory temp file; an existing archive survives |
| Pipes | tar only | tar family reads stdin and writes stdout; ZIP, 7z and RAR can be **written** to stdout |

## Quick start

```bash
sudo apt install build-essential pkg-config libarchive-dev
```

```bash
cargo install --git https://github.com/s4njee/xcompress --locked
```

```bash
xc create backup.tar.zst project/ && xc list backup.tar.zst
```

## Installation

### Build from source

You need Rust 1.85 or newer, a C toolchain, `pkg-config`, and the libarchive development headers.
ZIP, 7z and RAR also need an installed UTF-8 locale at runtime.

```bash
git clone https://github.com/s4njee/xcompress.git && cd xcompress
```

```bash
cargo build --release --locked
```

```bash
cargo install --path crates/xc-cli --locked
```

That installs both `xc` and `xct`. Man pages are in [`man/`](man).

### Linux bundle

`scripts/package-linux.sh` builds a checksummed x86-64 GNU/Linux bundle with both binaries, man
pages and the format and compatibility guides. The [installation guide](docs/install.md) covers
verifying and installing it, and the runtime libraries it needs.

### Optional pieces

| Feature | What you need |
|---|---|
| Creating RAR archives | RARLAB's `rar` on your `PATH`. Reading RAR never needs it. |
| bzip3 (`.bz3`, `.tar.bz3`) | Build with `--features experimental-bzip3` and shared libbzip3 1.5.5+ |
| A smaller build | `--no-default-features` drops ZIP, 7z and RAR (`libarchive`), RAR creation (`rar-create`) and Linux tape devices (`tape`); add back the ones you want with `--features` |
| Legacy tar filters in `xct` (`-Z`, `--lzip`, `--lzma`, `--lzop`) | The matching program on your `PATH` |

## Formats

| Format | Create | List and extract | Stdin / stdout |
|---|---|---|---|
| `.tar` | ✅ built in | ✅ built in | both |
| `.tar.gz` `.tar.bz2` `.tar.xz` `.tar.zst` | ✅ built in; `.tar.zst` is written seekable | ✅ built in | both |
| `.zip` (including ZIP64) | ✅ Deflate or stored, via libarchive | ✅ libarchive | write to stdout |
| `.7z` | ✅ solid LZMA2, via libarchive | ✅ solid and non-solid LZMA2 | write to stdout |
| `.rar` (RAR4 and RAR5) | ✅ with RARLAB `rar` installed, verified before publishing | ✅ libarchive, no helper needed | write to stdout |
| Raw `.gz` `.bz2` `.xz` `.zst` | ✅ `xc compress` | ✅ `xc decompress` | both |
| `.tar.bz3`, raw `.bz3` | 🧪 experimental build | 🧪 experimental build | both |

Encrypted, split and self-extracting archives are not supported yet; see the [roadmap](#roadmap).
Formats differ in what metadata they can hold. The [format matrix](docs/formats.md) and
[container notes](docs/container-backends.md) have the details.

## Usage

### Create

```bash
xc create backup.tar.zst project/            # format from the suffix
xc create backup.7z project/ notes.txt       # several inputs
xc create release.zip dist/ --level 9        # compression level
xc create - --format tar.gz project/ > out   # stream to stdout
xc create backup.tar.xz project/ --overwrite # replace an existing archive
```

`--level` accepts 0–9 for gzip, xz, ZIP and 7z, 1–9 for bzip2, 0–22 for zstd and 0–5 for RAR.
ZIP level 0 stores entries without compression.

### List and extract

```bash
xc list backup.7z                          # detected by content, not by name
xc info backup.7z                          # format, solid, sizes, encryption, comment
xc info backup.tar.zst                     # "tar.zst, seekable (16 frames)"
xc extract backup.7z -C restored           # into a directory
xc extract backup.tar.gz --strip-components 1 -C src
xc extract backup.zip --overwrite          # replace existing files
cat backup.tar.zst | xc list -             # tar from stdin
```

### Single files

```bash
xc cat backup.tar.zst project/README.md    # one member, without decoding the rest
xc compress trace.log trace.log.xz         # one stream, no tar wrapper
xc decompress trace.log.xz trace-copy.log  # codec detected from the bytes
```

### Progress

`--progress=auto` (the default) draws two rows on stderr when it is a terminal: the current file
with a spinner, and a bar for the whole job with bytes, throughput, time left and compression
ratio. When the job ends the bar stays, filled, above a one-line summary. A leading `~` marks a
provisional ratio while the encoder is still buffering, and `—` means not measurable yet. Use
`--progress=always` for plain-text updates when stderr is redirected, or `--progress=never` to turn
it off. Archive bytes on stdout are never mixed with progress.

On a terminal, work in progress and errors are crimson and finished work is green; errors show
their causes one per line, as later pip does. Colour is 24-bit when `COLORTERM` is `truecolor`,
256-colour otherwise, and off with `NO_COLOR` or `TERM=dumb`; outside a UTF-8 locale the bars and
marks are ASCII. Redirected stderr gets plain `xc: message` errors.

## xct: GNU tar compatibility preview

`xct` reimplements GNU tar 1.35's command line on the same engine, without calling `tar` at
runtime. It is a compatibility preview, not yet a drop-in replacement for every invocation.

```bash
xct cvf backup.tar project/
xct -tvf backup.tar
xct --extract --file=backup.tar -C existing-directory project/README
xct -xf backup.tar --one-top-level=restored --backup=numbered
xct -rf backup.tar added.txt
xct --delete -f backup.tar added.txt
xct -cf backup.tar.gz -I 'gzip -9' project/
xct -cf clean.tar --sort=name --exclude-vcs --exclude-caches-all project/
xct -tf backup.tar.gz --checkpoint=1 --totals
xct -c -g project.snar -f full.tar project/
xct -c -g project.snar -f delta.tar project/
```

| Area | Current support |
| --- | --- |
| Invocation | GNU old-style, clustered short options, long options and supported unambiguous prefixes |
| Operations | Create, list, extract, compare, append, update, concatenate, delete, and verify for ordinary archives |
| Selection | Positional `-C` and matching flags, file lists, `--null`, VCS and cache exclusions, `--strip-components`, `--occurrence`, and `--starting-file`. See [selection and traversal](docs/member-selection.md). |
| Interactive selection | `-w` asks before adding or extracting entries. Prompts stay separate from binary streams. See [confirmation behavior](docs/interactive.md), including the GNU tar 1.35 behavior of `--delete`. |
| Dates and cutoffs | Set archive times with `--mtime`, limit them with `--clamp-mtime`, or select newer files with `-N` and `--newer-mtime`. Dates can be textual, Unix timestamps, or taken from a reference file. See [date options](docs/date-options.md). |
| Removing sources | `--remove-files` removes successfully archived inputs after create, append, or update finishes. Excluded files and unchanged update inputs stay on disk. See [source removal](docs/remove-files.md). |
| Restore policies | Keep, skip, or back up existing files, control directory metadata restoration, and extract into a dedicated top-level directory. See [restore policies](docs/restore-policies.md). |
| Name transformations | Rename members or link targets on write or read with `--transform`. Preview effective names with `--show-transformed-names`. See [syntax and examples](docs/name-transformations.md). |
| Traversal | `--sort=none\|name\|inode`, `--one-file-system`, `--dereference`, `--hard-dereference`, and `--check-links` |
| Compression | `-z`, `-j`, `-J`, `--zstd`, `-a` and compression detection on named reads. `-I` streams through an external command. The legacy `-Z`, `--lzip`, `--lzma`, and `--lzop` switches need suitable helpers on `PATH`. |
| Hooks and reporting | `--to-command` streams regular members to a shell command. `--checkpoint`, `--checkpoint-action`, and `--totals` report archive records, including volume changes, label checks, and single-volume mutation. [Record reporting](docs/record-reporting.md). |
| Block positions and seeking | `-R` reports member positions and end markers. Regular uncompressed archives can skip unwanted payload unless you use `--no-seek`. See [record reporting](docs/record-reporting.md). |
| Report files | `--index-file=FILE` redirects member listings, block markers, and other archive reports. Standard output can still carry the archive or extracted bytes. See [report files](docs/index-file.md). |
| Warnings | Use `--warning=KEYWORD`, `--warning=no-KEYWORD`, or `--warning=none` to control [mapped diagnostics](docs/warning-controls.md) without changing the exit status. |
| Tar records | GNU, ustar, v7 and POSIX/PAX output for ordinary files, directories and links. Record padding and blocking-factor controls. `--sparse` supports old GNU and PAX 0.0, 0.1 and 1.0 layouts, including named volumes. |
| Linux metadata | `--xattrs` and `--acls` use PAX for regular files and directories. Xattrs restore only the `user.*` namespace by default, with explicit include and exclude patterns. `--selinux` preserves [SELinux file contexts](docs/selinux.md), including on symlinks. Ownership restoration depends on privileges. PAX can preserve subsecond timestamps. `--mode` accepts symbolic and octal values. See [ownership maps and permission overrides](docs/metadata-overrides.md). |
| Mutation | Named, seekable, uncompressed files, including local files and remote RMT files. `--delete -f -` also rewrites a single archive through pipes. See [delete-as-filter behavior](docs/delete-filter.md) and [remote mutation limits](docs/remote-archives.md). |
| PAX keyword controls | Use `--pax-option` to set global defaults, override per-file fields, delete keywords, or name extended headers. See [PAX options](docs/pax-options.md). |
| Incremental backups | `-g` reads GNU snapshot versions 0–2 and writes version 2. `--level=0` starts a new series. GNU and PAX dump directories support restoring deletions and directory moves with `-G`. |
| Multiple volumes | Create, list, extract, compare, append, update, and concatenate uncompressed GNU/PAX volumes using local files, seekable RMT files, or Linux tape. `-L` sets the volume size, repeated `-f` names the parts, and `-F` or an interactive prompt can supply more paths. See [multi-volume examples](docs/multi-volume.md). |
| Archive labels | Write or require a label with `-V`, or inspect the first label without reading payloads with `--test-label`. See [label examples](docs/archive-labels.md). |
| Environment | `TAPE` and `TAR_OPTIONS` for supported options |
| Remote archives | Create, list, extract, compare, and check labels on single-volume GNU RMT archives with built-in or external filters. See [remote configuration](docs/remote-archives.md). |
| Linux tape | Named Linux tape devices support physical-record I/O, mutation, and single-volume same-descriptor verification. Deletion is limited to one volume. [Usage and limits](docs/linux-tape.md). |
| Remaining parity | Complex incremental and multi-volume combinations, physical tape over RMT, some PAX block positions during multi-volume creation, GNU's full date grammar, and exact behavior for many GNU options and diagnostics. |

To restore an incremental series, run `xct -xGf` for the full backup and then for each delta in
order, against the same initially empty destination. For multi-volume backups, use `-M` and supply
each backup's volume paths in order with repeated `-f`. No snapshot file is needed for restore.
Incremental extraction can delete files not present at backup time under archived directories.

Extraction is confined to the selected destination by default. Some path and link behavior
intentionally differs from GNU tar in this preview. Before swapping binaries in existing scripts,
check the supported flags in `xct --help` and validate the workflow against GNU tar 1.35. The
[GNU tar compatibility inventory](docs/xct-compatibility.md) lists per-option status, mode
restrictions and test evidence.

## How it works

```mermaid
flowchart LR
    subgraph F["Frontends"]
        direction TB
        XC["xc<br/>create · list · extract<br/>compress · decompress"]
        XCT["xct<br/>GNU tar 1.35 CLI"]
    end
    subgraph E["Shared engine"]
        direction TB
        W["Source walk<br/>+ change detection"]
        X["Confined extractor<br/>cap-std, no symlink escapes"]
        P["Progress events<br/>entry · bytes · phase"]
        O["Atomic publication<br/>temp file → rename"]
    end
    subgraph B["Backends"]
        direction TB
        T["tar records<br/>GNU · PAX · ustar · v7 · sparse"]
        C["Filters<br/>gzip · bzip2 · xz<br/>seekable zstd"]
        L["libarchive FFI<br/>ZIP · 7z · RAR read"]
        R["RARLAB rar<br/>RAR create, staged"]
    end
    F --> E --> B
```

The two programs are thin. `xc` and `xct` parse a command line, turn it into a job request, and
render what the engine reports. Everything that touches an archive is in `xc-core`.

- **Containers and filters are separate.** Tar is a container; gzip, bzip2, xz and zstd are byte
  filters that wrap it, and `xc compress` uses them on their own. ZIP, 7z and RAR handle their own
  entry codecs. Each backend advertises what it can do (stream or seek, write staging, metadata,
  progress), so neither frontend assumes every format supports stdout or a known size.
- **Streaming with bounded memory.** Entries are visited as borrowed byte streams, so listing and
  extraction never load a whole archive or member into memory. Native paths stay within about
  0.4 MiB of memory growth as payloads grow from 16 to 64 MiB.
- **Safe extraction.** Paths and link targets are checked before anything is written, and writes go
  through capability-confined directory handles (`cap-std`), so an archive cannot place files
  outside the destination, and existing destination symlinks are never followed out of it.
- **All or nothing publication.** A named archive is written to a temporary file in the same
  directory and renamed into place only after the encoder, the container writer and any helper
  verification succeed. Cancellation or failure leaves the previous file untouched.

### Seekable tar.zst

```mermaid
flowchart LR
    A["frame 1<br/>tar bytes 0 – 32 MiB"] --> B["frame 2<br/>32 – 64 MiB"] --> C["…"] --> D["frame n<br/>last bytes"] --> S["skippable frame<br/>seek table"]
```

`xc create` cuts the tar stream into independent zstd frames and compresses them in parallel.
Frames are 16 MiB at levels 0–5, 32 MiB at 6–12 and 64 MiB above, and the number of threads is
held to a 2 GiB memory budget. After the last frame comes the seek table, in the
[zstd seekable format](https://github.com/facebook/zstd/blob/dev/contrib/seekable_format/zstd_seekable_compression_format.md):
one entry per frame with its compressed and decompressed size, inside a skippable frame that other
zstd readers pass over. To read a member, xc maps its tar offset to the frames that hold it and
decodes only those. `xc info` reports the frame count, and the [browsing guide](docs/browsing.md)
covers the index and its cache.

### Progress and the terminal view

The engine never draws. A job sends typed events (totals, an entry started or finished, bytes in
and out, a phase change, the final summary) to an observer, and a `Meter` turns them into a rate,
time left and a live compression ratio. The rules keep the numbers honest: bars count source
payload bytes actually scheduled for encoding, totals only grow, nothing reaches 100% before the
archive is finalized, and backends that cannot report per-file bytes (solid 7z output, the RARLAB
helper) show their real phase instead.

The CLI draws those numbers in the manner of later pip: a spinner row for the current entry, and a
heavy-line bar for the whole job in crimson that turns green and stays when the job is done, above
a one-line summary. Fields drop one by one on narrow terminals, but the rate and ratio stay. Colour
follows the terminal (24-bit with `COLORTERM=truecolor`, 256 colours otherwise, none with
`NO_COLOR` or `TERM=dumb`), glyphs fall back to ASCII outside a UTF-8 locale, and redirected
stderr gets plain log lines instead.

## Performance

From the [progress benchmark](docs/performance.md) on Linux x86-64, with stderr on a real
pseudo-terminal:

| Corpus | Payload | Throughput, progress off → on | Peak memory | First progress frame |
|---|---:|---:|---:|---:|
| One repetitive file, tar.zst | 256 MiB | 3894 → 3836 MiB/s | 11.2 MiB | 2.9 ms |
| Repetitive and random files, tar.zst | 256 MiB | 2509 → 2493 MiB/s | 11.0 MiB | 3.4 ms |
| 4096 small files, tar.zst | 16 MiB | 15.4 → 15.4 MiB/s | 12.6 MiB | 3.2 ms |

The live display costs at most about 1.6% of wall time. Seekable tar.zst compresses its frames in
parallel; gzip, bzip2 and xz still run on one thread, and trees of many small files are bound by
per-file overhead. Both are on the [roadmap](#roadmap).

## Tech stack

| Layer | Technology | Used for |
|---|---|---|
| Language | **Rust** (2024 edition, MSRV 1.85) | both binaries and the shared engine |
| Tar | [`tar`](https://crates.io/crates/tar) plus xc's own GNU, PAX, sparse and volume record code | reading and writing every tar dialect |
| Compression | [`flate2`](https://crates.io/crates/flate2), [`bzip2`](https://crates.io/crates/bzip2), [`xz2`](https://crates.io/crates/xz2) (liblzma), [`zstd`](https://crates.io/crates/zstd) | gzip, bzip2, xz and Zstandard filters |
| Other containers | [**libarchive**](https://libarchive.org/) through a thin FFI adapter | ZIP/ZIP64, 7z, RAR4 and RAR5 |
| RAR creation | RARLAB `rar`, run without a shell | optional RAR5 writer, verified with `rar t` |
| Filesystem safety | [`cap-std`](https://crates.io/crates/cap-std), [`rustix`](https://crates.io/crates/rustix), `libc` | confined extraction, metadata, sparse writes |
| Metadata | [`xattr`](https://crates.io/crates/xattr), [`filetime`](https://crates.io/crates/filetime) | extended attributes, ACLs, SELinux contexts, timestamps |
| CLI and display | [`clap`](https://crates.io/crates/clap), [`indicatif`](https://crates.io/crates/indicatif), [`console`](https://crates.io/crates/console) | argument parsing, progress bars |
| Dates | [`parse_datetime`](https://crates.io/crates/parse_datetime) | `xct --mtime`, `-N` and friends |
| System shims | small C files built with `cc` | POSIX regex subexpressions, locale character classes, Linux tape ioctls |
| Testing | GNU tar 1.35, 7-Zip, Python `zipfile`, RARLAB, reference compressors | independent interoperability oracles |

## Testing

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets -- --nocapture
```

333 tests cover the CLI end to end, progress on real pseudo-terminals at 36 and 104 columns, and
differential runs against GNU tar 1.35 for `xct`. Every advertised format and action is exchanged
in both directions with an independent tool: GNU tar and the reference compressors, Python's
`zipfile` (including a 65,536-entry ZIP64), official 7-Zip, and RARLAB when installed. Fixtures
cover empty archives, large files, many tiny files, long and non-ASCII names, truncation, bad
checksums and metadata. See the [interoperability matrix](docs/interoperability.md).

## Roadmap

- **[backlog.md](backlog.md): xc as an embeddable engine for a Rust GUI.** An `xc-core` library
  with jobs, progress events, per-job cancellation and typed errors; archive browsing and
  previews; selective, transactional extraction with zip-bomb limits; encryption; test, edit and
  convert; multi-threaded compression; and macOS support.
- **[backlog-features.md](backlog-features.md): what sets xc apart.** Seekable tar.zst, faster
  codecs, `xc grep`, archive diffs and measured presets.
- **[backlog-usability.md](backlog-usability.md): friendly for everyone.** Errors with hints,
  safe extract defaults, member selection, JSON output and exit codes for scripts, packages and
  completions, and a smoother path for contributors.
- **[plan.md](plan.md): `xct` parity.** The road from compatibility preview to a drop-in GNU tar
  1.35 replacement.

## Project layout

```text
crates/xc-core/   the engine library: no terminal output, signals or exit
  archive.rs      format selection, create and visit
  capabilities.rs what each format can do in this build, for GUIs and validation
  job.rs          job requests, the engine's job threads, handles and results
  questions.rs    questions a job asks its caller, and conflict policies
  worker.rs       jobs in an `xc worker` process, and its protocol
  error.rs        typed errors with stable kinds and codes
  codec*          gzip, bzip2, xz, zstd and bzip3 filters
  native.rs       libarchive adapter for ZIP, 7z and RAR, and the RARLAB helper
  entry*          source walk, confined extraction, backups, restore policies
  tarball*        tar records: GNU, PAX, sparse, volumes, metadata
  progress.rs     progress observers; diagnostics.rs, engine warnings
crates/xct/       the GNU tar command line behind xct, tape and RMT, C shims
crates/xc-cli/    the xc and xct programs and the terminal progress display
  tests/          CLI, pseudo-terminal and interoperability tests, fixtures
docs/             format matrix, backend contracts, xct behaviour guides
docs/adr/         architecture decisions for the embeddable engine
bench/            progress and streaming benchmarks
```

## Documentation

- **[Format matrix](docs/formats.md)** and **[container backends](docs/container-backends.md)**
- **[Shared archive interface](docs/archive-engine.md)**, **[jobs](docs/jobs.md)**, **[progress events](docs/events.md)**, **[errors](docs/errors.md)** and the **[worker protocol](docs/worker.md)**
- **[Architecture decisions](docs/adr/README.md)** for the embeddable engine and the GUI
- **[Browsing archives](docs/browsing.md)** without extracting them
- **[Embedding xc-core](docs/integration.md)** and its **[API stability policy](docs/api-stability.md)**
- **[Installation](docs/install.md)**
- **[Interoperability matrix](docs/interoperability.md)** and **[performance](docs/performance.md)**
- **[GNU tar compatibility inventory](docs/xct-compatibility.md)** for `xct`
- `man xc` and `man xct`

## License

xc is released under the [MIT License](LICENSE). The test fixtures include files from libarchive under
[its own license](crates/xc-cli/tests/fixtures/libarchive-COPYING).

<div align="center">
<sub>The original xc codebase lives on the <a href="https://github.com/s4njee/xc/tree/legacy"><code>legacy</code></a> branch of <a href="https://github.com/s4njee/xc">s4njee/xc</a>.</sub>
</div>
