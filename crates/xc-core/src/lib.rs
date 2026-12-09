//! The xc archive engine: formats, codecs, the entry model, walking and
//! extraction.
//!
//! The engine never writes to the terminal, installs no signal handler and
//! never exits the process. Progress goes to a [`progress::Observer`],
//! warnings to a [`diagnostics`] handler, and each job is cancelled through
//! its own [`cancel::CancelToken`].
//!
//! Start with [`job`]: build a [`job::Request`], start it with
//! [`job::Engine::start`] (or [`worker::Worker::start`] for a separate
//! process), read its [`progress::Event`]s, answer its [`questions`], and
//! wait for its [`job::JobResult`]. Ask [`capabilities`] what a format can do
//! before you offer an option, and use [`browse`] to show an archive's
//! contents without extracting it. `docs/integration.md` covers threads, event
//! order, questions, error messages and cancellation.
//!
//! # Stability
//!
//! The supported API is the modules [`job`], [`questions`],
//! [`capabilities`], [`browse`], [`worker`], [`progress`], [`cancel`],
//! [`diagnostics`] and [`error`], with [`archive::Format`] and [`codec::Filter`]. It follows
//! semantic versioning, and `cargo semver-checks` checks it in CI. Items
//! hidden from these docs exist for the `xc` and `xct` command lines and may
//! change in any release. See `docs/api-stability.md`.

#![deny(missing_docs)]

pub mod archive;
pub mod browse;
pub mod cancel;
pub mod capabilities;
pub mod codec;
pub mod diagnostics;
// For the xc and xct frontends only: outside the supported API
// (docs/api-stability.md), so it may change in any release.
#[doc(hidden)]
pub mod entry;
pub mod error;
mod interned;
pub mod job;
#[doc(hidden)]
pub mod mutation;
#[cfg(feature = "libarchive")]
mod native;
pub mod progress;
pub mod questions;
#[doc(hidden)]
pub mod tarball;
#[doc(hidden)]
pub mod times;
pub mod worker;

pub use error::{Error, ErrorKind, ErrorReport, Result};

use crate::error::{Context, fail};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
// A GUI moves these between threads and shares them with its UI thread, so
// losing `Send` or `Sync` must fail the build (backlog API-2).
const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<cancel::CancelToken>();
    send_sync::<progress::Progress>();
    send_sync::<diagnostics::Warning>();
    send_sync::<archive::Format>();
    send_sync::<archive::Capabilities>();
    send_sync::<capabilities::Support>();
    send_sync::<entry::Entry>();
    send_sync::<codec::Filter>();
    send_sync::<Error>();
    send_sync::<job::Request>();
    send_sync::<job::Outcome>();
    send_sync::<job::Engine>();
    send_sync::<job::JobHandle>();
    send_sync::<job::JobResult>();
    send_sync::<job::JobControl>();
    send_sync::<questions::Question>();
    send_sync::<questions::Answer>();
    send_sync::<browse::ArchiveIndex>();
    send_sync::<browse::EntryInfo>();
    send_sync::<browse::TreeView<'static>>();
    send_sync::<browse::NodeInfo>();
    send_sync::<browse::TempMember>();
    // A reader moves to another thread, but is not shared.
    const fn send<T: Send>() {}
    send::<browse::MemberReader>();
};

/// Fail with [`cancel::Cancelled`] if the job running on this thread was
/// cancelled. See [`cancel`].
pub fn check_interrupt() -> io::Result<()> {
    cancel::check()
}

// For the xc and xct frontends only: outside the supported API
// (docs/api-stability.md), so it may change in any release.
#[doc(hidden)]
pub fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[doc(hidden)]
pub fn open_input(path: &Path) -> Result<BufReader<Box<dyn Read>>> {
    let reader: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin())
    } else {
        Box::new(File::open(path).with_context(|| format!("opening {}", path.display()))?)
    };
    Ok(BufReader::new(reader))
}

#[doc(hidden)]
pub fn probe<R: Read>(mut input: R) -> Result<(Vec<u8>, impl Read)> {
    let mut prefix = Vec::with_capacity(8);
    (&mut input).take(8).read_to_end(&mut prefix)?;
    Ok((prefix.clone(), io::Cursor::new(prefix).chain(input)))
}

#[doc(hidden)]
/// Where [`write_output`] sends an archive or stream.
pub enum Sink<'a> {
    /// A named file, published atomically through a temporary file in the
    /// same directory. A failure or interruption leaves any old file alone.
    File(&'a Path),
    /// A stream the caller owns, such as standard output. Bytes already
    /// written cannot be taken back.
    Stream {
        writer: &'a mut dyn Write,
        /// The device and inode of the regular file the stream writes to,
        /// if any, so that a walk can leave the archive out of itself.
        /// See [`file_identity`].
        file: Option<(u64, u64)>,
    },
}

impl Sink<'_> {
    /// The regular file this sink writes to, as a (device, inode) pair.
    pub fn stream_file(&self) -> Option<(u64, u64)> {
        match self {
            Self::File(_) => None,
            Self::Stream { file, .. } => *file,
        }
    }

    /// The named destination, if any.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::File(path) => Some(path),
            Self::Stream { .. } => None,
        }
    }
}

#[doc(hidden)]
pub fn write_output(
    sink: Sink<'_>,
    overwrite: bool,
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let dest = match sink {
        Sink::Stream { writer, .. } => {
            write(&mut *writer)?;
            writer.flush()?;
            check_interrupt()?;
            return Ok(());
        }
        Sink::File(dest) => dest,
    };
    if !overwrite && fs::symlink_metadata(dest).is_ok() {
        fail!(
            ErrorKind::Conflict,
            "{} already exists (use --overwrite to replace it)",
            dest.display()
        );
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent_of(dest))
        .with_context(|| format!("creating temporary output for {}", dest.display()))?;
    write(tmp.as_file_mut())?;
    tmp.as_file_mut().flush()?;
    check_interrupt()?;
    let persisted = if overwrite {
        tmp.persist(dest)
    } else {
        tmp.persist_noclobber(dest)
    };
    // PersistError owns the temporary file. Drop it here, even if a CLI
    // reports the error and exits without running its remaining destructors.
    persisted
        .map_err(|error| error.error)
        .with_context(|| format!("publishing {}", dest.display()))?;
    Ok(())
}

#[doc(hidden)]
/// The (device, inode) pair of `fd` when it is open on a regular file, such
/// as a standard output redirected to the archive being written.
pub fn file_identity(fd: BorrowedFd<'_>) -> Option<(u64, u64)> {
    let fd = fd.try_clone_to_owned().ok()?;
    let metadata = File::from(fd).metadata().ok()?;
    metadata.is_file().then(|| (metadata.dev(), metadata.ino()))
}

#[doc(hidden)]
pub fn canonical_output(dest: &Path) -> Result<Option<PathBuf>> {
    if dest == Path::new("-") {
        Ok(None)
    } else {
        let name = dest
            .file_name()
            .ok_or_else(|| Error::invalid_request("archive must be a file"))?;
        Ok(Some(fs::canonicalize(parent_of(dest))?.join(name)))
    }
}

#[doc(hidden)]
pub fn copy(input: &mut dyn Read, output: &mut dyn Write) -> io::Result<u64> {
    let mut count = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        check_interrupt()?;
        let n = match input.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(count);
        }
        output.write_all(&buf[..n])?;
        count += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_archive_publication_does_not_clobber_a_late_destination() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let destination = directory.path().join("archive");
        let result = write_output(Sink::File(&destination), false, |output| {
            output.write_all(b"unpublished archive")?;
            assert!(!destination.exists());
            fs::write(&destination, b"late file")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(destination)?, b"late file");
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }
}
