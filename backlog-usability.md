# xc — usability and developer-experience backlog

Date: 2026-12-08. This backlog is about making xc pleasant for everyone who touches it. That
includes someone opening their first ZIP, a sysadmin taking nightly backups, a script that must
never hang on a prompt, an app that embeds `xc-core`, and a contributor building xc for the
first time. It complements [backlog.md](backlog.md), which makes the engine GUI-ready;
[backlog-features.md](backlog-features.md), which covers speed, ratio and what sets xc apart; and
[plan.md](plan.md), which covers `xct` parity. Items that are already in those files are linked,
not repeated. When an item here depends on one of them, it says so.

The format matches the other backlogs: **Why**, **Scope**, **Done when**, a priority and a size.
**P0** is a problem people hit today or a blocker for a whole group of users, **P1** is worth
doing, and **P2** is depth. **S** is days, **M** is one to two weeks, and **L** is several weeks.

---

## What trips people up today

Every line below was run against `xc 0.1.0` on this date, in a scratch directory holding `p/`
(two small files) and `loose.txt`. These are the starting evidence for epic U0.

| What a user tries | What happens | Item |
|---|---|---|
| `xc extract p.tar.gz` where `p/` already exists | `xc: archive member p/a.txt: p/a.txt: Cannot open: File exists: File exists (os error 17)`. It stops at the first conflict, repeats the name and the cause, and doesn't mention `--overwrite` | UX-1, UX-5 |
| `xc info loose.txt` (not an archive) | `xc: failed to fill whole buffer` | UX-1 |
| `xc extract s.txt.zst` and `xc list s.txt.zst` (a compressed file with no tar inside) | `xc: failed to fill whole buffer` | UX-1, FLOW-9 |
| `xc extract p.tar.gz` in a folder that already has files | the archive's top-level entries land among the existing files. With many top-level entries this is a "tarbomb" | UX-4 |
| `xc create abs.tar /tmp/…/ux/p` | stores `tmp/claude-1000/s/…/ux/p/a.txt`: the whole absolute path, not `p/a.txt` | SEL-3 |
| `xc compress loose.txt` | usage error: `<OUTPUT>` is required. gzip, xz and zstd all pick `loose.txt.zst` | UX-6 |
| `xc decompress p.tar.gz` | usage error: `<OUTPUT>` is required | UX-6 |
| `xc extract p.tar.gz -C e p/a.txt` | `unexpected argument 'p/a.txt'`. You can't extract one member | SEL-1 |
| `xc cat p.tar.gz a.txt` | `no member named a.txt`, with no "did you mean `p/a.txt`?" | UX-1 |
| `xc list -l p.tar.gz`, `xc list --json p.tar.gz` | both refused. The listing is names only | VIEW-1, SCR-2 |
| `xc create p.zip p --level 30` | `compression level must be between 0 and 9`, without saying that's ZIP's range or what other formats allow | UX-1, UX-2 |
| `xc extract p.tar.gz --progress always` | accepted, and prints no progress. Only `create` and `compress` draw progress, but every command takes the flag | UX-3 |
| `xc x p.tar.gz` | clap suggests `extract`, which is good. There are no short aliases | UX-7 |
| `xc create --help` | `<PATHS>`, `--overwrite`, `--level` and `--strip-components` have no help text | UX-2 |

## Who this is for

Each item lists the use cases it serves. Use this table to read the backlog from one user's point
of view.

| Use case | Who | What they need most | Items |
|---|---|---|---|
| **First contact** | someone given an archive, who knows no flags | it opens, lands somewhere sensible, and errors say what to do | UX-1, UX-4, UX-5, UX-6, FLOW-9, PKG-1, PKG-2 |
| **Daily terminal use** | developers and sysadmins | short commands, a good long listing, selecting members, speed | UX-7, SEL-1, SEL-2, VIEW-1, VIEW-4, TERM-1, CFG-1, PKG-3 |
| **Backups** | people running nightly jobs | trustworthy results, verification, dated names, quiet logs, resumable runs | FLOW-1, TERM-4, TERM-6, SCR-1, SCR-4 |
| **Sharing across systems** | anyone sending archives to Windows or macOS users | ZIPs that open cleanly everywhere, without junk files | FLOW-2, FLOW-10 |
| **Pipes and remote hosts** | ops, `ssh` and container workflows | streaming both ways, honest progress over pipes | FLOW-3, TERM-2 |
| **Releases** | maintainers shipping tarballs | reproducible archives, a top-level prefix, checksums | FLOW-4, SEL-3 |
| **Logs and data sets** | SREs, data and ML engineers | grep, random access, appending, shards, many small files | FLOW-6, FLOW-7 |
| **Scripts, CI and provisioning** | automation authors | stable output, exit codes, no prompts, idempotent extraction | SCR-1 … SCR-5 |
| **Embedding xc-core** | GUI and tool authors | crates on crates.io, examples, docs, bindings | SCR-6, DEV-8 |
| **Accessibility** | screen-reader users, colour-blind users, light themes | readable without colour, plain progress, contrast | TERM-3, TERM-7 |
| **Coming from tar, ouch, 7z** | people with existing habits | hints that map old habits onto xc | UX-7, CFG-2 |
| **Contributing** | first-time contributors | one command to build, test and see the demo | DEV-1 … DEV-7 |

## Suggested order

1. **Quick wins that fix today's evidence (all S):** UX-1, UX-2, UX-3, UX-6, PKG-3, SCR-1, DEV-1.
2. **Safe and friendly defaults:** UX-4, UX-5, SEL-1, SEL-3, TERM-4.
3. **Getting xc to people:** PKG-1, PKG-2, PKG-5, DEV-5.
4. **Contracts for scripts:** SCR-2, SCR-3, SCR-4.
5. **Then the depth:** VIEW-5, FLOW-3's remote reading, PKG-4, SCR-6's bindings.

---

## U0 — Fix what trips people today

### UX-1 — Errors that say what happened and what to do · P0 · S

**Why:** the evidence table above has three classes of bad error. Some are internal reads that
leak out (`failed to fill whole buffer`). Some repeat themselves (`p/a.txt: … File exists: File
exists`). Some stop without a way out (no `--overwrite` hint, no member suggestion). The pip-style
layout already shows causes on a terminal. Next, the content has to be right.

**Scope:**

- Detection failures become `error: not_an_archive` with what xc *did* find. For example, "loose.txt
  is UTF-8 text, not an archive", or "s.txt.zst is a zstd stream with no tar inside; use `xc
  decompress`" (see also FLOW-9). This uses BRW-7's probe from [backlog.md](backlog.md).
- Each error kind gets an optional **hint** line, printed after the causes as pip's `hint:`:
  - conflict: `--overwrite`, `--skip-existing`, or `-C another/dir`;
  - unknown suffix: the list of suffixes;
  - a level out of range: that format's range, plus the presets from
    [USE-5](backlog-features.md);
  - a missing member: the closest names by edit distance and by base name
    (`did you mean p/a.txt?`).
- Collapse repeated layers: when a cause only repeats its context, keep one. `Error::layers()`
  already drops exact duplicates. Extend it to OS messages repeated inside their context, and to
  member paths that appear twice.
- Errors name the user's own words: the path as typed, not the canonical one; the member as
  listed.
- When stderr isn't a terminal, errors stay one line (`xc: …`), and the hint follows as
  `xc: hint: …`.

**Done when:** a table-driven test runs every row of the evidence table and snapshots stderr
(DEV-5), and none of the snapshots contains an internal read message, a repeated phrase, or a dead
end without a hint.

### UX-2 — Help that teaches · P0 · S

**Why:** `--help` is the manual most people read. Several arguments have no text at all. The
level ranges are only in the README, and the top-level examples are the only examples.

**Scope:**

- Help text for every argument and flag, with `--level` giving the range for each format and the
  default.
- Two to four examples under each subcommand's `--help`, taken from the real use cases above.
- `xc help formats`: suffixes, what each format can and can't do in this build (from the
  capability query, API-8), and the default level.
- `xc help levels` and `xc help presets` show the measured trade-offs from USE-5.
- `-h` stays short and `--help` is long, as clap does now. Add a "see also `man xc`" footer.
- Snapshot the help output (DEV-5) so changes show up in review.

**Done when:** no argument in any `--help` is blank, and each subcommand's help shows at least two
examples that pass as tests (DEV-5's trycmd).

### UX-3 — Progress on every command that takes time · P0 · S

**Why:** every subcommand accepts `--progress`, but only `create` and `compress` draw anything.
Extracting a 12 GB archive, decompressing, listing a big tar or running `cat` over a slow pipe are
all silent, and `--progress always` is quietly ignored.

**Scope:**

- Pass `cli.progress` to extract, list, cat, decompress and info. Each gets a job header
  ("Extracting backup.tar.zst into restored/") and a summary.
- For list, `--progress` draws on stderr while the listing streams to stdout. Progress hides while
  stdout is a terminal, so the two don't overlap.
- When a command can't measure progress, it draws the spinner and phase rather than nothing.
- Remove `--progress` from commands where it can never apply (`worker`), instead of accepting and
  ignoring it.

**Done when:** a PTY test, as in `progress_tty.rs`, sees a header, live rows and a summary for
extract and decompress, and `--progress always` produces log lines for every command that does I/O.

### UX-4 — Extract into a sensible place by default · P0 · S

**Why:** `xc extract p.tar.gz` writes into the current directory. That's fine for an archive with
one top-level folder, and a mess for one with 300 loose files. Most people never pass `-C`.

**Scope:**

- Without `-C`, use [EXT-6](backlog.md)'s smart "Extract here":
  - a single top-level folder is extracted as it is;
  - anything else goes into a new folder named after the archive (`p/`, then `p-2/` if that
    exists).
- The summary says where things went: "Extracted 841 entries into p-2/ (the archive has several
  top-level entries)".
- `-C .` keeps today's behaviour for people who want it. `--here` is an alias for that.
- Raw compressed files extract next to themselves (FLOW-9).

**Done when:** tests cover a single root, several roots, a single file and an empty archive, both
without `-C` and with `-C .`. The man page and README explain the rule in one sentence.

### UX-5 — Conflicts that don't end the job · P0 · M

**Why:** today the first existing file stops the whole extraction with an error, and the files
already written stay. People need to choose: replace, keep, or rename. They also need to see the
choice in a summary, not as a crash.

**Scope:**

- **Flags:** `--overwrite` (exists), `--skip-existing`, `--keep-newer`, `--rename` (`a (2).txt`)
  and `--backup` (`a.txt~`), mapped onto [EXT-5](backlog.md)'s policies.
- **On a terminal without a policy:** ask, using [API-6](backlog.md)'s questions: "p/a.txt
  exists (2 KiB, newer). [o]verwrite [s]kip [r]ename, [a]ll / [n]one, [d]iff, [q]uit". Only on a
  TTY. Scripts never get a prompt (SCR-3).
- **Summary:** "Extracted 812, skipped 29 existing (use --overwrite to replace)".
- **Identical files:** with `--skip-identical`, a file with the same size and contents isn't a
  conflict at all (see SCR-4).

**Done when:** each policy has a test with a mix of newer, older and identical files, and a PTY
test answers the prompt for "all".

### UX-6 — Default output names for single files · P0 · S

**Why:** `gzip f`, `xz f` and `zstd f` all write `f.gz`, `f.xz` and `f.zst`. `xc compress f`
refuses because `<OUTPUT>` is required. The same goes for `xc decompress f.zst`.

**Scope:**

- `OUTPUT` becomes optional:
  - `compress f` writes `f.zst`, or the suffix from `--format`;
  - `decompress f.zst` writes `f`, and a name without a known suffix writes `f.out` plus a
    warning.
- `-c/--stdout` writes to standard output.
- Several inputs mean one output each, with a combined summary.
- `--keep` is the default (unlike gzip). `--rm` removes the input after a verified write, for
  people who want gzip's behaviour.

**Done when:** the defaults are tested for each codec, an unknown suffix and several inputs, and
the man page lists them.

### UX-7 — Short forms, and help for old habits · P1 · S

**Why:** `xc x`, `xc l` and `xc c` are natural to type. People also bring habits from tar
(`xc -xzf a.tgz`), ouch (`ouch decompress`), atool (`aunpack`) and 7z (`7z x`).

**Scope:**

- Visible aliases: `c`/`create`, `x`/`extract`, `l`/`ls`/`list`, `t`/`test` once
  [VER-1](backlog.md) exists, and `i`/`info`.
- A tar-style first argument (`-xzf`, `cvf`) fails with a hint: "xc uses `xc extract a.tgz`; for
  tar's exact flags use `xct -xzf a.tgz`".
- `xc unzip`, `xc untar` and similar are *not* added, because the hint is enough.
- Verbless use stays [USE-4](backlog-features.md).

**Done when:** aliases appear in `--help`, and the tar-habit hint has a test for `-xf`, `-czf` and
`xvf`.

---

## U1 — Choosing what goes in and comes out

### SEL-1 — Members by name and glob · P0 · M

**Why:** `xc extract a.zip docs/` is refused today, and so are lists and `cat` filtered by pattern.
Extracting one file from a large archive is one of the most common tasks there is.

**Scope:**

- **Positional members** after the archive for extract, list and test. A directory name selects
  its subtree.
- **Patterns:** globs with `**` (`'**/*.md'`), with `--exclude` and `--exclude-from`.
- **Matching rules:** case-sensitive by default, and `-i` for ZIPs made on Windows. A leading
  `./` and a trailing `/` are ignored.
- **No match:** a pattern that matches nothing is an error with suggestions (UX-1), unless
  `--allow-empty` is given.
- **Fast paths:** for ZIP and seekable tar.zst, selection reads only the selected members
  ([EXT-1](backlog.md), [SEEK-1](backlog-features.md)).

**Done when:** selection by name, directory, glob and exclude is tested in every format, and
extracting one member from the seekable csearchv3 archive takes well under a second.

### SEL-2 — Leave things out when creating · P1 · S

**Why:** archiving a project shouldn't pick up `target/`, `node_modules/`, `.git/` or editor
swap files unless you ask for them. `xct` already has `--exclude-vcs` and `--exclude-caches`, but
`xc` doesn't.

**Scope:**

- `--exclude`, `--exclude-from` and `--exclude-vcs` (shared with xct's matcher).
- `--gitignore` honours `.gitignore` files. `--git` archives exactly the files git tracks, like
  `git archive` but working-tree aware.
- `.xcignore`, read when present.
- `--dry-run` (SEL-4) shows what was left out and why.
- The default stays "everything", so nothing is excluded silently. The summary says when
  something was excluded: "skipped 12,034 entries by .gitignore".

**Done when:** each mechanism has a fixture test, and `--git` matches `git ls-files` on xc's own
repository.

### SEL-3 — Paths stored the way people expect · P0 · S

**Why:** `xc create abs.tar /tmp/…/ux/p` stores the whole absolute path, minus its leading slash.
Almost everyone wanted `p/…`. Release tarballs want a `myproj-1.2/` prefix. GUIs want explicit
mappings ([CRT-1](backlog.md)).

**Scope:**

- An absolute input is stored relative to its parent, so `/srv/data/p` becomes `p/`. The full
  path is kept only with `--absolute-names`. Relative inputs are unchanged.
- `-C dir` for create resolves inputs from `dir`, as tar does.
- `--prefix myproj-1.2/` adds a top-level folder.
- `--as src=dst` renames one input inside the archive.
- `--dry-run` and `--verbose` show the stored names.

**Done when:** absolute, relative, `..`, `-C`, `--prefix` and `--as` cases are tested, and the
change is called out in the changelog because it changes stored names.

### SEL-4 — Dry runs · P1 · S

**Why:** "what would this do?" before writing anything. That matters for create (what's
included, how big it is) as much as for extract ([EXT-2](backlog.md) covers the engine's plan).

**Scope:**

- `--dry-run` on create: the entries, total size, excluded counts and an estimated output size
  ([CRT-7](backlog.md)).
- `--dry-run` on extract: where the files would go, conflicts by policy, and refused unsafe
  entries.
- Output in the long-listing format (VIEW-1), or `--json` (SCR-2).

**Done when:** a dry run writes nothing, which a test checks by inspecting the filesystem, and its
plan matches what the real run then does.

---

## U2 — Seeing what's inside

### VIEW-1 — A long listing worth reading · P0 · S

**Why:** `xc list` prints names only. People want sizes, dates and permissions, like `ls -l` and
`tar -tv`, plus what only an archiver knows: compressed size and ratio.

**Scope:**

- `xc list -l`: mode, owner, size, compressed size where the format has it, ratio, date, and the
  name with `-> target` for links.
- Sizes in binary units with `-h`, the default on a terminal.
- A footer with entry, file and directory counts, total size and ratio.
- `--tree` shows an indented tree. `--sort=name|size|date` and `-r` reverse it.
- On a terminal, names follow `LS_COLORS`, so folders and executables look as they do in `ls`.

**Done when:** golden tests (DEV-5) cover a tar, ZIP, 7z and RAR fixture in each view, at 80 and
120 columns.

### VIEW-2 — `xc info` that answers the next question · P1 · S

**Why:** `xc info` already shows format, counts and sizes. People usually want to know next
whether it's safe, what made it, and where the space goes.

**Scope, adding to [BRW-5](backlog.md):**

- **Safety:** entries that would be refused (absolute paths, `..`, links outside the
  destination), the expansion ratio, and whether it would spill into the current folder (UX-4).
- **Where the space goes:** the five largest members, and size by file type.
- **Creator hints:** the tool and OS that made a ZIP, and GNU, PAX or ustar for a tar.
- **For seekable tar.zst:** frame size and count, which is already shown.
- Every field is also in `--json`.

**Done when:** a crafted "evil" fixture (absolute paths, `..`, a high ratio) shows all three
warnings, and a clean archive shows none.

### VIEW-3 — Read a member comfortably · P1 · S

**Why:** `xc cat` writes bytes, which is right for pipes. On a terminal, people want to read the
file.

**Scope:**

- `xc view ARCHIVE MEMBER` (or `cat` on a TTY with `--pager`) opens text in `$PAGER`, using `bat`
  when it is installed for highlighting.
- It refuses to dump binary to the terminal, showing a size and type summary instead
  (`--force` to dump anyway).
- `xc cat` is unchanged when stdout is a pipe.

**Done when:** text, binary and UTF-16 members behave as described in a PTY test.

### VIEW-4 — Long output that pages itself · P2 · S

**Why:** `xc list` on 1.3 million entries scrolls past in a blur.

**Scope:**

- On a terminal, `list` and `info` pipe through `$PAGER` (`less -FRX` by default) when the output
  is taller than the screen, as git does. `--no-pager` and `XC_PAGER` control it.
- Never when stdout is not a terminal.

**Done when:** the pager starts only on a TTY with long output, and a script's output is
byte-for-byte unchanged.

### VIEW-5 — Browse an archive in the terminal · P2 · L

**Why:** the GUI is the main browsing experience ([backlog.md](backlog.md)), but many people live
in a terminal or over SSH. The engine already has the index, the tree model and previews
(BRW-2 to BRW-4).

**Scope:**

- `xc browse ARCHIVE`: a ratatui view in the same crimson palette, with a folder tree on the left
  and a preview on the right.
- Search, mark members, and press `x` to extract the marks with UX-5's conflict prompt.
- Nested archives open in place ([BRW-8](backlog.md)).

**Done when:** csearchv3's 1.8 million entries browse smoothly once indexed, and the view is usable
at 80×24.

---

## U3 — Everyday workflows

### FLOW-1 — Backups people can trust · P1 · M

**Why:** backups are the main reason people archive, and the first time they find out a backup is
bad is usually when they restore it.

**Scope:**

- **Dated names:** `{date}`, `{time}` and `{host}` placeholders in the archive name
  (`xc create 'home-{date}.tar.zst' ~/`).
- **Verification:** `--verify` re-reads after writing ([VER-2](backlog.md)) and reports "verified
  841 entries".
- **Checksums:** `--checksum` writes a `.sha256` file next to the archive, and `xc verify
  a.tar.zst` checks it.
- **Unreadable files:** reported as grouped warnings (TERM-6). They don't fail the backup unless
  `--strict` is given.
- **Incremental backups:** documented as a recipe, `xct -g` with snapshots, until xc has its
  own incremental mode.
- A docs page, "Backing up with xc", covering cron, systemd timers and restore drills.

**Done when:** the recipe page's commands run as tests, and `--verify` catches a corrupted byte
injected after writing.

### FLOW-2 — Archives that open cleanly on Windows and macOS · P1 · S

**Why:** ZIPs from macOS carry `__MACOSX/` and `._*` files. ZIPs from Windows tools use legacy
code pages. ZIPs from Linux carry Unix permissions that Explorer ignores. Recipients see junk or
broken names.

**Scope:**

- **Reading:** skip `__MACOSX/`, `._*` and `.DS_Store` when extracting (`--keep-mac-metadata`
  keeps them). Detect and convert legacy code-page names, with [BRW-6](backlog.md) for the
  encoding work.
- **Writing:** `--for windows|mac|portable` writes ZIPs with UTF-8 name flags, no Unix-only
  extras, sanitized names (reserved names such as `CON`, trailing dots, `:`), and a warning for
  paths longer than 260 characters.
- Creating a ZIP never includes `.DS_Store` unless asked.

**Done when:** fixtures made by macOS Archive Utility and Windows Explorer extract without junk,
and a `--for windows` ZIP passes a name-validity check.

### FLOW-3 — Pipes, SSH and remote archives · P1 · M

**Why:** `xc create - dir | ssh host xc extract - -C dst` already streams, but neither end can show
a percentage, and archives on servers have to be downloaded before you can look inside.

**Scope:**

- `--size-hint BYTES` gives the receiving end a total. On create the sender knows it and prints it
  on stderr for the user to pass along.
- `xc list` and `xc cat` read `https://` URLs with HTTP range requests for ZIP (central directory
  at the end) and seekable tar.zst (the seek table at the end). Other formats stream.
- Retries and a clear error when a server doesn't support ranges.
- A docs recipe for copying between hosts with progress on both ends.

**Done when:** listing a 10 GB ZIP over HTTP reads less than 1 MiB, and `xc cat` of one member from
a remote seekable tar.zst downloads only its frames.

### FLOW-4 — Release tarballs · P1 · S

**Why:** maintainers want byte-identical tarballs from the same tree, with a version prefix, and
checksums to publish.

**Scope:**

- `--reproducible`, from [CRT-6](backlog.md): sorted entries, `SOURCE_DATE_EPOCH` for times,
  owner 0:0, normalized modes and no atime or ctime.
- Works with `--prefix` (SEL-3), `--git` (SEL-2) and `--checksum` (FLOW-1).
- A docs recipe with a GitHub Actions snippet.

**Done when:** two runs on different machines and umasks produce identical bytes, as the
interoperability suite checks, for tar.gz, tar.zst and ZIP.

### FLOW-5 — Convert and recompress · P1 · S

**Why:** "turn this RAR into something everyone can open" and "squeeze this old tar.gz harder" are
common. Today they need an extract to disk and a re-create.

**Scope:**

- `xc convert in.rar out.tar.zst` streams between formats, using [CRT-5](backlog.md).
- `xc recompress a.tar.gz --level 19 --format tar.zst` writes the new archive and keeps the old one
  until the new one is verified.
- The summary compares sizes: "71.3 MiB → 52.0 MiB (−27%)".
- Losses are reported, for example "Unix permissions can't be stored in this format".

**Done when:** conversion between every readable and every writable format keeps member contents
identical, and metadata losses are listed in the summary.

### FLOW-6 — Data sets: many files, shards and random access · P2 · M

**Why:** data and ML users archive millions of small files, ship them in shards, and read random
samples. Today they stitch this together from tar, split and custom indexes.

**Scope:**

- `--split-size 1G` writes complete, independent shards (`data-000.tar.zst` …) at member
  boundaries, the layout WebDataset expects. This is different from multi-volume
  ([FMT-1](backlog.md)).
- Shards are seekable tar.zst by default, so `xc cat` and SEEK-1 give random access.
- `xc list --json` on all shards, with one index per shard.
- The many-small-files speed work is [SPD-3](backlog-features.md) and
  [CMP-1](backlog-features.md).

**Done when:** a 1-million-file data set shards with every member in exactly one shard, and reading
a random member from any shard decodes one frame.

### FLOW-7 — Logs: search, append and read the end · P1 · M

**Why:** rotated logs are archived constantly and read in a hurry during incidents.

**Scope:**

- `xc grep` is [USE-1](backlog-features.md).
- `xc append logs.tar.zst new.log` adds members to a seekable tar.zst by writing new frames and a
  new seek table, without recompressing what's there. Only xc's own seekable archives qualify, and
  anything else gets a clear error.
- `xc cat --tail N` and `--range A-B` read the end or a byte range of a member, decoding only the
  frames involved.

**Done when:** appending to a 10 GB seekable archive takes time proportional to the new data, and
`--tail` on the last member decodes one or two frames.

### FLOW-8 — Change an archive in place · P1 · L

**Why:** "add this file", "remove that secret I archived by mistake" and "rename a folder" all
need a full rebuild today. The engine work is [CRT-4](backlog.md). This item is the CLI around it.

**Scope:**

- `xc add`, `xc rm` and `xc mv` with the same member selection as SEL-1.
- Atomic publication as with create, a summary of what changed, and `--dry-run`.

**Done when:** each command works on tar, tar.zst, ZIP and 7z, and an interrupted edit leaves the
original intact.

### FLOW-9 — Open anything that looks like an archive · P0 · M

**Why:** people don't know whether `foo.zst` is "an archive" or "a compressed file", whether a
`.jar` is a ZIP, or that a `.deb` is an `ar` file. They type `xc extract` and expect it to work.
Today a raw `.zst` fails with `failed to fill whole buffer`.

**Scope:**

- **Raw compressed files:** `xc extract f.log.zst` decompresses to `f.log` (as UX-6), and `xc
  list f.log.zst` shows the one stream as a single entry with its sizes.
- **ZIPs under another name:** `.jar`, `.war`, `.apk`, `.whl`, `.cbz`, `.epub`, `.docx`, `.xpi`,
  `.vsix` and `.nupkg` are ZIPs, detected by content.
- **Read-only formats through libarchive** ([FMT-2](backlog.md)): `.deb`, `.rpm`, `.iso`,
  `.cpio`, `.ar`, `.cab`, `.lha`, `.xar`/`.pkg`, `.dmg` where possible, and `.tar.lz4`/`.lz`.
- `xc info` names the format family ("Debian package (ar), containing data.tar.zst"), and nested
  archives open as [BRW-8](backlog.md).

**Done when:** a fixture of each listed type lists and extracts, and a raw stream of each codec
extracts to the expected name.

### FLOW-10 — Passwords without pain · P1 · M

**Why:** encrypted ZIPs and 7z files are everywhere in business email. The engine work is
[ENC-1 to ENC-3](backlog.md). The CLI has to make secrets easy to supply and hard to leak.

**Scope:**

- An interactive prompt on a TTY (no echo), `--password-file`, and `--password-fd`. Passwords on
  the command line are refused, because they show up in process lists and shell history.
- A wrong password is reported as `error: wrong_password` with a hint, not as corruption.
- Creating an encrypted archive warns when the format's encryption is weak (ZipCrypto) and
  suggests AES or 7z.

**Done when:** each way of supplying a password has a test, and no test finds the password in
`ps`, the shell history or any log line.

---

## U4 — Terminal polish

### TERM-1 — Quiet and verbose · P1 · S

**Why:** cron wants silence unless something goes wrong. Debugging wants to see every file. Today
there's only `--progress`.

**Scope:**

- `-q/--quiet`: errors and the final warning summary only.
- `-v/--verbose`: each entry as it's added or extracted, like `tar -v`, on stderr so stdout stays
  clean.
- `-vv`: also the decisions (excluded by, renamed because, skipped since).
- They combine with `--progress` predictably: verbose lines scroll above the live rows.

**Done when:** each level's output is snapshotted for create and extract, and `-q` with no problems
prints nothing.

### TERM-2 — Progress for the parts that are slow today · P1 · S

**Why:** before totals are known, the scan of a large tree shows only "Scanning" for many seconds.
Extraction of solid archives and external helpers show a phase but no sense of movement.

**Scope:**

- The scan counts what it has found ("Scanning · 412,033 files · 38.1 GiB").
- The time-left estimate is held back until the rate is stable, and shown as a range at first.
- Extraction shows files done out of the total.
- On narrow terminals the existing field-dropping rules apply.

**Done when:** the csearchv3 scan shows counts climbing, and the time-left estimate in the first 5 s
never differs from the real time by more than a factor of two.

### TERM-3 — Accessible output · P1 · S

**Why:** colour must not be the only signal, spinners are noise for screen readers, and CI logs
want periodic lines rather than redraws.

**Scope:**

- `--progress=plain`: a short, complete sentence every few seconds ("Creating backup.tar.zst: 42%,
  1.2 GiB of 2.9 GiB, 310 MiB/s, about 6 s left"). Chosen automatically when `TERM=dumb`.
- Done and failed are marked with ✓ and × as well as colour, which is already the case. Check
  every other coloured field the same way.
- CI detection (`CI`, `GITHUB_ACTIONS`) switches to plain progress, with GitHub's `::group::`
  around verbose output.

**Done when:** a screen-reader pass (Orca over a Linux terminal) reads progress and errors
sensibly, and the CI log of a large create is under 100 lines.

### TERM-4 — A summary for every command · P0 · S

**Why:** create ends with a clear summary. Extract, decompress and cat end in silence, so you can't
tell what happened without running `ls`.

**Scope:**

- "Extracted 841 entries (240.8 MiB) into restored/ in 1.9 s".
- "Decompressed f.log.zst → f.log (71.3 MiB → 240.8 MiB)".
- Skips, conflicts, refused entries and warnings get one line each, with counts.
- Shown only on a terminal or with `--progress always`, and never on stdout.

**Done when:** each command's summary is snapshotted, and the counts match the receipts from
[API-7](backlog.md).

### TERM-5 — Interruptions that explain themselves · P1 · S

**Why:** after Ctrl-C people wonder whether the old archive is gone or half the files are written.
xc already publishes atomically and cancels cleanly, but it doesn't say so.

**Scope:**

- On interrupt: "Interrupted. backup.tar.zst is unchanged; nothing was written", or for extract,
  "Interrupted after 312 of 841 entries in restored/".
- A second Ctrl-C exits at once.
- Exit status 130.

**Done when:** a PTY test sends SIGINT mid-create and mid-extract and checks the message and exit
status.

### TERM-6 — Warnings grouped, not scattered · P1 · S

**Why:** a backup of a home folder can hit thousands of sockets, permission errors and vanished
files. Printed one by one, they bury the summary.

**Scope:**

- Collect warnings by kind. Print the first few of each kind as they happen, then a grouped
  summary at the end ("2,103 files couldn't be read (permission denied), e.g. …").
- `--warnings-file` writes all of them.
- `--strict` turns warnings into a failure.

**Done when:** a fixture with a thousand unreadable files prints at most about 15 warning lines,
and the warnings file lists all of them.

### TERM-7 — Colour controls and light terminals · P1 · S

**Why:** today colour follows only `NO_COLOR`, `TERM` and `COLORTERM`. People expect a flag and
`CLICOLOR_FORCE`. The palette was tuned on a dark background: on a light one, the dark grey bar
track reads as nearly black, and the muted grey is faint.

**Scope:**

- `--color=auto|always|never`, plus `CLICOLOR` and `CLICOLOR_FORCE`.
- Detect a light background (an OSC 11 query with a short timeout, or `COLORFGBG`) and switch to a
  light palette: a darker crimson, a light grey track and darker muted text.
- `XC_COLORS` overrides single roles.
- Check contrast of every role against both backgrounds with the same rules as the dataviz
  palette checks.

**Done when:** both palettes meet 4.5:1 contrast for text roles, and a light-terminal recording looks
as deliberate as the dark one.

---

## U5 — Configuration and environment

### CFG-1 — A configuration file · P1 · S

**Why:** people who always want `tar.zst` at level 19, or `--skip-existing`, shouldn't have to
type it every time.

**Scope:**

- `~/.config/xc/config.toml` (XDG) sets defaults: format and level or preset, progress and colour,
  conflict policy, excludes, and verify-after-create.
- `XC_*` environment variables override it, and flags override both.
- `xc config` prints the effective settings and where each came from. `--no-config` ignores the
  file.
- Unknown keys are warnings, not errors.

**Done when:** precedence is tested (file, environment, flag), and `xc config` shows the source of
every value.

### CFG-2 — Respect the environment people already set · P1 · S

**Why:** tools users already know read these variables, and the same settings should carry over.

**Scope:**

- `ZSTD_CLEVEL` and `ZSTD_NBTHREADS`, `XZ_DEFAULTS` (level only), `SOURCE_DATE_EPOCH`, `TMPDIR`
  for staging, `PAGER`, `NO_COLOR` and `CLICOLOR_FORCE`.
- `TAR_OPTIONS` already applies to `xct` only.
- Each one is documented in the man page's ENVIRONMENT section.

**Done when:** each variable has a test and a man page entry.

### CFG-3 — Threads and memory on small machines · P1 · S

**Why:** the seekable writer budgets 2 GiB and uses every core. That's right on a workstation, and
wrong in a 512 MiB container or on a Raspberry Pi.

**Scope:**

- `-T/--threads N` and `--memory-limit SIZE` for every codec that uses threads.
- Defaults come from the cgroup CPU and memory limits when there are any.
- The summary or `-v` says what was chosen ("8 threads, 32 MiB frames, 1.5 GiB budget").

**Done when:** in a container limited to 512 MiB, creating a large tar.zst stays under the limit
without flags.

---

## U6 — Getting xc onto machines

### PKG-1 — Prebuilt releases · P0 · M

**Why:** `cargo install --git` needs Rust, a C toolchain and the libarchive headers. Most people
stop there.

**Scope:**

- Tagged GitHub Releases with Linux x86-64 and aarch64 binaries, statically linked (musl, with
  libarchive built in).
- `SHA256SUMS`, signatures (minisign or Sigstore), and a short install script that verifies them.
- `cargo binstall` metadata.
- The release notes come from the changelog (DEV-6).

**Done when:** a fresh Debian, Fedora, Arch and Alpine container can install from a release and
run the smoke test (`scripts/smoke-linux-package.sh`) without a compiler.

### PKG-2 — Package managers · P1 · M

**Why:** people trust and update through their package manager.

**Scope:**

- An AUR package (`xcompress` and `xcompress-bin`).
- A Homebrew tap, once PKG-4 brings macOS.
- `.deb` and `.rpm` from cargo-deb and cargo-generate-rpm attached to releases.
- A Nix flake.
- A container image (`ghcr.io/s4njee/xcompress`) for CI use.
- Publish `xc-core` to crates.io (SCR-6). The `xc` crate name is probably taken, so the CLI crate
  needs a name decided first.

**Done when:** each channel installs the same version, with man pages and completions in place.

### PKG-3 — Shell completions and man pages everywhere · P0 · S

**Why:** there are no completion scripts at all today. Completion is the cheapest way to make
flags discoverable.

**Scope:**

- `xc completions bash|zsh|fish|powershell|elvish` via `clap_complete`, including the `xct`
  equivalents.
- Man pages kept in step with `--help`. Generate them with `clap_mangen` or test the hand-written
  ones for drift.
- Packages install both.
- Member-path completion builds on this as [USE-3](backlog-features.md).

**Done when:** a test fails if a flag exists in `--help` but not in the completions or the man
page.

### PKG-4 — macOS and Windows · P2 · L

**Why:** half of the people who receive archives aren't on Linux, and the GUI will need both.

**Scope:**

- **macOS:** extended attributes, quarantine marks ([EXT-8](backlog.md)) and APFS clones where
  helpful.
- **Windows:** path rules (drive letters, reserved names, long paths), ACLs left alone, Explorer
  ZIPs (FLOW-2), console colour through the same theme module, and a scoop or winget package.
- CI runs on both.

**Done when:** the interoperability matrix runs on macOS and Windows runners with the same pass
list as Linux, minus documented platform differences.

### PKG-5 — `xc doctor` · P1 · S

**Why:** "it doesn't work on my machine" reports need the same few facts every time, and users
can't tell which optional parts they have.

**Scope:**

- `xc doctor` prints:
  - version, commit and build features;
  - the libarchive version and which formats it enables;
  - whether `rar` is on the `PATH`;
  - bzip3 support;
  - locale, terminal size, colour depth and Unicode support as xc detected them;
  - the config file in use, and the temporary directory and its free space.
- `--json` for bug reports, with paths and names redacted.

**Done when:** the bug-report template (DEV-6) asks for its output, and every optional feature
appears in it with on or off and the reason.

---

## U7 — Scripts, CI and automation

### SCR-1 — Exit codes that mean something · P0 · S

**Why:** today every failure exits 1 and usage errors exit 2. Scripts need to tell "not found" from
"corrupt" from "conflict" from "interrupted" without parsing English.

**Scope:**

- Map `Error::code()` kinds to documented exit codes:
  - 0: success;
  - 1: general failure;
  - 2: usage;
  - 3: not found;
  - 4: not an archive or unsupported;
  - 5: corrupt or failed verification;
  - 6: conflict or refused entries;
  - 7: done with warnings, only under `--strict`;
  - 130: interrupted.
- Document the table in the man page under EXIT STATUS and in `docs/errors.md`.
- Keep it stable from 1.0.

**Done when:** each code has a test that produces it, and the man page table is checked against the
code.

### SCR-2 — Machine-readable output everywhere · P0 · M

**Why:** `xc info --json` exists, but `list`, `extract`, `create` and errors have no structured
output. People end up parsing human text that will change.

**Scope:**

- `--json` (a single document) and `--jsonl` (one object per entry or event) on list, extract,
  create, test and convert.
- The output is the engine's receipt and entry types ([API-7](backlog.md),
  [BRW-1](backlog.md)) with a `schema_version` field.
- `--error-format=json` writes errors as `{code, message, causes, hint}` on stderr.
- `-0` writes NUL-separated names for `xargs -0`.
- A `--format '{path}\t{size}'` template for quick one-liners.
- A JSON Schema file in `docs/` for each document type.

**Done when:** every JSON output validates against its published schema in tests, and changing a
field without bumping the schema fails CI.

### SCR-3 — Never hang a script · P0 · S

**Why:** a prompt in a cron job hangs forever. UX-5's interactive conflict prompt must not reach
scripts.

**Scope:**

- Prompts appear only when both stdin and stderr are terminals.
- `--no-input` forces that off, and `--yes` accepts the default answer.
- With no terminal and no policy, a conflict fails with the hint from UX-1 instead of asking.
- A test runs every command with stdin closed and a 10 s timeout.

**Done when:** that test passes for every command and every question kind in
[API-6](backlog.md).

### SCR-4 — Idempotent extraction for provisioning · P1 · S

**Why:** Ansible, Dockerfiles and setup scripts run extraction over and over. Re-running should be a
no-op that reports "unchanged", not a conflict or a full rewrite.

**Scope:**

- `--skip-identical` compares size and mtime, then contents when needed, and doesn't touch
  identical files.
- `--json` reports changed, unchanged and skipped counts, so tools can report "changed" correctly.
- `--sync` also removes files that the archive no longer has, within the selected subtree, and
  only when asked.

**Done when:** a second run over the same tree writes nothing (checked by inode and mtime), and
`--sync` removes exactly the deleted files.

### SCR-5 — CI building blocks · P2 · S

**Why:** CI pipelines constantly pack and unpack caches and artifacts.

**Scope:**

- A `setup-xc` GitHub Action that installs a release binary with checksum verification (PKG-1).
- A docs page with recipes: caching `target/` with tar.zst, uploading artifacts, Dockerfile
  `RUN xc extract …` without leaving the archive in a layer, and GitLab CI.
- Plain progress in CI (TERM-3).

**Done when:** the action is used by xc's own CI, and every recipe runs in a test workflow.

### SCR-6 — A pleasant library for developers · P1 · M

**Why:** `xc-core` is built to be embedded, but it isn't on crates.io, has no examples directory,
and only Rust can use it.

**Scope:**

- Publish `xc-core` with docs.rs pages, feature-flag documentation and
  [API-10](backlog.md)'s stability policy.
- An `examples/` directory:
  - list an archive;
  - extract with a progress callback;
  - cancel a job from another thread;
  - answer a conflict question;
  - read one member of a seekable tar.zst.
- A small async adapter (a `tokio` feature that turns the event channel into a `Stream`).
- Python bindings (PyO3, `pip install xcompress`) for listing, reading members and extracting,
  aimed at data users (FLOW-6). Investigate a C ABI later.

**Done when:** each example compiles and runs in CI, docs.rs builds without warnings, and the Python
package reads a member of a seekable tar.zst in a test.

---

## U8 — Contributor experience

### DEV-1 — CONTRIBUTING.md · P0 · S

**Why:** a new contributor today has to piece together prerequisites from the README, the CI file
and the test sources. Interoperability tests need GNU tar 1.35, 7-Zip, RARLAB and Python, and it
isn't obvious which are optional.

**Scope:**

- Prerequisites per distribution: apt, pacman, dnf, brew once macOS lands.
- How the workspace is laid out and where a change belongs (engine, `xc`, `xct`).
- How tests are grouped, and which ones skip when a tool is missing.
- How to add a fixture, how to record the demo (`scripts/record-demo.py`), and the commit style.
- How to report a security issue (DEV-6).

**Done when:** someone new to the project goes from clone to a passing `cargo test` by following
only that file, on a fresh Arch and a fresh Ubuntu container.

### DEV-2 — One command for each chore · P1 · S

**Why:** CI's steps are a long YAML file, and the README repeats some of them. Local runs drift from
CI.

**Scope:**

- A `justfile` (or `cargo xtask`) with these tasks:
  - `ci`: the same steps as the workflow, which also calls these tasks;
  - `test-fast`: no interoperability tools needed;
  - `interop`;
  - `demo`: re-record the README video;
  - `bench`;
  - `fixtures`;
  - `msrv`;
  - `release`.

**Done when:** the CI workflow calls the same tasks, so there's one definition of "CI passes".

### DEV-3 — A fast inner loop · P1 · S

**Why:** the full suite runs more than 330 tests, many of them spawning processes. Contributors
need a fast subset and reliable caching.

**Scope:**

- cargo-nextest configuration with test groups (unit, CLI, PTY, interop).
- `TMPDIR` on tmpfs documented for speed.
- `Swatinem/rust-cache` in CI, which has no caching today.
- Slow tests marked and skipped by `test-fast`.
- A timing report in CI that flags tests over 5 s.

**Done when:** `just test-fast` finishes in under 30 s on a laptop, and a cached CI run is at least
twice as fast as an uncached one.

### DEV-4 — A reproducible dev environment · P2 · S

**Why:** interoperability results depend on exact tool versions (GNU tar 1.35, 7-Zip, RARLAB).
"Works on my machine" differences waste review time.

**Scope:**

- A devcontainer and a Nix dev shell that pin the toolchain, libarchive, GNU tar 1.35, 7zz, the
  reference compressors and Python.
- The `rar` helper is optional and documented, because of its license.

**Done when:** the interop suite passes in the devcontainer with no tests skipped except RAR
creation.

### DEV-5 — Snapshot tests for everything users see · P0 · S

**Why:** help text, errors, listings, summaries and progress frames are the product's surface.
Today they're checked with `contains` assertions, so wording regressions slip through.

**Scope:**

- `trycmd` (or `snapbox`) cases in `tests/cmd/*.toml` for help, every error in the evidence table,
  `list -l`, summaries and `--json`.
- The same files are the examples in `--help` and the README, so documentation is tested.
- PTY frames at fixed widths are snapshotted with the timing removed.

**Done when:** UX-1, UX-2 and VIEW-1 land with snapshots, and a wording change shows as a reviewable
diff.

### DEV-6 — Project hygiene for a public repository · P1 · S

**Why:** xcompress is public now. People will file issues, send pull requests and report security
problems, and archive tools attract path-traversal reports.

**Scope:**

- `CHANGELOG.md` (Keep a Changelog), and release-plz or a tag-driven release workflow that feeds
  PKG-1.
- Issue templates (bug report with `xc doctor --json`, feature request, format request).
- A pull-request template with a checklist (tests, snapshots, docs, changelog).
- `SECURITY.md` with a private reporting address and a response time.
- A code of conduct, and labels for good first issues.

**Done when:** the files exist, GitHub shows the security policy, and the first tagged release is
cut from the changelog.

### DEV-7 — Fuzzing and hardening, in public · P1 · M

**Why:** archive readers parse untrusted input. Fuzzing is the most effective way to find crashes
in the tar, seek-table and index parsers, and visible fuzzing builds trust.

**Scope:**

- `cargo-fuzz` targets:
  - tar header parsing;
  - PAX and GNU extensions;
  - the seek-table reader and `FramedReader`;
  - the index cache loader;
  - format detection;
  - the libarchive adapter's entry conversion.
- A nightly CI job with a corpus seeded from the fixtures.
- Apply to OSS-Fuzz once the project is established.
- Crashers become regression tests.

**Done when:** each target runs nightly, and any crash opens an issue automatically.

### DEV-8 — A documentation site · P2 · S

**Why:** `docs/` holds more than 40 pages, and GitHub's file browser is a poor way to read them.

**Scope:**

- An mdBook (or Zola) site built from `docs/`, organized as:
  - Getting started;
  - Guides: backups, sharing, releases, CI, data sets;
  - Reference: CLI, formats, exit codes, JSON schemas, environment;
  - Embedding: xc-core, worker protocol;
  - xct.
- Search, published to GitHub Pages from CI, and linked from the README badges.

**Done when:** every page in `docs/` is reachable from the site's navigation, and broken links fail
the build.

---

## U9 — Trust you can see

### TRUST-1 — Explain every refusal · P1 · S

**Why:** xc refuses unsafe entries quietly and correctly. Users should see that it protected them,
and why.

**Scope:**

- Each refused entry is listed with its reason ("../../etc/passwd: outside the destination"),
  grouped as in TERM-6.
- The summary counts them.
- `xc info` warns before extraction (VIEW-2).
- `docs/security.md` explains the model: confinement with cap-std, symlink handling, atomic
  publication and limits.

**Done when:** the evil fixture's extraction lists each refusal with its reason, and the security
page is linked from `--help` and the README.

### TRUST-2 — Limits for archive bombs, shown to people · P1 · S

**Why:** [EXT-4](backlog.md) adds the engine limits. The CLI needs to show them in plain terms and
let people continue deliberately.

**Scope:**

- When an archive would expand past a limit (ratio, total size or entry count), say so with the
  numbers. On a TTY, ask before continuing. Elsewhere, fail.
- `--max-size`, `--max-entries` and `--max-ratio` override the limits, and the config file can set
  them.

**Done when:** a 42.zip-style fixture is stopped with a readable message, and the overrides let a
legitimate large archive through.

---

## Not planned here

- **Self-updating binaries.** Package managers and releases (PKG-1, PKG-2) do this better and more
  safely.
- **A FUSE mount.** It's an explicit non-goal in [backlog.md](backlog.md); FLOW-3 and SEEK-1 cover
  remote and random access.
- **Telemetry.** xc never phones home. If usage data is ever wanted, it will be opt-in and
  documented, and isn't planned.
- **Prior art to compare against:** ouch, atool and dtrx for convenience; 7-Zip and The
  Unarchiver for "open anything"; ripgrep, bat and fd for CLI polish; pip, cargo and uv for
  progress and errors; gh for scripting contracts (`--json`, exit codes).
