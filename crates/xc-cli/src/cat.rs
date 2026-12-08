//! `xc cat`: write members' contents to standard output.
//!
//! It opens the archive through the index and its cache, so a member of a
//! ZIP, a plain tar, or a `.tar.zst` with a seek table is read without
//! decoding the members before it. Other archives are decoded up to the
//! member, as `tar -xOf` would.

use crate::stdout;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use xc_core::browse::{ArchiveIndex, EntryKind, IndexCache, OpenOptions};
use xc_core::{Error, Result};

/// A member name without a leading `./` or trailing `/`, to compare names.
fn plain(name: &[u8]) -> &[u8] {
    let name = name.strip_prefix(b"./").unwrap_or(name);
    name.strip_suffix(b"/").unwrap_or(name)
}

pub fn run(archive: &Path, members: &[PathBuf]) -> Result<()> {
    let mut options = OpenOptions::new();
    if let Some(dir) = IndexCache::default_location() {
        options = options.cache(IndexCache::new(dir));
    }
    let index = ArchiveIndex::open_with(archive, &options)?;
    let mut out = stdout::stdout();
    for member in members {
        let wanted = plain(member.as_os_str().as_bytes());
        // A tar may store a name more than once; the last one is what
        // extraction leaves behind.
        let entry = index
            .entries()
            .filter(|entry| plain(&entry.raw_name) == wanted)
            .last()
            .ok_or_else(|| {
                Error::invalid_request(format!(
                    "{}: no member named {}",
                    archive.display(),
                    member.display()
                ))
            })?;
        if entry.kind == EntryKind::Directory {
            return Err(Error::invalid_request(format!(
                "{}: {} is a directory",
                archive.display(),
                member.display()
            )));
        }
        let mut reader = index.read(entry.id)?;
        xc_core::copy(&mut reader, &mut out)?;
    }
    out.flush()?;
    Ok(())
}
