# Browsing archives

`xc_core::browse` lets an application show an archive's contents without
extracting it. `ArchiveIndex::open(path)` reads the archive's list of
entries once and keeps it.

| Format | What opening reads |
|---|---|
| ZIP | The central directory at the end of the file, read by xc itself. Member data is not read, except a symlink's target, which ZIP stores as its contents. |
| tar | Every header. An uncompressed tar seeks over member data. |
| `.tar.zst` with a seek table | Every header, decoding only the frames that hold one. Members' data is skipped, so a tree of large files opens without decoding most of the archive. |
| Compressed tar (`.tar.gz` and the rest) | The whole archive, decoded once: a compressed stream has no way to skip ahead. |
| 7z, RAR | Every header, through libarchive, without reading member data. libarchive skips solid blocks while it lists them. |

`xc create` writes every `.tar.zst` with a seek table; see
[Seekable tar.zst](#seekable-tarzst) below.

A self-extracting ZIP (an executable with a ZIP appended) opens as a ZIP.
Split ZIP archives (`.z01`, `.zip.001`) fail with `UnsupportedFormat`.

## Entries

Each entry is an `EntryInfo`, identified by an `EntryId`. The ID is its
position in the archive, counting from zero, so it is also the original
order. Names come twice. `raw_name` is the bytes the archive stores, for
exact round trips. `name` is the name decoded as text for display.
Directory names never end in `/`.

A field the format does not store is `None`, never zero. A field the format
can store but this archive left out is `None` too.

| Field | tar | ZIP | 7z | RAR |
|---|---|---|---|---|
| `raw_name`, `name`, `kind`, `size` | yes | yes | yes | yes |
| `packed_size` | — | yes | — ¹ | — ¹ |
| `method` | — ² | yes | — ¹ | — ¹ |
| `crc32` | — ³ | yes, except AES-2 | — ¹ | — ¹ |
| `encrypted` | never | yes | yes | yes |
| `mode` | yes | from Unix systems | yes ⁴ | yes ⁴ |
| `uid`, `gid` | yes | Info-ZIP Unix extra fields | — | when stored ⁴ |
| `user`, `group` | yes | — | — | when stored |
| `modified` | yes, PAX to the nanosecond | extended timestamp or NTFS; otherwise the MS-DOS time, read as local time | yes | yes |
| `accessed` | PAX or GNU | NTFS, Unix extras | when stored | when stored |
| `changed` | PAX or GNU | — | when stored | when stored |
| `created` | PAX `LIBARCHIVE.creationtime` | NTFS, extended timestamp | when stored | when stored |
| `link_target` | symlinks and hard links | symlinks | symlinks | symlinks |
| `sparse` | GNU and PAX sparse members | — | — | — |
| `comment` | PAX `comment` | yes | — | — |

1. 7z and RAR store these, but libarchive does not report them.
2. A tar compresses the whole archive, not each member: see the archive's
   `Filter`.
3. A tar's checksums cover its headers, not member data.
4. As libarchive reports it. libarchive cannot tell an owner ID of zero from
   no owner ID, so a RAR ID of zero counts only when the entry also has an
   owner name.

ZIP names have extra handling:

- An Info-ZIP Unicode path extra field gives the name. It is used only
  while its CRC still matches the stored name.
- A comment that has a Unicode comment field uses that field too.

### Name encodings

A ZIP entry without the UTF-8 flag stores its name in the code page of the
system that made it, and nothing in the archive says which. Tar names are
bytes too. xc decodes them like this:

1. A name with the UTF-8 flag or a Unicode path field, and every 7z and
   RAR name, is UTF-8.
2. A name the caller chose an encoding for is decoded with it.
3. A name that is valid UTF-8 is UTF-8. Many tools write UTF-8 without
   setting the flag. Legacy bytes are rarely valid UTF-8.
4. Any other name is decoded with the encoding xc guessed for the archive.

`index.name_encoding()` gives the encoding in use and a confidence from 0
to 1. Confidence is 1 when every name is valid UTF-8 or the caller chose
the encoding. The guess picks one of these: `cp437` (DOS and Windows,
Western), `cp866` (Cyrillic DOS), `shift_jis` or `gbk`. To make it, xc
scores up to 4,000 names that are not valid UTF-8, in each encoding. Names
that fail to decode count against an encoding. So do characters rarely
seen in file names, such as box drawing, Greek, half-width katakana and
rare Han characters, and words that mix Latin and Cyrillic, such as
`cafв`.

`index.set_name_encoding(Some(encoding))` decodes the names again in
another encoding: names, link targets, comments and the tree. It works from
the bytes the index keeps, without reading the archive. `None` goes back to
the guess. `raw_name` always keeps the exact bytes.

`xc list` and `xc extract` decode ZIP names the same way. They make the
guess from the central directory before libarchive reads the archive. A
test in `crates/xc-cli/tests/cli.rs` lists and extracts CP437, CP866,
Shift-JIS, GBK and UTF-8-flagged ZIPs under `LC_ALL=C`. libarchive still
converts names through a UTF-8 locale. It selects one for its own thread
only, so the process locale does not matter. A system with no UTF-8 locale
installed at all fails with `HelperMissing`.

Fixtures for each format pin the table in `crates/xc-core/tests/browse.rs`.

`EntryInfo` serializes to JSON like every other engine type:

```json
{"id": 0, "raw_name": [100, 105, 114], "name": "dir", "kind": "directory",
 "size": 0, "packed_size": 0, "method": {"method": "stored"}, "crc32": 0,
 "encrypted": false, "mode": 493, "uid": null, "gid": null, "user": null,
 "group": null, "modified": {"seconds": 1577934246, "nanoseconds": 0},
 "accessed": null, "changed": null, "created": null, "link_target": null,
 "sparse": false, "comment": null}
```

## Probing a file

`browse::probe(path)` says whether a file is an archive, and costs little
enough to run for every file in a listing. It returns a `FormatInfo`, or
`None` for any other file, a directory or a file it cannot read. It reads
the first 4 KiB, and at most one more 4 KiB block at one of two places:

- the end of the file, for a ZIP's end of central directory, which finds a
  self-extracting ZIP behind its program, and the trailers of DMG and VHD
  images
- 32 KiB in, for an ISO 9660 or UDF volume descriptor, when the start looks
  like a disk's system area

| `kind` | Formats |
|---|---|
| `archive` | tar, tar.gz, tar.bz2, tar.bz3, tar.xz, tar.zst, ZIP, self-extracting ZIP, 7z, RAR. xc opens these, and `format` says which. Also ar, Debian packages, cpio, Cabinet and RPM, which xc only names. |
| `compressed` | gzip, bzip2, bzip3, xz and Zstandard files that hold one file. `filter` says which. |
| `disk_image` | ISO 9660, UDF, VHD, VHDX, QCOW, VMDK, SquashFS, WIM, Apple disk images, and raw disk images with an MBR or GPT. |

`mime` is the MIME type and `icon` a freedesktop icon name, for example
`application/x-compressed-tar` and `package-x-generic`.

To tell a compressed tar from a compressed file, xc decodes the 4 KiB it
read and looks for a tar header. bzip2, and Zstandard with large blocks,
decode nothing until a whole block has been read. Then the name decides:
`.tar.bz2` and `.tbz` count as tars, and `by_name` is set.

A unit test records every read: two at most, each at most 4 KiB. A test in
`crates/xc-core/tests/browse.rs` probes 10,000 mixed files in under a
second in a debug build.

## Archive information

`index.info()` returns an `ArchiveInfo`, for a Properties dialog or a status
bar. `xc info archive` prints it, and `xc info --json archive` prints it as
JSON.

| Field | Meaning |
|---|---|
| `format`, `format_name` | The format and, for a tar, its compression. `format_name` is for display: `tar.zst`, `ZIP`, `ZIP (self-extracting)`, `7z`, `RAR` or `RAR5`. |
| `solid` | Members compressed together, so reaching one decodes those before it. Always for a compressed tar without a seek table, never for ZIP, a plain tar or a `.tar.zst` with a seek table. For 7z and RAR, xc reads it from the archive's headers, which libarchive does not report. `None` when xc cannot tell, such as a 7z whose headers are encrypted. |
| `encrypted_entries`, `encrypted_headers` | How many entries have encrypted contents, and whether the list of entries is encrypted too. |
| `comment` | The archive's comment: ZIP stores one. |
| `multi_volume` | The archive says it is one volume of several (RAR). |
| `prefix` | Bytes before the archive, such as a self-extractor's program. |
| `entries`, `files`, `directories` | Counts. Directories are those the archive stores. |
| `unpacked_size` | The total size of the files. |
| `packed_size` | Their total size inside the archive, where every entry records it (ZIP). |
| `archive_size`, `ratio` | The archive file's size, and that divided by `unpacked_size`. |
| `creator` | The system and program version, where the archive records them, such as `Unix, ZIP 3.0`. |
| `frames` | For a `.tar.zst` with a seek table, its number of independent frames. `xc info` shows `tar.zst, seekable (N frames)`. |

For 7z, xc reads the header block itself. Unless it is encrypted, it is
usually compressed with LZMA or LZMA2, which xc decodes. A header larger
than 64 MiB is not decoded, and `solid` is then `None`.

Whether a test has passed since the archive last changed is not part of
`ArchiveInfo` yet: testing archives is VER-1.

## The tree

`index.tree()` shows the archive as directories, the way a file pane needs
it. The first call builds it, which reads every entry once. After that,
listing a directory takes time in proportion to that directory's size, not
the archive's. The tree settles the paths, so a GUI never resolves them
itself:

- `./a`, `a//b` and a trailing `/` are the same as `a` and `a/b`.
- A directory that no entry names is made up and marked `implicit`.
- A path stored more than once, which tar does when files are appended,
  keeps every entry in `versions`, oldest first. The last one is `entry`,
  the one extraction would leave on disk.
- Unsafe names stay visible, flagged with `unsafe_name`. Everything below
  them is flagged too:

  | `unsafe_name` | Name |
  |---|---|
  | `absolute` | It starts with `/`. Such entries sit below a node named `/`, apart from the relative names they would otherwise land on. |
  | `parent_directory` | It has a `..` component, which is a node of its own. |
  | `control_character` | A component holds a control character, such as a newline. |

A `NodeInfo` has these fields:

- the node's name and full path
- its kind
- the entries at it
- its number of children
- the number of entries in effect at or below it
- its size, and its packed size where every packed size is known; for a
  directory, the totals of everything below it
- its modification time

`tree.list(directory, &options)` returns one `Page` of that directory's
children. `ListOptions` has these settings:

- Sort by name, size, modification time, kind or archive order. Name order
  ignores case and compares numbers by value, so `file2` comes before
  `file10`.
- Reverse the order.
- Put directories first. This is on by default.
- Filter to names containing a substring, ignoring case.
- Page with `offset` and `limit`. `total` gives the number of matches
  before paging.

`tree.lookup(path)` finds a node with one binary search per component.
`tree.node_of(entry)` gives the node an entry is at.

## Opening

`ArchiveIndex::open` runs on the calling thread. Run it inside
`cancel::scope` to cancel it. `open_with` takes `OpenOptions`:

- `progress(..)` reports a `Scanning` phase, then the bytes of the archive
  read so far.
- `cache(IndexCache::new(dir))` keeps the index on disk (below).

`Engine::open(path, options)` builds an index on its own thread, the way
`Engine::start` runs a job. It returns an `Opening`:

- `events()` gives `Totals`, `Phase(Scanning)`, `Bytes` and `Finished`.
- `cancel()` ends it within 250 ms.
- `wait()` returns the `ArchiveIndex`, or the error. A cancelled open
  fails with `Cancelled`.

The index keeps the archive file open. If the file changes, by size,
modification time or inode, reads fail with `SourceChanged`, and the
archive has to be opened again.

## Size

An index holds one 128-byte record per entry, plus the names, link
targets and owner names, each stored once. `memory_bytes()` reports what it
holds. Measured in `crates/xc-core/tests/index_memory.rs`: an index of a
1,000,000-entry ZIP holds 128 bytes per entry plus its names.

## The cache

An `IndexCache` is a directory of saved indexes, one file per archive.
Each file is keyed by the archive's canonical path, size, modification time,
device and inode. A cached index is used only while all of them match;
otherwise the archive is read again and the cache file replaced. A damaged
cache file is ignored. `IndexCache::default_location()` is
`$XDG_CACHE_HOME/xc/index` or `~/.cache/xc/index`. Nothing removes old
entries, so clear the directory now and then.

The 1,000,000-entry index above loads from the cache in about 30 ms in a
release build. `is_cached()` says whether an index came from the cache.

## Reading a member

`index.read(id)` returns a `MemberReader` for one entry's contents. It
checks the member's size, and its CRC-32 where the archive stores one, so a
damaged member fails instead of returning wrong bytes. It stops when the
job reading it is cancelled. A hard link reads the entry it links to.

| Format | How a member is reached |
|---|---|
| ZIP | Straight from its local header. Nothing before it is read. Deflate, bzip2, LZMA, xz and Zstandard are decoded by xc. Other methods, such as Deflate64 and PPMd, go through libarchive. |
| tar | An uncompressed tar reads a member straight from its data. Nothing before it is read. A sparse member is read from its headers. |
| `.tar.zst` with a seek table | Only the frames that hold the member are decoded. Nothing before its first frame is read. |
| Compressed tar | The stream is decoded from its start, up to the member. |
| 7z, RAR | Through libarchive. In a solid archive, the members before it in the same block are decoded too. |

Members that are decoded through libarchive, or from a compressed stream,
are decoded on a producer thread. Dropping the reader stops that thread. A
unit test in `browse.rs` records every byte that reading member 35 of a ZIP
and of a tar touches. None of it lies before the member, and all of it is
one contiguous run.

Reading an encrypted member fails with `PasswordRequired` until passwords
are supported (ENC-1).

### Seeking, previews and cost

`MemberReader` implements `Seek`. How it seeks depends on how the member
is stored:

- **Stored as it is** (`is_direct()`): it seeks anywhere with one
  positioned read.
- **In a `.tar.zst` with a seek table** (`seeks_anywhere()`): it seeks
  anywhere, decoding the one frame it lands in.
- **Decoded**: it seeks only forward, decoding what it skips. A seek
  backwards fails with `Unsupported`.

The CRC-32 is checked only when a read runs from the start of the member to
its end.

`index.preview(id, limit)` returns the first `limit` bytes, for thumbnails
and sniffing a file's type. For a stored member it reads one run of the
archive, starting at the member. A unit test records the reads of a 64 KiB
preview of a ZIP and of a tar member: one contiguous run of at most three
reads. A test of a 10 GB ZIP64 and a 10 GB tar previews a member's start
and reads its last bytes in milliseconds.

`index.access(id)` says what reading a member costs, before reading it, so a
GUI can warn first:

| `Access` | When | Cost |
|---|---|---|
| `Direct` | A stored ZIP member, or a member of an uncompressed tar | One positioned read, and it seeks |
| `Decoded { packed }` | A compressed ZIP member, or a sparse tar member | Its own `packed` bytes, decoded |
| `Framed { frames, decoded }` | A member of a `.tar.zst` with a seek table | Its `frames` frames, `decoded` bytes in all, and it seeks |
| `AfterOthers { before, exact }` | A member of a compressed tar, a 7z or a RAR | `before` bytes of other contents are decoded first. The figure is exact for a tar. For 7z and RAR it is an upper bound: the sum of the files before the member, since libarchive does not report where a solid block starts. |

### Seekable tar.zst

`xc create` and `Convert` write a `.tar.zst` as independent zstd frames,
each of 16 to 64 MiB of tar depending on the level, with zstd's content
checksum, and end it with a seek table in the
[zstd seekable format](https://github.com/facebook/zstd/blob/dev/contrib/seekable_format/zstd_seekable_compression_format.md).
The table is a skippable frame, so `zstd -d`, `tar --zstd` and every other
zstd decoder read the file as one ordinary stream. The frames are
compressed on several threads, fewer for larger frames; the output is the
same for any number of threads. [Performance](performance.md#seekable-tarzst)
has the frame sizes and what they cost.

When an index opens a `.tar.zst`, it looks for the table at the end of the
file, its own or one that `t2sz` or zstd's contrib tools wrote. It uses
the table only if it describes the file exactly: frames from the start of
the file up to the table, each listed with sizes that add up. Otherwise it
reads the archive as one stream. A frame that is not the size the table
says, or that does not decode to the size it says, fails the read with
`Corrupt`. Each frame's checksum is checked as it is decoded.

`xc cat archive member…` writes members to standard output through the
index and its cache, so it reads one member of a seekable `.tar.zst`, a ZIP
or a plain tar without decoding the others. A unit test in `browse.rs`
creates an 18 MiB `.tar.zst` in 4 MiB frames and checks that opening it skips the frames
without headers, and that reading a member decodes only its own frames.

### Temporary copies

`index.extract_to_temp(id, engine.temp_area())` copies a member into a new
directory and returns a `TempMember`, for "open with":

- The file keeps the member's name and modification time.
- Dropping the `TempMember` removes the copy.
- A copy that fails or is cancelled is removed at once.

The area is `$XDG_RUNTIME_DIR/xc`, or `xc-<uid>` in the system temporary
directory. `Engine::with_temp_area` sets another. Each process works in its
own session directory and holds a `flock` on a file in it. The session goes
when the engine and every copy from it are dropped. A process that crashes
loses its lock, so the next process to make a copy removes its session.

## Archives inside archives

`index.open_member(id, engine.temp_area(), &options)` opens a member that
is itself an archive, as an `ArchiveIndex` of its own, such as a `.tar.gz`
inside a ZIP. It works at any depth: `depth()` says how many archives an
index is inside, and `path()` is the outer path with the member name
appended.

- **Stored as it is** (`Access::Direct`): a stored ZIP member or a member
  of a plain tar is read in place, through a window onto the outer
  archive. Nothing is copied. The member's CRC is not checked this way. The
  inner archive's own checks still apply.
- **Anything else** is decoded into a temporary file in the temp area: a
  spool. The spool belongs to the inner index and is removed when the
  index is dropped. It is removed at once if opening fails, for example
  because the member is not an archive, or is cancelled.

Limits come from the `OpenOptions` the outermost archive was opened with,
`nesting(max_depth, max_spool)`, and every level below shares them. The
defaults are 8 levels, and 8 GiB of spools alive at once. Spool space is
counted as bytes are written, so a member whose header understates its
size still stops at the limit. Exceeding either limit fails with
`LimitExceeded`, naming `nesting depth` or `temporary space`. These limits
move to EXT-4's limits once those exist.

Tests in `crates/xc-core/tests/browse.rs` open four archives deep. The
chain is a ZIP, a stored tar, a gzip tar, then a ZIP spooled out of it.
The tests check which levels spool, read the innermost file, and check
that spools go when their indexes drop, and on failure, limit and cancel.

