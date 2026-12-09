//! Extraction with frontend-selected restore policies and a confined default.

use super::{Entry, EntryContent, Kind, backup, selinux, stripped};
use crate::Error;
use crate::ErrorKind;
use crate::error::{Context, Result, fail, require};
use crate::times::set_file_handle_times;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, Metadata, OpenOptions};
use filetime::FileTime;
use std::collections::HashSet;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use xattr::FileExt;

fn check_symlink(path: &Path, target: &Path) -> Result<()> {
    let mut depth = crate::parent_of(path)
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => fail!(
                ErrorKind::UnsafePath {
                    entry: path.to_owned()
                },
                "refusing symlink {} -> {} outside extraction root",
                path.display(),
                target.display()
            ),
        }
    }
    Ok(())
}

pub struct Extractor {
    root: Destination,
    policy: ExtractPolicy,
    directories: DirectoryQueue,
    implicit_dirs: HashSet<PathBuf>,
    links: Vec<(PathBuf, PathBuf)>,
}

// Only xct's explicit --absolute-names opt-in selects ambient operations.
pub enum Destination {
    Confined(Dir),
    Ambient(PathBuf),
}

impl Destination {
    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
        match self {
            Self::Confined(dir) => dir.symlink_metadata(path),
            Self::Ambient(base) => {
                fs::symlink_metadata(base.join(path)).map(Metadata::from_just_metadata)
            }
        }
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        match self {
            Self::Confined(dir) => dir.metadata(path),
            Self::Ambient(base) => fs::metadata(base.join(path)).map(Metadata::from_just_metadata),
        }
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.create_dir(path),
            Self::Ambient(base) => fs::create_dir(base.join(path)),
        }
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.create_dir_all(path),
            Self::Ambient(base) => fs::create_dir_all(base.join(path)),
        }
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.remove_dir_all(path),
            Self::Ambient(base) => fs::remove_dir_all(base.join(path)),
        }
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.remove_dir(path),
            Self::Ambient(base) => fs::remove_dir(base.join(path)),
        }
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.remove_file(path),
            Self::Ambient(base) => fs::remove_file(base.join(path)),
        }
    }

    fn open_dir(&self, path: &Path) -> io::Result<Dir> {
        match self {
            Self::Confined(dir) => dir.open_dir(path),
            Self::Ambient(base) => Dir::open_ambient_dir(base.join(path), ambient_authority()),
        }
    }

    fn open_directory(&self, path: &Path) -> io::Result<File> {
        match self {
            Self::Confined(dir) => open_directory(dir, path),
            Self::Ambient(base) => {
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(base.join(path))
            }
        }
    }

    fn open_file(&self, path: &Path, in_place: bool, mode: u32) -> io::Result<File> {
        let flags = libc::O_NONBLOCK | libc::O_NOFOLLOW;
        match self {
            Self::Confined(dir) => {
                use cap_std::fs::OpenOptionsExt;
                let mut options = OpenOptions::new();
                options
                    .write(true)
                    .create_new(!in_place)
                    .custom_flags(flags)
                    .mode(mode);
                dir.open_with(path, &options)
                    .map(cap_std::fs::File::into_std)
            }
            Self::Ambient(base) => {
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(!in_place)
                    .custom_flags(flags)
                    .mode(mode)
                    .open(base.join(path))
            }
        }
    }

    fn symlink_contents(&self, target: &Path, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.symlink_contents(target, path),
            Self::Ambient(base) => std::os::unix::fs::symlink(target, base.join(path)),
        }
    }

    fn hard_link(&self, target: &Path, path: &Path) -> io::Result<()> {
        match self {
            Self::Confined(dir) => dir.hard_link(target, dir, path),
            Self::Ambient(base) => fs::hard_link(base.join(target), base.join(path)),
        }
    }

    fn backup(&self, policy: &backup::Policy, path: &Path) -> Result<Option<backup::Saved>> {
        match self {
            Self::Confined(dir) => policy.make(dir, path, false),
            Self::Ambient(_) => {
                let Some(leaf) = path.file_name() else {
                    // A root, "." or ".." names a directory, which is never backed up.
                    return Ok(None);
                };
                let parent_path = crate::parent_of(path);
                let parent = match self.open_dir(parent_path) {
                    Ok(parent) => parent,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
                let mut saved = policy.make(&parent, Path::new(leaf), false)?;
                if let Some(saved) = &mut saved {
                    saved.original_path = path.to_owned();
                    if parent_path != Path::new(".") {
                        saved.backup_path = parent_path.join(&saved.backup_path);
                    }
                }
                Ok(saved)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Existing {
    #[default]
    Replace,
    Overwrite,
    NoOverwriteDir,
    UnlinkFirst,
    KeepOld,
    SkipOld,
    KeepNewer,
}

impl Existing {
    pub fn flag(self) -> &'static str {
        match self {
            Self::Replace => "--overwrite-dir",
            Self::Overwrite => "--overwrite",
            Self::NoOverwriteDir => "--no-overwrite-dir",
            Self::UnlinkFirst => "--unlink-first",
            Self::KeepOld => "--keep-old-files",
            Self::SkipOld => "--skip-old-files",
            Self::KeepNewer => "--keep-newer-files",
        }
    }
}

#[derive(Clone)]
pub struct ExtractPolicy {
    pub existing: Existing,
    pub gnu: bool,
    pub absolute_names: bool,
    pub recursive_unlink: bool,
    pub keep_directory_symlink: bool,
    pub delay_directories: bool,
    pub top_level: Option<PathBuf>,
    pub backup: Option<backup::Policy>,
    pub umask: Option<u32>,
    pub preserve_permissions: bool,
    pub special_permissions: bool,
    pub restore_times: bool,
    pub report_timestamp: Option<fn(&Path, FileTime)>,
    pub report_xattr_write: bool,
    pub strip: usize,
}

#[derive(Default)]
pub struct ExtractOutcome {
    pub newer: bool,
    pub skipped_existing: bool,
    pub backed_up: Option<(PathBuf, PathBuf)>,
}

#[derive(Debug)]
pub struct DestinationError {
    path: PathBuf,
    operation: &'static str,
    source: io::Error,
}

impl std::fmt::Display for DestinationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = self.source.to_string();
        let suffix = self
            .source
            .raw_os_error()
            .map(|no| format!(" (os error {no})"));
        let reason = suffix
            .as_deref()
            .and_then(|suffix| reason.strip_suffix(suffix))
            .unwrap_or(&reason);
        if self.operation.is_empty() {
            write!(f, "{}: {reason}", self.path.display())
        } else {
            write!(f, "{}: {}: {reason}", self.path.display(), self.operation)
        }
    }
}

impl std::error::Error for DestinationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn at_destination<T>(result: io::Result<T>, path: &Path, operation: &'static str) -> Result<T> {
    result.map_err(|source| {
        anyhow::Error::new(DestinationError {
            path: path.to_owned(),
            operation,
            source,
        })
        .into()
    })
}

struct DirectoryRestore {
    path: PathBuf,
    device: u64,
    inode: u64,
    entry: Entry,
    restore: Restore,
}

/// Directories whose metadata is restored once their contents are written,
/// in the order they were queued. `paths` mirrors the queued paths so that
/// queueing or unlinking a directory scans the queue only when that path is
/// really in it: a scan per new directory made extracting a tree with many
/// directories quadratic (472k directories took over an hour).
#[derive(Default)]
struct DirectoryQueue {
    queue: Vec<DirectoryRestore>,
    paths: HashSet<PathBuf>,
}

impl DirectoryQueue {
    /// Queue a directory, replacing an earlier entry for the same path.
    fn push(&mut self, directory: DirectoryRestore) {
        if !self.paths.insert(directory.path.clone()) {
            self.queue.retain(|queued| queued.path != directory.path);
        }
        self.queue.push(directory);
    }

    /// Drop `path`, and with `recursive` everything beneath it.
    fn remove(&mut self, path: &Path, recursive: bool) {
        if recursive {
            self.queue.retain(|queued| !queued.path.starts_with(path));
            self.paths.retain(|queued| !queued.starts_with(path));
        } else if self.paths.remove(path) {
            self.queue.retain(|queued| queued.path != path);
        }
    }

    fn take(&mut self) -> Vec<DirectoryRestore> {
        self.paths.clear();
        std::mem::take(&mut self.queue)
    }

    /// Remove and return, in queue order, the directories `apply` selects.
    fn take_where(
        &mut self,
        mut apply: impl FnMut(&DirectoryRestore) -> bool,
    ) -> Vec<DirectoryRestore> {
        let (taken, keep) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition::<Vec<_>, _>(|queued| apply(queued));
        for queued in &taken {
            self.paths.remove(&queued.path);
        }
        self.queue = keep;
        taken
    }
}

#[derive(Default)]
pub struct Restore {
    pub owner: Option<(u32, u32)>,
    pub xattrs: Vec<(OsString, Vec<u8>)>,
    pub clear_xattrs: Vec<OsString>,
    pub(crate) selinux: Option<Vec<u8>>,
}

impl Extractor {
    pub fn destination(&self) -> (&Destination, usize) {
        (&self.root, self.policy.strip)
    }

    pub fn new(
        root: &Path,
        overwrite: bool,
        preserve_permissions: bool,
        strip: usize,
    ) -> Result<Self> {
        Self::with_policy(
            root,
            ExtractPolicy {
                existing: if overwrite {
                    Existing::Replace
                } else {
                    Existing::KeepOld
                },
                gnu: false,
                absolute_names: false,
                recursive_unlink: false,
                keep_directory_symlink: false,
                delay_directories: true,
                top_level: None,
                backup: None,
                umask: None,
                preserve_permissions,
                special_permissions: false,
                restore_times: true,
                report_timestamp: None,
                report_xattr_write: false,
                strip,
            },
        )
    }

    pub fn with_policy(root: &Path, policy: ExtractPolicy) -> Result<Self> {
        // A top-level path supplied explicitly on the CLI is a destination,
        // like -C. Only the input names below that destination are untrusted.
        let external_top = policy.top_level.as_deref().filter(|path| {
            path.components()
                .any(|component| matches!(component, Component::RootDir | Component::ParentDir))
        });
        let ambient = external_top.map_or_else(|| root.to_owned(), |top| root.join(top));
        if external_top.is_some() {
            fs::create_dir_all(&ambient)
                .with_context(|| format!("creating {}", ambient.display()))?;
        }
        let mut root = Dir::open_ambient_dir(&ambient, ambient_authority())
            .with_context(|| format!("opening extraction directory {}", ambient.display()))?;
        let mut implicit_dirs = HashSet::new();
        if let Some(top) = policy.top_level.as_ref().filter(|_| external_top.is_none()) {
            let mut created_top = false;
            for segment in top.iter() {
                match root.create_dir(segment) {
                    Ok(()) => {
                        created_top = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        created_top = false;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("creating top-level directory {}", top.display())
                        });
                    }
                }
                root =
                    Dir::from_std_file(open_directory(&root, Path::new(segment)).with_context(
                        || format!("opening top-level directory {}", top.display()),
                    )?);
            }
            if created_top {
                implicit_dirs.insert(PathBuf::from("."));
            }
        }
        let root =
            if policy.absolute_names {
                Destination::Ambient(fs::canonicalize(&ambient).with_context(|| {
                    format!("resolving extraction directory {}", ambient.display())
                })?)
            } else {
                Destination::Confined(root)
            };
        Ok(Self {
            root,
            policy,
            directories: DirectoryQueue::default(),
            implicit_dirs,
            links: Vec::new(),
        })
    }

    fn member_path(&self, original: &Path) -> Result<Option<PathBuf>> {
        if self.policy.absolute_names {
            return Ok(Some(original.to_owned()));
        }
        let relative = stripped(original, self.policy.strip)?;
        if let Some(top) = &self.policy.top_level {
            let relative = relative.unwrap_or_default();
            return Ok(Some(
                relative.strip_prefix(top).unwrap_or(&relative).to_owned(),
            ));
        }
        Ok(relative)
    }

    fn display_path(&self, path: &Path) -> PathBuf {
        self.policy.top_level.as_ref().map_or_else(
            || path.to_owned(),
            |top| {
                if path == Path::new(".") {
                    top.clone()
                } else {
                    top.join(path)
                }
            },
        )
    }

    fn existing_entry(&self, path: &Path) -> io::Result<Option<cap_std::fs::Metadata>> {
        match self.root.symlink_metadata(path) {
            Ok(meta) => Ok(Some(meta)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn create_parents(&mut self, path: &Path) -> io::Result<()> {
        if self.policy.existing != Existing::NoOverwriteDir {
            return self.root.create_dir_all(path);
        }
        let mut prefix = PathBuf::new();
        for name in path.iter() {
            prefix.push(name);
            match self.root.create_dir(&prefix) {
                Ok(()) => {
                    self.implicit_dirs.insert(prefix.clone());
                }
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && self.root.metadata(&prefix)?.is_dir() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn unlink(&mut self, path: &Path, directory: bool, recursive: bool) -> io::Result<()> {
        let result = if directory && recursive {
            self.root.remove_dir_all(path)
        } else if directory {
            self.root.remove_dir(path)
        } else {
            self.root.remove_file(path)
        };
        match result {
            Ok(()) => {
                self.links
                    .retain(|(dest, _)| dest != path && !(recursive && dest.starts_with(path)));
                self.directories.remove(path, recursive);
                self.implicit_dirs
                    .retain(|dir| dir != path && !(recursive && dir.starts_with(path)));
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn entry(&mut self, entry: &Entry, mut data: &mut dyn Read) -> Result<()> {
        self.entry_with(entry, &mut data, Restore::default())
    }

    pub fn entry_with(
        &mut self,
        entry: &Entry,
        data: &mut dyn EntryContent,
        restore: Restore,
    ) -> Result<()> {
        self.restore_entry(entry, data, restore).map(drop)
    }

    pub fn restore_entry(
        &mut self,
        entry: &Entry,
        data: &mut dyn EntryContent,
        restore: Restore,
    ) -> Result<ExtractOutcome> {
        crate::check_interrupt()?;
        let Some(path) = self.member_path(&entry.path)? else {
            return Ok(ExtractOutcome::default());
        };
        let empty = path.as_os_str().is_empty();
        if empty && self.policy.top_level.is_none() {
            if !matches!(entry.kind, Kind::Directory) {
                return Err(Error::corrupt("empty archive file name"));
            }
            return Ok(ExtractOutcome::default());
        }
        let path = if empty { PathBuf::from(".") } else { path };
        let visible = self.display_path(&path);
        if empty && !matches!(entry.kind, Kind::Directory) {
            if !self.policy.delay_directories {
                self.restore_directories(Some(&path))?;
            }
            return at_destination(
                Err(io::Error::from_raw_os_error(libc::EEXIST)),
                &visible,
                "Cannot open",
            );
        }
        let hardlink = match &entry.kind {
            Kind::Symlink(target) => {
                if !self.policy.absolute_names {
                    check_symlink(&path, target)?;
                }
                None
            }
            Kind::Hardlink(target) => {
                let stripped = self.member_path(target)?.with_context(|| {
                    format!("hardlink target {} was stripped", target.display())
                })?;
                if stripped.as_os_str().is_empty() || stripped == path {
                    return Err(Error::corrupt(format!(
                        "invalid hardlink target for {}",
                        entry.path.display()
                    ))
                    .at_member(&entry.path));
                }
                Some(stripped)
            }
            Kind::Unsupported => fail!(
                ErrorKind::UnsupportedFormat,
                "unsupported entry type: {}",
                entry.path.display()
            ),
            _ => None,
        };
        if !self.policy.delay_directories {
            self.restore_directories(Some(&path))?;
        }
        let saved = if let Some(backup) = &self.policy.backup {
            let before = self.root.backup(backup, &path).map_err(|error| {
                error
                    .into_anyhow()
                    .downcast::<io::Error>()
                    .unwrap_or_else(io::Error::other)
            });
            at_destination(before, &visible, "Was unable to backup this file")?
        } else {
            None
        };
        match self.write_entry(&path, &visible, entry, data, restore, hardlink) {
            Ok(mut outcome) => {
                outcome.backed_up = saved.map(|saved| {
                    (
                        self.display_path(&saved.original_path),
                        self.display_path(&saved.backup_path),
                    )
                });
                Ok(outcome)
            }
            Err(error) => {
                if let Some(saved) = saved {
                    saved.restore().context(error.to_string())?;
                }
                Err(error)
            }
        }
    }

    fn write_entry(
        &mut self,
        path: &Path,
        visible: &Path,
        entry: &Entry,
        data: &mut dyn EntryContent,
        restore: Restore,
        hardlink: Option<PathBuf>,
    ) -> Result<ExtractOutcome> {
        let directory = matches!(entry.kind, Kind::Directory);
        let operation = if directory {
            "Cannot mkdir"
        } else if matches!(entry.kind, Kind::Symlink(_)) {
            "Cannot create symlink"
        } else if matches!(entry.kind, Kind::Hardlink(_)) {
            "Cannot hard link"
        } else {
            "Cannot open"
        };
        let existing = match self.existing_entry(path) {
            Err(_) if self.policy.existing == Existing::KeepNewer => {
                return Ok(ExtractOutcome {
                    newer: true,
                    ..ExtractOutcome::default()
                });
            }
            other => at_destination(other, visible, operation)?,
        };
        let mut in_place = false;
        if let Some(ref existing) = existing {
            let old_dir = existing.is_dir();
            if directory && !old_dir && !self.policy.gnu {
                return at_destination(
                    Err(io::Error::from_raw_os_error(libc::EEXIST)),
                    visible,
                    operation,
                );
            }
            if directory && existing.is_symlink() && self.policy.keep_directory_symlink {
                match self.root.metadata(path) {
                    Ok(meta) if meta.is_dir() => {
                        at_destination(self.root.open_dir(path), visible, operation)?;
                        return Ok(ExtractOutcome::default());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return at_destination(Err(error), visible, operation),
                }
            }
            match self.policy.existing {
                Existing::KeepOld | Existing::SkipOld if !directory => {
                    if self.policy.existing == Existing::SkipOld {
                        return Ok(ExtractOutcome {
                            skipped_existing: true,
                            ..ExtractOutcome::default()
                        });
                    }
                    return at_destination(
                        Err(io::Error::from_raw_os_error(libc::EEXIST)),
                        visible,
                        operation,
                    );
                }
                Existing::KeepOld | Existing::SkipOld if self.policy.gnu => {
                    return Ok(ExtractOutcome::default());
                }
                Existing::KeepNewer if !old_dir => {
                    let current = existing
                        .modified()
                        .ok()
                        .map(|time| FileTime::from_system_time(time.into_std()));
                    if current
                        .zip(entry.mtime)
                        .is_some_and(|(current, archived)| current >= archived)
                    {
                        return Ok(ExtractOutcome {
                            newer: true,
                            ..ExtractOutcome::default()
                        });
                    }
                }
                Existing::UnlinkFirst if path != Path::new(".") => {
                    let result = self.unlink(path, old_dir, self.policy.recursive_unlink);
                    at_destination(result, visible, "Cannot unlink")?;
                }
                Existing::Overwrite if matches!(entry.kind, Kind::File) && old_dir => {
                    return at_destination(
                        Err(io::Error::from_raw_os_error(libc::EISDIR)),
                        visible,
                        operation,
                    );
                }
                Existing::Overwrite
                    if matches!(entry.kind, Kind::File)
                        && existing.is_file()
                        && restore.xattrs.is_empty() =>
                {
                    in_place = true;
                }
                _ => {}
            }
            if self.policy.existing != Existing::UnlinkFirst && !in_place {
                let replace_directory =
                    self.policy.gnu && !matches!(self.policy.existing, Existing::KeepOld);
                if directory && old_dir {
                    // GNU's keep-newer path attempts to remove existing
                    // directories instead of restoring their metadata in place.
                    if self.policy.existing == Existing::KeepNewer && path != Path::new(".") {
                        if let Err(error) = self.unlink(path, true, false) {
                            if error.kind() == io::ErrorKind::DirectoryNotEmpty {
                                return at_destination(
                                    Err(io::Error::other(
                                        "Unexpected inconsistency when making directory",
                                    )),
                                    visible,
                                    "",
                                );
                            }
                            return at_destination(Err(error), visible, operation);
                        }
                    }
                } else {
                    let result = self.unlink(path, old_dir && replace_directory, false);
                    if let Err(error) = result {
                        let error = if self.policy.gnu
                            && old_dir
                            && error.kind() == io::ErrorKind::DirectoryNotEmpty
                        {
                            io::Error::from_raw_os_error(libc::EEXIST)
                        } else {
                            error
                        };
                        return at_destination(Err(error), visible, operation);
                    }
                }
            }
        }
        if path != Path::new(".") {
            let parent = self.create_parents(crate::parent_of(path));
            at_destination(parent, visible, operation)?;
        }
        match &entry.kind {
            Kind::Directory => self.create_directory(path, visible, entry, restore)?,
            Kind::File => {
                self.links.retain(|(dest, _)| dest != path);
                let mut file = at_destination(
                    self.root.open_file(path, in_place, entry.mode & 0o777),
                    visible,
                    operation,
                )?;
                if in_place {
                    let meta = file.metadata()?;
                    if !meta.is_file() {
                        return at_destination(
                            Err(io::Error::from_raw_os_error(libc::EEXIST)),
                            visible,
                            operation,
                        );
                    }
                    at_destination(file.set_len(0), visible, "Cannot truncate")?;
                }
                let result = (|| -> Result<()> {
                    let count = data.write_file(&mut file)?;
                    if count != entry.size {
                        return Err(Error::corrupt(format!(
                            "incorrect uncompressed size for {}",
                            entry.path.display()
                        ))
                        .at_member(&entry.path));
                    }
                    self.metadata(file, entry, restore, visible)
                })();
                if result.is_err() && !in_place {
                    let _ = self.root.remove_file(path);
                }
                result?;
            }
            Kind::Symlink(target) => {
                self.links.retain(|(dest, _)| dest != path);
                at_destination(self.root.symlink_contents(target, path), visible, operation)?;
                if let Err(error) = self.symlink_metadata(path, entry, &restore) {
                    let _ = self.root.remove_file(path);
                    return Err(error);
                }
            }
            Kind::Hardlink(_) => {
                let target = hardlink.expect("prevalidated hardlink target");
                self.links.retain(|(dest, _)| dest != path);
                if !self.try_hardlink(path, &target)? {
                    self.links.push((path.to_owned(), target));
                }
            }
            Kind::Unsupported => unreachable!(),
        }
        Ok(ExtractOutcome::default())
    }

    fn create_directory(
        &mut self,
        path: &Path,
        visible: &Path,
        entry: &Entry,
        restore: Restore,
    ) -> Result<()> {
        let existing = match self.root.create_dir(path) {
            Ok(()) => false,
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && self.root.symlink_metadata(path)?.is_dir() =>
            {
                true
            }
            Err(error) => return at_destination(Err(error), visible, "Cannot mkdir"),
        };
        if existing
            && self.policy.existing == Existing::NoOverwriteDir
            && !self.implicit_dirs.remove(path)
        {
            // Do not chmod or queue attributes for a preexisting directory,
            // even temporarily. Parents created by extraction can be restored.
            return Ok(());
        }
        let file = at_destination(
            self.root.open_directory(path),
            visible,
            "Cannot open directory",
        )?;
        let metadata = file.metadata()?;
        self.directories.push(DirectoryRestore {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            entry: entry.clone(),
            restore,
        });
        Ok(())
    }

    fn restore_directories(&mut self, before: Option<&Path>) -> Result<()> {
        let all = match before {
            None => self.directories.take(),
            Some(path) => {
                let links = &self.links;
                self.directories.take_where(|queued| {
                    (queued.path == path
                        || queued.path != Path::new(".") && !path.starts_with(&queued.path))
                        && !links.iter().any(|(dest, _)| {
                            queued.path == Path::new(".") || dest.starts_with(&queued.path)
                        })
                })
            }
        };
        let mut all = all;
        all.reverse();
        all.sort_by_key(|dir| std::cmp::Reverse(dir.path.components().count()));
        for queued in all {
            let file = match self.root.open_directory(&queued.path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "restoring directory {}",
                            self.display_path(&queued.path).display()
                        )
                    });
                }
            };
            let meta = file.metadata()?;
            require!(
                (meta.dev(), meta.ino()) == (queued.device, queued.inode),
                ErrorKind::Conflict,
                "directory {} changed before restoring its metadata",
                self.display_path(&queued.path).display()
            );
            self.metadata(
                file,
                &queued.entry,
                queued.restore,
                &self.display_path(&queued.path),
            )?;
        }
        Ok(())
    }

    fn try_hardlink(&self, path: &Path, target: &Path) -> Result<bool> {
        match self.root.symlink_metadata(target) {
            Ok(metadata) => require!(
                self.policy.absolute_names || metadata.is_file(),
                ErrorKind::Corrupt {
                    entry: Some(path.to_owned()),
                    offset: None
                },
                "hardlink target is not a file: {}",
                target.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        self.root.hard_link(target, path)?;
        Ok(true)
    }

    fn metadata(&self, file: File, entry: &Entry, restore: Restore, visible: &Path) -> Result<()> {
        if let Some((uid, gid)) = restore.owner {
            let current = file.metadata()?;
            if (current.uid(), current.gid()) != (uid, gid) {
                // SAFETY: file remains open and the descriptor identifies the extracted inode.
                if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0 {
                    return Err(io::Error::last_os_error()).context("restoring ownership");
                }
            }
        }
        let mask = if self.policy.special_permissions {
            0o7777
        } else {
            0o777
        };
        if self.policy.preserve_permissions {
            file.set_permissions(fs::Permissions::from_mode(entry.mode & mask))?;
        } else if let Some(umask) = self.policy.umask {
            file.set_permissions(fs::Permissions::from_mode(entry.mode & !umask & mask))?;
        } else {
            // Do not add permissions that were removed by the process umask.
            let current = file.metadata()?.mode();
            file.set_permissions(fs::Permissions::from_mode(current & entry.mode & 0o777))?;
        }
        for name in restore.clear_xattrs {
            if let Err(error) = file.remove_xattr(&name) {
                if error.raw_os_error() != Some(libc::ENODATA)
                    && error.kind() != io::ErrorKind::Unsupported
                {
                    return Err(error)
                        .with_context(|| format!("removing xattr {}", name.to_string_lossy()));
                }
            }
        }
        for (name, value) in restore.xattrs {
            file.set_xattr(&name, &value)
                .with_context(|| format!("setting xattr {}", name.to_string_lossy()))?;
        }
        if self.policy.restore_times {
            if let Some(mtime) = entry.mtime {
                set_file_handle_times(&file, None, Some(mtime))?;
                if let Some(report) = self.policy.report_timestamp {
                    report(visible, mtime);
                }
            }
        }
        if let Some(label) = restore.selinux {
            self.set_selinux(visible, false, || {
                file.set_xattr(selinux::XATTR_NAME, &label)
            });
        }
        Ok(())
    }

    fn symlink_metadata(&self, path: &Path, entry: &Entry, restore: &Restore) -> Result<()> {
        // Resolve only the parent directory. Act on the directory entry itself.
        if restore.owner.is_none()
            && (!self.policy.restore_times || entry.mtime.is_none())
            && restore.selinux.is_none()
        {
            return Ok(());
        }
        let parent = self.root.open_dir(crate::parent_of(path))?;
        let leaf = path
            .file_name()
            .ok_or_else(|| Error::corrupt("missing symlink name"))?;
        let name = CString::new(leaf.as_encoded_bytes())?;
        // SAFETY: parent and name live for each call, and AT_SYMLINK_NOFOLLOW
        // ensures these calls cannot change a symlink target.
        unsafe {
            if let Some((uid, gid)) = restore.owner {
                if libc::fchownat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    uid,
                    gid,
                    libc::AT_SYMLINK_NOFOLLOW,
                ) != 0
                {
                    return Err(io::Error::last_os_error()).context("restoring symlink ownership");
                }
            }
            if self.policy.restore_times {
                if let Some(mtime) = entry.mtime {
                    let times = [
                        libc::timespec {
                            tv_sec: 0,
                            tv_nsec: libc::UTIME_OMIT,
                        },
                        libc::timespec {
                            tv_sec: mtime.unix_seconds() as _,
                            tv_nsec: mtime.nanoseconds().into(),
                        },
                    ];
                    if libc::utimensat(
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        times.as_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    ) != 0
                    {
                        return Err(io::Error::last_os_error()).context("restoring symlink mtime");
                    }
                    if let Some(report) = self.policy.report_timestamp {
                        report(&self.display_path(path), mtime);
                    }
                }
            }
        }
        if let Some(label) = &restore.selinux {
            // Linux lsetxattr has no parent-fd argument. Anchor its path at
            // the already resolved parent, and do not follow the final link.
            let anchored =
                PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(leaf);
            self.set_selinux(&self.display_path(path), true, || {
                xattr::set(&anchored, selinux::XATTR_NAME, label)
            });
        }
        Ok(())
    }

    fn set_selinux(&self, path: &Path, is_link: bool, set: impl FnOnce() -> io::Result<()>) {
        if let Err(error) = set() {
            if self.policy.report_xattr_write {
                selinux::report_set_error(path, is_link, &error);
            }
        }
    }

    pub fn finish(mut self) -> Result<()> {
        while !self.links.is_empty() {
            let mut pending = Vec::new();
            let mut progress = false;
            for (dest, target) in std::mem::take(&mut self.links) {
                if self.try_hardlink(&dest, &target)? {
                    progress = true;
                } else {
                    pending.push((dest, target));
                }
            }
            require!(
                progress,
                ErrorKind::Corrupt {
                    entry: None,
                    offset: None
                },
                "missing hardlink target {}",
                pending[0].1.display()
            );
            self.links = pending;
        }
        self.restore_directories(None)
    }
}

fn open_directory(root: &Dir, path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    cap_std::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    root.open_with(path, &options)
        .map(cap_std::fs::File::into_std)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(path: &str, inode: u64) -> DirectoryRestore {
        DirectoryRestore {
            path: PathBuf::from(path),
            device: 0,
            inode,
            entry: Entry {
                path: PathBuf::from(path),
                kind: Kind::Directory,
                size: 0,
                mode: 0o755,
                mtime: None,
            },
            restore: Restore::default(),
        }
    }

    fn queued(queue: &DirectoryQueue) -> Vec<(&str, u64)> {
        let listed = queue
            .queue
            .iter()
            .map(|dir| (dir.path.to_str().unwrap(), dir.inode))
            .collect::<Vec<_>>();
        let mut paths = queue
            .paths
            .iter()
            .map(|p| p.to_str().unwrap())
            .collect::<Vec<_>>();
        let mut expected = listed.iter().map(|(path, _)| *path).collect::<Vec<_>>();
        paths.sort_unstable();
        expected.sort_unstable();
        assert_eq!(paths, expected, "the path set must mirror the queue");
        listed
    }

    #[test]
    fn directory_queue_replaces_requeued_paths() {
        let mut queue = DirectoryQueue::default();
        queue.push(directory("a", 1));
        queue.push(directory("a/b", 2));
        queue.push(directory("a", 3));
        assert_eq!(queued(&queue), [("a/b", 2), ("a", 3)]);
    }

    #[test]
    fn directory_queue_removes_one_path_or_a_subtree() {
        let mut queue = DirectoryQueue::default();
        for (index, path) in ["a", "a/b", "a/b/c", "ab", "d"].into_iter().enumerate() {
            queue.push(directory(path, index as u64));
        }
        queue.remove(Path::new("missing"), false);
        queue.remove(Path::new("d"), false);
        assert_eq!(
            queued(&queue),
            [("a", 0), ("a/b", 1), ("a/b/c", 2), ("ab", 3)]
        );
        queue.remove(Path::new("a/b"), true);
        assert_eq!(queued(&queue), [("a", 0), ("ab", 3)]);
    }

    #[test]
    fn directory_queue_takes_selected_directories_in_order() {
        let mut queue = DirectoryQueue::default();
        for (index, path) in ["a", "b", "a/c", "d"].into_iter().enumerate() {
            queue.push(directory(path, index as u64));
        }
        let taken = queue.take_where(|dir| !dir.path.starts_with("a"));
        let taken = taken.iter().map(|dir| dir.inode).collect::<Vec<_>>();
        assert_eq!(taken, [1, 3]);
        assert_eq!(queued(&queue), [("a", 0), ("a/c", 2)]);
        queue.push(directory("b", 4));
        assert_eq!(queue.take().len(), 3);
        assert!(queued(&queue).is_empty());
    }
}
