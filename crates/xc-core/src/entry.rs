pub mod atime;
pub mod backup;
mod extract;
pub(crate) mod selinux;
pub use extract::{Destination, DestinationError, Existing};
pub use extract::{ExtractPolicy, Extractor, Restore};

use crate::Error;
use crate::ErrorKind;
use crate::diagnostics::{self, Warning};
use crate::error::{Context, Result, ensure, fail, require};
use filetime::FileTime;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub enum Kind {
    File,
    Directory,
    Symlink(PathBuf),
    Hardlink(PathBuf),
    Unsupported,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub kind: Kind,
    pub size: u64,
    pub mode: u32,
    pub mtime: Option<FileTime>,
}

/// A member's logical byte stream, with optional sparse writes to regular files.
pub trait EntryContent: Read {
    fn write_file(&mut self, file: &mut File) -> io::Result<u64>;
}

impl EntryContent for &mut dyn Read {
    fn write_file(&mut self, file: &mut File) -> io::Result<u64> {
        crate::copy(self, file)
    }
}

#[derive(Clone, Debug)]
pub struct Source {
    pub disk: PathBuf,
    pub entry: Entry,
    pub metadata: Metadata,
    pub follow_symlinks: bool,
}

/// A source failure, kept separate from an archive writer failure.
#[derive(Debug)]
pub enum SourceFailure {
    Open(io::Error),
    Stat(io::Error),
    Read {
        error: io::Error,
        offset: u64,
        requested: usize,
    },
    Shrunk(u64),
    Changed,
    RestoreAtime(io::Error),
}

impl SourceFailure {
    pub(crate) fn strict_error(self, source: &Source) -> Error {
        let name = source.disk.display();
        match self {
            Self::Open(error) => Error::from(error).context(format!("opening {name}")),
            Self::Stat(error) => Error::from(error).context(format!("checking {name}")),
            Self::Read { error, .. } => Error::from(error).context(format!("reading {name}")),
            Self::Shrunk(_) => Error::source_changed(format!("{name} shrank while archiving")),
            Self::Changed => Error::source_changed(format!("{name} changed while archiving")),
            Self::RestoreAtime(error) => {
                Error::from(error).context(format!("{name}: Cannot utime"))
            }
        }
    }
}

impl Source {
    fn open_with_mode(&self, mode: atime::Mode) -> io::Result<File> {
        let flags = libc::O_NONBLOCK
            | if self.follow_symlinks {
                0
            } else {
                libc::O_NOFOLLOW
            };
        mode.open(&self.disk, flags)
    }

    pub fn open(&self) -> Result<File> {
        let file = self
            .open_with_mode(atime::Mode::Default)
            .with_context(|| format!("opening {}", self.disk.display()))?;
        self.check_file(&file)?;
        Ok(file)
    }

    pub(crate) fn open_for_tar(
        &self,
        times: &atime::Atime,
    ) -> std::result::Result<(File, Metadata), SourceFailure> {
        let file = self
            .open_with_mode(times.mode)
            .map_err(SourceFailure::Open)?;
        let opened = file.metadata().map_err(SourceFailure::Stat)?;
        if !times.check_snapshot(&self.metadata, &opened) {
            return Err(SourceFailure::Changed);
        }
        Ok((file, opened))
    }

    pub(crate) fn finish_tar_read(
        &self,
        file: &File,
        opened: &Metadata,
        times: &atime::Atime,
    ) -> std::result::Result<(), SourceFailure> {
        let current = file.metadata().map_err(SourceFailure::Stat)?;
        if !unchanged_file(opened, &current) {
            return Err(SourceFailure::Changed);
        }
        times
            .restore_file(file, opened, false)
            .map_err(SourceFailure::RestoreAtime)?;
        Ok(())
    }

    pub fn check_file(&self, file: &File) -> Result<()> {
        let current = file.metadata()?;
        require!(
            unchanged_file(&self.metadata, &current),
            ErrorKind::SourceChanged,
            "{} changed while archiving",
            self.disk.display()
        );
        Ok(())
    }
}

/// Compare the opened input rather than resolving its path a second time.
pub fn unchanged_file(original: &Metadata, current: &Metadata) -> bool {
    same_file_data(original, current)
        && (current.ctime(), current.ctime_nsec()) == (original.ctime(), original.ctime_nsec())
}

fn same_file_data(original: &Metadata, current: &Metadata) -> bool {
    current.is_file()
        && current.dev() == original.dev()
        && current.ino() == original.ino()
        && current.len() == original.len()
        && current.uid() == original.uid()
        && current.gid() == original.gid()
        && current.mode() == original.mode()
        && (current.mtime(), current.mtime_nsec()) == (original.mtime(), original.mtime_nsec())
}

pub fn member_name(path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    let keep_dot = path.starts_with(".");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => clean.push(name),
            Component::ParentDir | Component::Prefix(_) => {
                fail!(
                    ErrorKind::InvalidRequest,
                    "cannot archive {} with a parent component",
                    path.display()
                )
            }
        }
    }
    if keep_dot || clean.as_os_str().is_empty() {
        Ok(Path::new(".").join(clean))
    } else {
        Ok(clean)
    }
}

pub fn scan(
    roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    output: Option<&Path>,
    exclude: impl Fn(&Path) -> bool,
) -> Result<Vec<Source>> {
    scan_with(roots, output, exclude, true)
}

pub fn scan_with(
    roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    output: Option<&Path>,
    exclude: impl Fn(&Path) -> bool,
    recursive: bool,
) -> Result<Vec<Source>> {
    scan_to_depth(
        roots,
        output,
        exclude,
        if recursive { usize::MAX } else { 0 },
    )
}

pub(crate) fn scan_to_depth(
    roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    output: Option<&Path>,
    exclude: impl Fn(&Path) -> bool,
    depth_limit: usize,
) -> Result<Vec<Source>> {
    let outputs = output.into_iter().collect::<Vec<_>>();
    scan_to_depth_excluding_outputs(roots, &outputs, exclude, depth_limit)
}

pub(crate) fn scan_to_depth_excluding_outputs(
    roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    outputs: &[&Path],
    exclude: impl Fn(&Path) -> bool,
    depth_limit: usize,
) -> Result<Vec<Source>> {
    walk_sources(
        roots,
        outputs,
        WalkSettings {
            depth_limit,
            ..WalkSettings::default()
        },
        |event| {
            Ok(if !event.directory && exclude(event.path) {
                WalkDecision::Skip
            } else {
                WalkDecision::Include
            })
        },
        |_, _, _| true,
    )
}

#[derive(Default, Clone, Copy)]
pub enum DirectoryOrder {
    #[default]
    Native,
    Name,
    Inode,
}

#[derive(Default)]
pub struct WalkSettings {
    pub depth_limit: usize,
    pub order: DirectoryOrder,
    pub one_file_system: bool,
    pub report_mounts: bool,
    pub report_output: bool,
    pub archive_inode: Option<(u64, u64)>,
    pub follow_symlinks: bool,
    pub directory_atime: atime::Mode,
}

pub struct WalkMember<'a> {
    pub disk: &'a Path,
    pub path: &'a Path,
    pub depth: usize,
    /// False on the first, pre-stat call. True on the second call for directories.
    pub directory: bool,
    pub can_descend: bool,
}

pub enum WalkDecision {
    Include,
    Skip,
    KeepDirectory,
    OnlyChild(PathBuf),
}

struct Pending {
    disk: PathBuf,
    path: PathBuf,
    depth: usize,
    parent_device: Option<u64>,
    literal_child: bool,
}

pub(crate) fn walk_sources(
    roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    outputs: &[&Path],
    settings: WalkSettings,
    visit: impl FnMut(WalkMember<'_>) -> Result<WalkDecision>,
    accept_leaf: impl FnMut(&Path, usize, &fs::Metadata) -> bool,
) -> Result<Vec<Source>> {
    source_walk(roots, outputs, settings, visit, accept_leaf, |_, _| {
        Ok(true)
    })
    .collect()
}

pub fn source_walk<'a>(
    roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    outputs: &'a [&'a Path],
    settings: WalkSettings,
    mut visit: impl FnMut(WalkMember<'_>) -> Result<WalkDecision> + 'a,
    mut accept_leaf: impl FnMut(&Path, usize, &fs::Metadata) -> bool + 'a,
    mut enter: impl FnMut(&Path, usize) -> Result<bool> + 'a,
) -> impl Iterator<Item = Result<Source>> + 'a {
    let mut pending: Vec<_> = roots
        .into_iter()
        .map(|(disk, path)| Pending {
            disk,
            path,
            depth: 0,
            parent_device: None,
            literal_child: false,
        })
        .collect();
    pending.reverse();
    let mut ancestors = Vec::new();
    let output_meta = outputs
        .iter()
        .map(|path| {
            if settings.follow_symlinks {
                fs::metadata(path)
            } else {
                fs::symlink_metadata(path)
            }
            .ok()
        })
        .collect::<Vec<_>>();
    let mut next = move || -> Result<Option<Source>> {
        while let Some(Pending {
            disk,
            path,
            depth,
            parent_device,
            literal_child,
        }) = pending.pop()
        {
            crate::check_interrupt()?;
            while ancestors
                .last()
                .is_some_and(|(level, _, _)| *level >= depth)
            {
                ancestors.pop();
            }
            if !literal_child
                && matches!(
                    visit(WalkMember {
                        disk: &disk,
                        path: &path,
                        depth,
                        directory: false,
                        can_descend: false,
                    })?,
                    WalkDecision::Skip
                )
            {
                continue;
            }
            if !enter(&path, depth)? {
                continue;
            }
            let metadata = (if settings.follow_symlinks {
                fs::metadata(&disk)
            } else {
                fs::symlink_metadata(&disk)
            })
            .with_context(|| format!("{}: Cannot stat", disk.display()))?;
            if !metadata.is_dir() && !accept_leaf(&path, depth, &metadata) {
                continue;
            }
            if settings.archive_inode == Some((metadata.dev(), metadata.ino()))
                || outputs.iter().zip(&output_meta).any(|(out, meta)| {
                    meta.as_ref()
                        .is_some_and(|m| m.dev() == metadata.dev() && m.ino() == metadata.ino())
                        || disk.file_name().is_some_and(|name| {
                            out.file_name() == Some(name)
                                && fs::canonicalize(crate::parent_of(&disk))
                                    .is_ok_and(|parent| parent.join(name) == **out)
                        })
                })
            {
                if settings.report_output {
                    diagnostics::warn(Warning::ArchiveContainsItself { path });
                }
                continue;
            }
            let kind = if metadata.is_symlink() {
                Kind::Symlink(
                    fs::read_link(&disk)
                        .with_context(|| format!("{}: Cannot readlink", path.display()))?,
                )
            } else if metadata.is_file() {
                Kind::File
            } else if metadata.is_dir() {
                let crosses = settings.one_file_system
                    && parent_device.is_some_and(|parent| parent != metadata.dev());
                let can_descend = depth < settings.depth_limit && !crosses;
                let decision = visit(WalkMember {
                    disk: &disk,
                    path: &path,
                    depth,
                    directory: true,
                    can_descend,
                })?;
                if matches!(decision, WalkDecision::Skip) {
                    continue;
                }
                let child = |disk, path, literal_child| Pending {
                    disk,
                    path,
                    depth: depth + 1,
                    parent_device: Some(metadata.dev()),
                    literal_child,
                };
                if can_descend {
                    let (dev, ino) = (metadata.dev(), metadata.ino());
                    if settings.follow_symlinks && !matches!(decision, WalkDecision::KeepDirectory)
                    {
                        ensure!(
                            !ancestors
                                .iter()
                                .any(|&(_, parent_device, parent_inode)| (dev, ino)
                                    == (parent_device, parent_inode)),
                            "{}: recursive symbolic link",
                            disk.display()
                        );
                        ancestors.push((depth, dev, ino));
                    }
                    match decision {
                        WalkDecision::Include => {
                            let mut children = atime::directory(
                                &disk,
                                settings.directory_atime,
                                settings.follow_symlinks,
                            )
                            .with_context(|| format!("{}: Cannot open", path.display()))?;
                            match settings.order {
                                DirectoryOrder::Native => {}
                                DirectoryOrder::Name => children.sort_by(|a, b| a.0.cmp(&b.0)),
                                DirectoryOrder::Inode => children.sort_by_key(|item| item.1),
                            }
                            pending.extend(
                                children.into_iter().rev().map(|(name, _)| {
                                    child(disk.join(&name), path.join(&name), false)
                                }),
                            );
                        }
                        WalkDecision::OnlyChild(name) => {
                            pending.push(child(disk.join(&name), path.join(&name), true));
                        }
                        _ => {}
                    }
                } else if crosses && settings.report_mounts && depth < settings.depth_limit {
                    diagnostics::warn(Warning::OtherFilesystem { path: path.clone() });
                }
                Kind::Directory
            } else {
                fail!(
                    ErrorKind::UnsupportedFormat,
                    "unsupported file type: {}",
                    disk.display()
                );
            };
            let size = if matches!(kind, Kind::File) {
                metadata.len()
            } else {
                0
            };
            return Ok(Some(Source {
                disk,
                follow_symlinks: settings.follow_symlinks,
                entry: Entry {
                    path,
                    kind,
                    size,
                    mode: metadata.mode() & 0o7777,
                    mtime: Some(crate::times::modified(&metadata)),
                },
                metadata,
            }));
        }
        Ok(None)
    };
    std::iter::from_fn(move || next().transpose())
}

pub fn stripped(path: &Path, strip: usize) -> Result<Option<PathBuf>> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name),
            _ => fail!(
                ErrorKind::UnsafePath {
                    entry: path.to_owned()
                },
                "refusing unsafe archive path {}",
                path.display()
            ),
        }
    }
    if strip > 0 && strip >= parts.len() {
        return Ok(None);
    }
    Ok(Some(parts.into_iter().skip(strip).collect()))
}

pub fn write_name(out: &mut dyn Write, path: &Path, directory: bool) -> io::Result<()> {
    let name = path.as_os_str().as_encoded_bytes();
    out.write_all(name)?;
    if directory && !name.ends_with(b"/") {
        out.write_all(b"/")?;
    }
    out.write_all(b"\n")
}

pub fn is_dash(s: &OsStr) -> bool {
    s == OsStr::new("-")
}
