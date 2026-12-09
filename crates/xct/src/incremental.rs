//! GNU tar listed-incremental snapshots and dump directories.
use super::warnings::{Warning, Warnings};
use super::{Options, SplitByte, unquote};
use anyhow::{Context, Result, bail, ensure};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
use filetime::FileTime;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use xc_core::entry::{Destination, Kind, Source, atime, stripped};

const MAX_SNAPSHOT: u64 = 64 * 1024 * 1024;
const MAX_NANOSECOND: u32 = 999_999_999;
const MAX_NETWORK_FLAG: u8 = 1;
type Entries = BTreeMap<OsString, u8>;

pub(super) enum Mode {
    Standalone,
    Listed(PathBuf),
}

pub(super) fn show_field_ranges(out: &mut dyn Write) -> io::Result<()> {
    let fields = [
        ("nfs", 0, i128::from(MAX_NETWORK_FLAG)),
        ("timestamp_sec", i128::from(i64::MIN), i128::from(i64::MAX)),
        ("timestamp_nsec", 0, i128::from(MAX_NANOSECOND)),
        ("dev", 0, i128::from(u64::MAX)),
        ("ino", 0, i128::from(u64::MAX)),
    ];
    writeln!(out, "This tar's snapshot file field ranges are")?;
    writeln!(out, "   ({:<15} => [ min, max ]):\n", "field name")?;
    for (name, min, max) in fields {
        writeln!(out, "    {name:<15} => [ {min}, {max} ],")?;
    }
    writeln!(out)
}

fn field<'a>(rest: &mut &'a [u8], separator: u8) -> Result<&'a [u8]> {
    let (value, tail) = rest.split_once_byte(separator);
    *rest = tail.context("truncated incremental data")?;
    Ok(value)
}

fn numeric<T: std::str::FromStr>(bytes: &[u8]) -> Result<T> {
    std::str::from_utf8(bytes)?
        .parse()
        .ok()
        .context("invalid numeric field in incremental snapshot")
}

fn timestamp(seconds: &[u8], nanos: &[u8]) -> Result<FileTime> {
    let nanos = numeric(nanos)?;
    ensure!(nanos <= MAX_NANOSECOND, "invalid snapshot timestamp");
    Ok(FileTime::from_unix_time(numeric(seconds)?, nanos))
}

fn path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn child_name(name: &[u8]) -> Result<&OsStr> {
    ensure!(
        !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/'),
        "invalid child name in GNU dumpdir"
    );
    Ok(OsStr::from_bytes(name))
}

#[derive(Default)]
struct Snapshot {
    time: Option<FileTime>,
    directories: BTreeMap<PathBuf, Directory>,
}

struct Directory {
    network: bool,
    mtime: FileTime,
    device: u64,
    inode: u64,
    // Older text snapshots have no record of child names.
    children: Option<Entries>,
}

impl Directory {
    fn is_same(&self, new: &Self, check_device: bool) -> bool {
        self.inode == new.inode
            && (!check_device || self.device == new.device || (self.network && new.network))
    }

    fn from_source(source: &Source) -> Self {
        Self {
            network: is_network(&source.disk),
            mtime: xc_core::times::modified(&source.metadata),
            device: source.metadata.dev(),
            inode: source.metadata.ino(),
            children: None,
        }
    }
}

#[cfg(target_os = "linux")]
fn is_network(path: &Path) -> bool {
    let Ok(name) = std::ffi::CString::new(bytes(path)) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: name is NUL-terminated, and stat is writable and read only on success.
    unsafe {
        libc::statfs(name.as_ptr(), stat.as_mut_ptr()) == 0
            // Widen both sides, whose types vary by C library: `as _` is
            // ambiguous once serde_json's integer comparisons are linked in.
            && i128::from(stat.assume_init().f_type) == i128::from(libc::NFS_SUPER_MAGIC)
    }
}

#[cfg(not(target_os = "linux"))]
fn is_network(_: &Path) -> bool {
    false
}

impl Snapshot {
    fn parse(data: &[u8]) -> Result<Self> {
        if data.is_empty() {
            return Ok(Self::default());
        }
        let mut rest = data;
        let first = field(&mut rest, b'\n')?;
        let mut result = Self::default();
        if first.starts_with(b"GNU tar-") {
            match first.rsplit(|&b| b == b'-').next() {
                Some(b"2") => {
                    result.time = Some(timestamp(field(&mut rest, 0)?, field(&mut rest, 0)?)?);
                    while !rest.is_empty() {
                        let network = numeric::<u8>(field(&mut rest, 0)?)?;
                        ensure!(network <= MAX_NETWORK_FLAG, "invalid snapshot network flag");
                        let mtime = timestamp(field(&mut rest, 0)?, field(&mut rest, 0)?)?;
                        let device = numeric(field(&mut rest, 0)?)?;
                        let inode = numeric(field(&mut rest, 0)?)?;
                        let name = field(&mut rest, 0)?;
                        ensure!(!name.is_empty(), "empty snapshot directory name");
                        let mut children = Entries::new();
                        loop {
                            let entry = field(&mut rest, 0)?;
                            let Some((&code, child)) = entry.split_first() else {
                                break;
                            };
                            ensure!(
                                matches!(code, b'D' | b'N' | b'Y'),
                                "invalid snapshot child type"
                            );
                            let child = child_name(child)?.to_owned();
                            ensure!(
                                children.insert(child, code).is_none(),
                                "duplicate snapshot child"
                            );
                        }
                        ensure!(
                            field(&mut rest, 0)?.is_empty(),
                            "invalid snapshot directory terminator"
                        );
                        let old = result.directories.insert(
                            path(name).to_owned(),
                            Directory {
                                network: network != 0,
                                mtime,
                                device,
                                inode,
                                children: Some(children),
                            },
                        );
                        ensure!(old.is_none(), "duplicate snapshot directory");
                    }
                    return Ok(result);
                }
                Some(b"1") => {
                    let mut time = field(&mut rest, b'\n')?;
                    let seconds = word(&mut time)?;
                    result.time = Some(timestamp(seconds, time.trim_ascii())?);
                }
                _ => bail!("unsupported GNU tar snapshot version"),
            }
        } else {
            result.time = Some(timestamp(first.trim_ascii(), b"0")?);
        }
        let version_one = first.starts_with(b"GNU tar-");
        while !rest.is_empty() {
            let mut line = field(&mut rest, b'\n')?;
            let network = line.starts_with(b"+");
            if network {
                line = &line[1..];
            }
            let mtime = if version_one {
                timestamp(word(&mut line)?, word(&mut line)?)?
            } else {
                FileTime::from_unix_time(0, 0)
            };
            let device = numeric(word(&mut line)?)?;
            let inode = numeric(word(&mut line)?)?;
            // GNU removes one delimiter before the quoted name, which can begin with spaces.
            let name = unquote(line);
            ensure!(
                !name.is_empty() && !name.contains(&0),
                "invalid snapshot directory name"
            );
            result.directories.insert(
                path(&name).to_owned(),
                Directory {
                    network,
                    mtime,
                    device,
                    inode,
                    children: None,
                },
            );
        }
        Ok(result)
    }

    fn write(&self, output: &mut dyn Write) -> Result<()> {
        output.write_all(b"GNU tar-1.35-2\n")?;
        let time = self.time.context("snapshot lacks a start time")?;
        write!(output, "{}\0{}\0", time.unix_seconds(), time.nanoseconds())?;
        for (name, dir) in &self.directories {
            write!(
                output,
                "{}\0{}\0{}\0{}\0{}\0",
                u8::from(dir.network),
                dir.mtime.unix_seconds(),
                dir.mtime.nanoseconds(),
                dir.device,
                dir.inode
            )?;
            output.write_all(bytes(name))?;
            output.write_all(b"\0")?;
            if let Some(children) = &dir.children {
                for (child, &code) in children {
                    output.write_all(&[code])?;
                    output.write_all(child.as_bytes())?;
                    output.write_all(b"\0")?;
                }
            }
            output.write_all(b"\0\0")?;
        }
        Ok(())
    }
}

fn word<'a>(data: &mut &'a [u8]) -> Result<&'a [u8]> {
    let trimmed = data.trim_ascii_start();
    let end = trimmed
        .iter()
        .position(u8::is_ascii_whitespace)
        .context("truncated text snapshot field")?;
    *data = &trimmed[end + 1..];
    Ok(&trimmed[..end])
}

pub(super) struct Run {
    path: Option<PathBuf>,
    time: FileTime,
    old: Snapshot,
    old_metadata: Option<Metadata>,
    check_device: bool,
    absolute_names: bool,
    warnings: Warnings,
    directory_atime: atime::Mode,
}

pub(super) struct Candidate {
    pub source: Source,
    pub absolute: bool,
    pub explicit: bool,
    // GNU records a child's directory identity with --no-recursion even
    // though it neither stores that directory nor scans its contents.
    pub snapshot_only: bool,
}

impl Run {
    pub(super) fn start(mode: &Mode, options: &Options, archive: Option<&Path>) -> Result<Self> {
        let mut run = Self {
            path: None,
            time: FileTime::now(),
            old: Snapshot::default(),
            old_metadata: None,
            check_device: options.check_device,
            absolute_names: options.absolute_names.is_some(),
            warnings: options.warnings,
            directory_atime: options.metadata.atime.mode.incremental_directories(),
        };
        let Mode::Listed(name) = mode else {
            return Ok(run);
        };
        let target = match fs::canonicalize(name) {
            Ok(target) if target == Path::new("/dev/null") => return Ok(run),
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let leaf = name.file_name().context("snapshot must be a file")?;
                fs::canonicalize(xc_core::parent_of(name))?.join(leaf)
            }
            Err(error) => {
                return Err(error).with_context(|| format!("opening snapshot {}", name.display()));
            }
        };
        let metadata = match fs::symlink_metadata(&target) {
            Ok(meta) => {
                ensure!(meta.is_file(), "snapshot must be a regular file");
                Some(meta)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(archive) = archive {
            let aliases = fs::metadata(archive)
                .ok()
                .zip(metadata.as_ref())
                .is_some_and(|(a, b)| same_inode(&a, b));
            ensure!(
                archive != target && !aliases,
                "snapshot and archive refer to the same file"
            );
        }
        if options.level != Some(0) && metadata.is_some() {
            let mut data = Vec::new();
            File::open(&target)?
                .take(MAX_SNAPSHOT + 1)
                .read_to_end(&mut data)?;
            ensure!(
                data.len() as u64 <= MAX_SNAPSHOT,
                "incremental snapshot exceeds 64 MiB"
            );
            run.old = Snapshot::parse(&data)
                .with_context(|| format!("reading snapshot {}", name.display()))?;
        }
        run.path = Some(target);
        run.old_metadata = metadata;
        Ok(run)
    }

    pub(super) fn excludes(&self, source: &Source) -> bool {
        self.path.as_ref().is_some_and(|name| {
            self.old_metadata
                .as_ref()
                .is_some_and(|meta| same_inode(meta, &source.metadata))
                || source.disk.file_name().is_some_and(|file| {
                    Some(file) == name.file_name()
                        && fs::canonicalize(xc_core::parent_of(&source.disk))
                            .is_ok_and(|parent| parent.join(file) == *name)
                })
        })
    }

    pub(super) fn plan(&self, sources: Vec<Candidate>) -> Result<Plan> {
        let mut next = Snapshot {
            time: Some(self.time),
            directories: BTreeMap::new(),
        };
        let mut dumpdirs = BTreeMap::new();
        let mut current = BTreeMap::new();
        let mut seen = BTreeMap::new();
        let mut all = BTreeMap::new();
        let mut explicit_files = Vec::new();
        for Candidate {
            source,
            absolute,
            explicit,
            snapshot_only,
        } in sources
        {
            if self.excludes(&source) {
                continue;
            }
            let name = source.entry.path.clone();
            let key = if absolute {
                Path::new("/").join(&name)
            } else {
                name.clone()
            };
            if explicit && !matches!(source.entry.kind, Kind::Directory) {
                explicit_files.push(name.clone());
            }
            if matches!(source.entry.kind, Kind::Directory) {
                seen.insert(name.clone(), key.clone());
                if !snapshot_only {
                    current.insert(name.clone(), key.clone());
                }
                next.directories
                    .insert(key, Directory::from_source(&source));
            }
            if !snapshot_only {
                all.entry(name).or_insert(source);
            }
        }

        let moves = self.find_moves(&current, &next);
        let old_names = self.previous_locations(&seen, &next, &moves);
        if self.warnings.enabled(Warning::NewDirectory)
            || self.warnings.enabled(Warning::RenameDirectory)
        {
            let renamed = moves
                .iter()
                .map(|(old, new)| (new, old))
                .collect::<BTreeMap<_, _>>();
            for (name, key) in &seen {
                if let Some(old) = renamed.get(key) {
                    if self.warnings.enabled(Warning::RenameDirectory) {
                        eprintln!(
                            "xct: {}: Directory has been renamed from '{}'",
                            key.display(),
                            old.display()
                        );
                    }
                } else if !old_names.contains_key(name) {
                    if self.old.directories.contains_key(key) {
                        if self.warnings.enabled(Warning::RenameDirectory) {
                            eprintln!("xct: {}: Directory has been renamed", key.display());
                        }
                    } else if self.warnings.enabled(Warning::NewDirectory) {
                        eprintln!("xct: {}: Directory is new", key.display());
                    }
                }
            }
        }
        let mut selected = Vec::new();
        for (name, key) in &current {
            let source = &all[name];
            let old = old_names
                .get(name)
                .and_then(|previous| self.old.directories.get(previous));
            let mut children = Entries::new();
            for (child, _) in
                atime::directory(&source.disk, self.directory_atime, source.follow_symlinks)?
            {
                xc_core::check_interrupt()?;
                let child_path = name.join(&child);
                let code = match all.get(&child_path) {
                    Some(member) if matches!(member.entry.kind, Kind::Directory) => b'D',
                    Some(member) if self.changed(member, old, &child) => b'Y',
                    _ => b'N',
                };
                children.insert(child, code);
            }
            selected.extend(
                children
                    .iter()
                    .filter(|(_, code)| **code == b'Y')
                    .map(|(child, _)| name.join(child)),
            );
            dumpdirs.insert(name.clone(), encode_children(&children));
            next.directories.get_mut(key).unwrap().children = Some(children);
        }
        if let Some(carrier) = dumpdirs.values_mut().next() {
            carrier.pop();
            write_moves(carrier, moves, self.absolute_names);
            carrier.push(0);
        }
        let force_explicit = self.old.time.is_none();
        explicit_files.sort_unstable_by(|a, b| bytes(a).cmp(bytes(b)));
        let names = current
            .keys()
            .cloned()
            .chain(
                explicit_files
                    .into_iter()
                    .filter(|name| force_explicit || self.recent(&all[name])),
            )
            .chain(selected)
            .collect::<Vec<_>>();
        let sources = names
            .into_iter()
            .filter_map(|name| all.remove(&name))
            .collect();
        Ok(Plan {
            sources,
            dumpdirs,
            next,
        })
    }

    // Reuse a moved subtree only if both parents already exist in the backup chain.
    // For less common layouts we can safely send all of the subtree's contents instead.
    fn find_moves(&self, current: &BTreeMap<PathBuf, PathBuf>, next: &Snapshot) -> Moves {
        let stored = current
            .values()
            .map(PathBuf::as_path)
            .collect::<BTreeSet<_>>();
        let matches_current = |name: &Path| {
            self.old
                .directories
                .get(name)
                .zip(next.directories.get(name))
                .is_some_and(|(old, new)| old.is_same(new, self.check_device))
        };
        let can_reuse = |name: &Path| stored.contains(name) && matches_current(name);
        if !current
            .values()
            .next()
            .is_some_and(|name| matches_current(name))
        {
            return Moves::new();
        }
        let mut by_inode: HashMap<u64, Vec<(&Path, &Directory)>> = HashMap::new();
        for (name, dir) in &self.old.directories {
            by_inode.entry(dir.inode).or_default().push((name, dir));
        }
        let mut result = Moves::new();
        for key in current.values() {
            // Do not generate renames across directory aliases or mount points.
            if matches_current(key) || !key.parent().is_some_and(can_reuse) {
                continue;
            }
            let new = &next.directories[key];
            let mut candidates =
                by_inode
                    .get(&new.inode)
                    .into_iter()
                    .flatten()
                    .filter(|(name, old)| {
                        // N marks a directory not stored in that backup.
                        // It may have been recorded only for its identity.
                        let not_stored = name
                            .parent()
                            .and_then(|parent| self.old.directories.get(parent))
                            .and_then(|dir| dir.children.as_ref())
                            .zip(name.file_name())
                            .is_some_and(|(children, child)| children.get(child) == Some(&b'N'));
                        !matches_current(name)
                            && !not_stored
                            && name.parent().is_some_and(can_reuse)
                            && old.is_same(new, self.check_device)
                            && name.is_absolute() == key.is_absolute()
                    });
            if let Some((source, _)) = candidates.next() {
                if candidates.next().is_none() {
                    result
                        .entry(source.to_path_buf())
                        .or_insert_with(|| key.clone());
                }
            }
        }

        // Older text snapshots don't know which paths were occupied. Validate
        // against a binary snapshot before generating a rename or rename chain.
        let occupied = |target: &Path| {
            let parent = target.parent().and_then(|p| self.old.directories.get(p));
            parent
                .and_then(|dir| dir.children.as_ref())
                .is_none_or(|children| {
                    target
                        .file_name()
                        .is_some_and(|name| children.contains_key(name))
                })
        };
        let mut incoming = result
            .iter()
            .map(|(source, target)| (target.clone(), source.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut blocked = result
            .iter()
            .filter(|(_, target)| !result.contains_key(*target) && occupied(target))
            .map(|(source, _)| source.clone())
            .collect::<Vec<_>>();
        while let Some(source) = blocked.pop() {
            result.remove(&source);
            if let Some(other) = incoming.remove(&source) {
                blocked.push(other);
            }
        }
        result
    }

    // Work from parents to children. A directory that moved with its parent
    // inherits the parent's previous snapshot path.
    fn previous_locations(
        &self,
        current: &BTreeMap<PathBuf, PathBuf>,
        next: &Snapshot,
        moves: &Moves,
    ) -> BTreeMap<PathBuf, PathBuf> {
        let moved = moves
            .iter()
            .map(|(from, to)| (to, from))
            .collect::<BTreeMap<_, _>>();
        let mut locations = BTreeMap::new();
        for (name, key) in current {
            let inherited = name
                .parent()
                .and_then(|p| locations.get(p))
                .map(|p: &PathBuf| p.join(name.file_name().unwrap()));
            let old_key = moved
                .get(key)
                .copied()
                .or(inherited.as_ref())
                .unwrap_or(key);
            if self
                .old
                .directories
                .get(old_key)
                .is_some_and(|old| old.is_same(&next.directories[key], self.check_device))
            {
                locations.insert(name.clone(), old_key.clone());
            }
        }
        locations
    }

    fn recent(&self, source: &Source) -> bool {
        self.old.time.is_none_or(|time| {
            xc_core::times::modified(&source.metadata) >= time
                || FileTime::from_unix_time(
                    source.metadata.ctime(),
                    source.metadata.ctime_nsec() as u32,
                ) >= time
        })
    }

    fn changed(&self, source: &Source, old: Option<&Directory>, child: &OsStr) -> bool {
        self.recent(source)
            || old
                .and_then(|dir| dir.children.as_ref())
                .and_then(|children| children.get(child))
                .is_none_or(|&code| code == b'D')
    }

    pub(super) fn save(&self, plan: &Plan) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut pending = tempfile::NamedTempFile::new_in(xc_core::parent_of(path))?;
        if let Some(meta) = &self.old_metadata {
            pending.as_file().set_permissions(meta.permissions())?;
        }
        plan.next.write(&mut pending)?;
        ensure!(
            pending.as_file().metadata()?.len() <= MAX_SNAPSHOT,
            "incremental snapshot exceeds 64 MiB"
        );
        pending.as_file().sync_all()?;
        pending
            .persist(path)
            .with_context(|| format!("publishing snapshot {}", path.display()))?;
        Ok(())
    }
}

type Moves = BTreeMap<PathBuf, PathBuf>;

fn write_moves(output: &mut Vec<u8>, mut moves: Moves, absolute_names: bool) {
    let mut incoming = moves
        .iter()
        .map(|(from, to)| (to.clone(), from.clone()))
        .collect::<BTreeMap<_, _>>();
    let ends = incoming
        .keys()
        .filter(|target| !moves.contains_key(*target))
        .cloned()
        .collect::<Vec<_>>();
    let pair = |output: &mut Vec<u8>, from: &Path, to: &Path| {
        add_record(output, b'R', bytes(archive_name(from, absolute_names)));
        add_record(output, b'T', bytes(archive_name(to, absolute_names)));
    };
    for end in ends {
        let mut target = end;
        while let Some(source) = incoming.remove(&target) {
            pair(output, &source, &target);
            moves.remove(&source);
            target = source;
        }
    }
    let empty = Path::new("");
    while let Some((start, end)) = moves.pop_first() {
        add_record(
            output,
            b'X',
            bytes(archive_name(xc_core::parent_of(&start), absolute_names)),
        );
        pair(output, &start, empty);
        incoming.remove(&end);
        let mut target = start;
        while let Some(source) = incoming.remove(&target) {
            pair(output, &source, &target);
            moves.remove(&source);
            target = source;
        }
        pair(output, empty, &end);
    }
}

fn archive_name(name: &Path, absolute_names: bool) -> &Path {
    if !absolute_names && name.is_absolute() {
        name.strip_prefix("/").unwrap_or(name)
    } else {
        name
    }
}

fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

pub(super) struct Plan {
    pub sources: Vec<Source>,
    pub dumpdirs: BTreeMap<PathBuf, Vec<u8>>,
    next: Snapshot,
}

fn add_record(output: &mut Vec<u8>, code: u8, value: &[u8]) {
    output.push(code);
    output.extend(value);
    output.push(0);
}

fn encode_children(entries: &Entries) -> Vec<u8> {
    let mut data = Vec::new();
    for (name, &code) in entries {
        add_record(&mut data, code, name.as_bytes());
    }
    data.push(0);
    data
}

struct DumpRecords<'a>(Option<&'a [u8]>);

impl<'a> Iterator for DumpRecords<'a> {
    type Item = Result<(u8, &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut rest = self.0.take()?;
        match field(&mut rest, 0).map(<[u8]>::split_first) {
            Ok(Some((&code, name))) => {
                self.0 = Some(rest);
                Some(Ok((code, name)))
            }
            Ok(None) if rest.iter().all(|&b| b == 0) => None,
            Ok(None) => Some(Err(anyhow::anyhow!("trailing data after GNU dumpdir"))),
            Err(error) => Some(Err(error)),
        }
    }
}

pub(super) fn display(output: &mut dyn Write, data: &[u8]) -> Result<()> {
    for item in DumpRecords(Some(data)) {
        let (code, name) = item?;
        output.write_all(&[code, b' '])?;
        // GNU's dumpdir report writes its snapshot record names verbatim.
        output.write_all(name)?;
        writeln!(output)?;
    }
    writeln!(output)?;
    Ok(())
}

pub(super) fn contents_match(disk: &Path, data: &[u8], mode: atime::Mode) -> Result<bool> {
    let mut names = BTreeSet::new();
    for item in DumpRecords(Some(data)) {
        let (tag, name) = item?;
        if matches!(tag, b'D' | b'N' | b'Y') {
            names.insert(child_name(name)?);
        }
    }
    // GNU compares incremental directory listings without restoring the
    // directory time in replace mode. System mode avoids the write entirely.
    for (name, _) in atime::directory(disk, mode.incremental_directories(), false)? {
        if !names.remove(name.as_os_str()) {
            return Ok(false);
        }
    }
    Ok(names.is_empty())
}

enum RestoreStep {
    Temp(PathBuf),
    Rename(Option<PathBuf>, Option<PathBuf>),
}

fn restore_name(root: &Destination, name: &Path, strip: usize) -> Result<Option<PathBuf>> {
    match root {
        Destination::Confined(_) => stripped(name, strip).map_err(xc_core::Error::into_anyhow),
        Destination::Ambient(_) => Ok(Some(name.to_owned())),
    }
}

fn restore_dir(root: &Destination, path: &Path) -> io::Result<Dir> {
    let mut dir = match root {
        Destination::Confined(dir) => dir.try_clone()?,
        Destination::Ambient(base) => {
            return Dir::open_ambient_dir(base.join(path), cap_std::ambient_authority());
        }
    };
    for component in path.iter() {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
        dir = Dir::from_std_file(dir.open_with(component, &options)?.into_std());
    }
    Ok(dir)
}

fn rename(root: &Destination, from: &Path, to: &Path) -> Result<()> {
    let from_parent = restore_dir(root, xc_core::parent_of(from))?;
    let to_parent = restore_dir(root, xc_core::parent_of(to))?;
    let from_name = from
        .file_name()
        .context("missing incremental rename source")?;
    let to_name = to
        .file_name()
        .context("missing incremental rename target")?;
    ensure!(
        from_parent.symlink_metadata(from_name)?.is_dir(),
        "incremental rename source is not a directory"
    );
    from_parent
        .rename(from_name, &to_parent, to_name)
        .with_context(|| format!("renaming {} to {}", from.display(), to.display()))
}

fn tempdir(parent: &Dir) -> Result<OsString> {
    static ID: AtomicU64 = AtomicU64::new(0);
    loop {
        let name = OsString::from(format!(
            ".xct-rename-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        match parent.create_dir(&name) {
            Ok(()) => return Ok(name),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) fn restore(root: &Destination, name: &Path, strip: usize, data: &[u8]) -> Result<()> {
    let Some(dir_name) = restore_name(root, name, strip)? else {
        return Ok(());
    };
    let restore_path = |name: &[u8], strip| {
        restore_name(root, path(name), strip)?.context("incremental rename path was stripped")
    };
    let mut remaining = DumpRecords(Some(data));
    let mut children = Entries::new();
    let mut steps = Vec::new();
    let mut state = None;
    while let Some(item) = remaining.next() {
        let (code, value) = item?;
        match code {
            b'D' | b'N' | b'Y' => {
                let name = child_name(value)?.to_owned();
                ensure!(
                    children.insert(name, code).is_none(),
                    "duplicate GNU dumpdir child"
                );
            }
            b'X' => {
                ensure!(
                    state.is_none() && !value.is_empty(),
                    "invalid GNU dumpdir temporary path"
                );
                steps.push(RestoreStep::Temp(restore_path(value, strip)?));
                state = Some(false);
            }
            b'R' => {
                let Some((b'T', target)) = remaining.next().transpose()? else {
                    bail!("GNU dumpdir rename is missing its target");
                };
                let endpoint = |field: &[u8]| -> Result<Option<PathBuf>> {
                    if field.is_empty() {
                        return Ok(None);
                    }
                    let name = restore_path(field, strip)?;
                    ensure!(name.file_name().is_some(), "empty incremental rename path");
                    Ok(Some(name))
                };
                let from = endpoint(value)?;
                let to = endpoint(target)?;
                match (&from, &to) {
                    (None, Some(_)) if state == Some(true) => state = None,
                    (Some(_), None) if state == Some(false) => state = Some(true),
                    (Some(from), Some(to)) if from != to => {}
                    _ => bail!("invalid GNU dumpdir rename"),
                }
                steps.push(RestoreStep::Rename(from, to));
            }
            _ => bail!("unrecognized GNU dumpdir code"),
        }
    }
    ensure!(state.is_none(), "incomplete GNU dumpdir temporary rename");

    // A missing directory on first restore will be created by the normal extractor.
    match restore_dir(root, &dir_name) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let mut temp = None;
    for step in steps {
        match step {
            RestoreStep::Temp(parent) => {
                let dir = restore_dir(root, &parent)?;
                let name = tempdir(&dir)?;
                temp = Some((dir, parent.join(name).join("moved")));
            }
            RestoreStep::Rename(from, to) => {
                let temporary = || temp.as_ref().map(|(_, p)| p.as_path());
                match rename(
                    root,
                    from.as_deref().or_else(temporary).unwrap(),
                    to.as_deref().or_else(temporary).unwrap(),
                ) {
                    Ok(()) if from.is_none() => {
                        let (dir, slot) = temp.take().unwrap();
                        dir.remove_dir(slot.parent().unwrap().file_name().unwrap())?;
                    }
                    Ok(()) => {}
                    Err(error) => {
                        if let Some((dir, slot)) = temp {
                            // This succeeds only before the move into the temporary directory.
                            // If it holds a directory, retain it for recovery.
                            let _ = dir.remove_dir(slot.parent().unwrap().file_name().unwrap());
                        }
                        return Err(error);
                    }
                }
            }
        }
    }
    let dir = restore_dir(root, &dir_name)?;
    for child in dir.entries()? {
        xc_core::check_interrupt()?;
        let child = child?;
        let name = child.file_name();
        let directory = child.file_type()?.is_dir();
        if match children.get(&name) {
            None => true,
            Some(b'D') => !directory,
            Some(b'Y') => directory,
            _ => false,
        } {
            if directory {
                dir.remove_dir_all(&name)?;
            } else {
                dir.remove_file(&name)?;
            }
        }
    }
    Ok(())
}
