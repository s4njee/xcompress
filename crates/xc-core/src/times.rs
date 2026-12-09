//! Reading and setting file times.
//!
//! `filetime` deprecates its functions from Rust 1.99 in favour of std's
//! `set_times` family, which is newer than xc's minimum Rust. These do the
//! same through `stat`, `utimensat` and `futimens`, as `filetime` does on
//! Linux, and keep its names and signatures. [`FileTime`] stays the type for
//! a time: it carries negative seconds and nanoseconds exactly as `stat`
//! reports them.

use filetime::FileTime;
use rustix::fs::{AtFlags, CWD, Nsecs, Timespec, Timestamps, UTIME_OMIT};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The last modification time in `meta`, to the nanosecond.
pub fn modified(meta: &impl MetadataExt) -> FileTime {
    FileTime::from_unix_time(meta.mtime(), nanos(meta.mtime_nsec()))
}

/// The last access time in `meta`, to the nanosecond.
pub fn accessed(meta: &impl MetadataExt) -> FileTime {
    FileTime::from_unix_time(meta.atime(), nanos(meta.atime_nsec()))
}

fn nanos(value: i64) -> u32 {
    // stat keeps nanoseconds in 0..1e9, with negative times in the seconds.
    u32::try_from(value).unwrap_or(0)
}

fn spec(time: Option<FileTime>) -> Timespec {
    match time {
        Some(time) => Timespec {
            tv_sec: time.unix_seconds(),
            tv_nsec: Nsecs::from(time.nanoseconds()),
        },
        None => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
    }
}

fn stamps(atime: Option<FileTime>, mtime: Option<FileTime>) -> Timestamps {
    Timestamps {
        last_access: spec(atime),
        last_modification: spec(mtime),
    }
}

fn at(
    path: &Path,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    flags: AtFlags,
) -> io::Result<()> {
    rustix::fs::utimensat(CWD, path, &stamps(atime, mtime), flags).map_err(io::Error::from)
}

/// Set an open file's access and modification times. `None` leaves that
/// time as it is.
pub fn set_file_handle_times(
    file: impl AsFd,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
) -> io::Result<()> {
    if atime.is_none() && mtime.is_none() {
        return Ok(());
    }
    rustix::fs::futimens(file, &stamps(atime, mtime)).map_err(io::Error::from)
}

/// Set both times of `path`, following a symbolic link.
pub fn set_file_times(path: impl AsRef<Path>, atime: FileTime, mtime: FileTime) -> io::Result<()> {
    at(path.as_ref(), Some(atime), Some(mtime), AtFlags::empty())
}

/// Set both times of `path` itself, not of what a symbolic link points to.
pub fn set_symlink_file_times(
    path: impl AsRef<Path>,
    atime: FileTime,
    mtime: FileTime,
) -> io::Result<()> {
    at(
        path.as_ref(),
        Some(atime),
        Some(mtime),
        AtFlags::SYMLINK_NOFOLLOW,
    )
}

/// Set the modification time of `path`, following a symbolic link.
pub fn set_file_mtime(path: impl AsRef<Path>, mtime: FileTime) -> io::Result<()> {
    at(path.as_ref(), None, Some(mtime), AtFlags::empty())
}

/// Set the access time of `path`, following a symbolic link.
pub fn set_file_atime(path: impl AsRef<Path>, atime: FileTime) -> io::Result<()> {
    at(path.as_ref(), Some(atime), None, AtFlags::empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn times_round_trip_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();

        let old = FileTime::from_unix_time(-1, 999_999_999);
        set_file_times(&path, FileTime::from_unix_time(42, 7), old).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(modified(&meta), old);
        assert_eq!(accessed(&meta), FileTime::from_unix_time(42, 7));

        // Leaving a time out leaves it alone.
        set_file_mtime(&path, FileTime::from_unix_time(100, 5)).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(accessed(&meta), FileTime::from_unix_time(42, 7));
        assert_eq!(modified(&meta), FileTime::from_unix_time(100, 5));

        let file = fs::File::open(&path).unwrap();
        set_file_handle_times(&file, Some(FileTime::from_unix_time(9, 0)), None).unwrap();
        set_file_handle_times(&file, None, None).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(accessed(&meta), FileTime::from_unix_time(9, 0));
        assert_eq!(modified(&meta), FileTime::from_unix_time(100, 5));

        // The link changes; its target does not.
        let stamp = FileTime::from_unix_time(1_000, 0);
        set_symlink_file_times(&link, stamp, stamp).unwrap();
        assert_eq!(modified(&fs::symlink_metadata(&link).unwrap()), stamp);
        assert_eq!(
            modified(&fs::metadata(&path).unwrap()),
            FileTime::from_unix_time(100, 5)
        );
    }
}
