//! Source access-time handling without reopening an inode by name to restore it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirEntryExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

#[cfg(target_os = "linux")]
const NO_ATIME: libc::c_int = libc::O_NOATIME;
#[cfg(not(target_os = "linux"))]
const NO_ATIME: libc::c_int = 0;
pub const SYSTEM_SUPPORTED: bool = NO_ATIME != 0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    #[default]
    Default,
    Replace,
    System,
}

impl Mode {
    pub fn incremental_directories(self) -> Self {
        // GNU scans the dumpdir before saving times to restore.
        if self == Self::Replace {
            Self::Default
        } else {
            self
        }
    }

    pub fn open(self, path: &Path, flags: libc::c_int) -> io::Result<File> {
        let flags = if self == Self::System {
            if !SYSTEM_SUPPORTED {
                return Err(io::Error::from(io::ErrorKind::Unsupported));
            }
            flags | NO_ATIME
        } else {
            flags
        };
        OpenOptions::new().read(true).custom_flags(flags).open(path)
    }
}

type Stamp = (i64, i64);
type Inode = (u64, u64);

struct Transition {
    prior: HashSet<Stamp>,
    current: Stamp,
}

#[derive(Default)]
pub struct Atime {
    pub mode: Mode,
    transitions: RefCell<HashMap<Inode, Transition>>,
}

impl Atime {
    /// A timestamp write changes ctime. Accept only transitions produced
    /// by this invocation, rather than waiving ctime checks on all sources.
    pub fn own_ctime_change(&self, inode: Inode, old: Stamp, current: Stamp) -> bool {
        self.transitions
            .borrow()
            .get(&inode)
            .is_some_and(|change| change.current == current && change.prior.contains(&old))
    }

    pub(crate) fn check_snapshot(&self, before: &Metadata, current: &Metadata) -> bool {
        super::same_file_data(before, current)
            && (ctime(before) == ctime(current)
                || self.own_ctime_change(inode(before), ctime(before), ctime(current)))
    }

    /// Create restores only an access time that changed. GNU compare
    /// additionally writes the saved time after reading a nonempty file
    /// even when the access time did not change.
    pub fn restore_file(&self, file: &File, opened: &Metadata, force: bool) -> io::Result<()> {
        if self.mode != Mode::Replace {
            return Ok(());
        }
        let before = file.metadata()?;
        if !self.check_snapshot(opened, &before) || (!force && atime(opened) == atime(&before)) {
            return Ok(());
        }
        replace(file, opened)?;
        let after = file.metadata()?;
        if super::same_file_data(&before, &after) && ctime(&before) != ctime(&after) {
            let mut transitions = self.transitions.borrow_mut();
            let step = transitions
                .entry(inode(&before))
                .or_insert_with(|| Transition {
                    prior: HashSet::new(),
                    current: ctime(&before),
                });
            if step.current != ctime(&before) {
                step.prior.clear();
            }
            step.prior.insert(ctime(&before));
            step.current = ctime(&after);
        }
        Ok(())
    }
}

fn atime(meta: &Metadata) -> Stamp {
    (meta.atime(), meta.atime_nsec())
}

fn ctime(meta: &Metadata) -> Stamp {
    (meta.ctime(), meta.ctime_nsec())
}

fn inode(meta: &Metadata) -> Inode {
    (meta.dev(), meta.ino())
}

fn replace(file: &File, source: &Metadata) -> io::Result<()> {
    // Pass None for mtime so that a concurrent writer's mtime is not reset.
    crate::times::set_file_handle_times(file, Some(crate::times::accessed(source)), None)
}

/// Read directory entries from the descriptor opened with the requested
/// access policy. Looking up the path again could discard O_NOATIME.
pub fn directory(
    path: &Path,
    mode: Mode,
    follow_symlinks: bool,
) -> io::Result<Vec<(OsString, u64)>> {
    if mode == Mode::Default {
        return fs::read_dir(path)?
            .map(|item| item.map(|item| (item.file_name(), item.ino())))
            .collect();
    }
    let flags = libc::O_DIRECTORY | if follow_symlinks { 0 } else { libc::O_NOFOLLOW };
    let file = mode.open(path, flags)?;
    let before = file.metadata()?;
    let dir = rustix::fs::Dir::new(file.try_clone()?)?;
    let entries = dir
        .filter_map(|item| match item {
            Ok(item) if matches!(item.file_name().to_bytes(), b"." | b"..") => None,
            Ok(item) => Some(Ok((
                OsString::from_vec(item.file_name().to_bytes().to_vec()),
                item.ino(),
            ))),
            Err(error) => Some(Err(error.into())),
        })
        .collect::<io::Result<Vec<_>>>()?;
    if mode == Mode::Replace {
        let after = file.metadata()?;
        if ctime(&before) == ctime(&after) && atime(&before) != atime(&after) {
            replace(&file, &before)?;
        }
    }
    Ok(entries)
}
