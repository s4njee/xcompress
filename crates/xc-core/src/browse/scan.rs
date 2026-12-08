//! Reading an archive's list of entries into an index.

use super::framed::{FramedReader, SeekTable};
use super::source::{Cursor, Source, read_at_most};
use super::store::{Builder, Store, Time, flag, kind};
use super::zip;
use super::{Facts, sevenzip};
use crate::archive::{Container, Format};
use crate::codec::Filter;
use crate::entry::Kind;
use crate::error::Result;
use crate::progress::Progress;
use crate::tarball::reader as tar_reader;
use crate::{Error, ErrorKind};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

/// A name without the trailing `/` some formats give directories.
pub(super) fn trim_slash(name: &[u8]) -> &[u8] {
    match name {
        [rest @ .., b'/'] if !rest.is_empty() => rest,
        name => name,
    }
}

/// Whether a file that is not recognizably anything else is a ZIP with a
/// prefix, such as a self-extracting executable.
fn looks_like_zip(source: &dyn Source) -> Result<bool> {
    let len = source.len();
    let mut start = [0u8; 4];
    let read = read_at_most(source, &mut start, 0)?;
    let executable = start[..read].starts_with(b"MZ") || start[..read].starts_with(b"\x7fELF");
    if !executable || len < 22 {
        return Ok(false);
    }
    // A comment moves the end record; look for it in the last 64 KiB.
    let tail_len = len.min(65_557);
    let mut tail = vec![0u8; tail_len as usize];
    let read = read_at_most(source, &mut tail, len - tail_len)?;
    Ok(tail[..read]
        .windows(4)
        .any(|window| window == [0x50, 0x4b, 0x05, 0x06]))
}

/// Read the list of entries of the archive in `source`.
pub(super) fn build(
    source: &Arc<dyn Source>,
    progress: &Progress,
) -> Result<(Format, Store, Facts)> {
    let mut prefix = [0u8; 8];
    let read = read_at_most(&**source, &mut prefix, 0)?;
    if read == 0 {
        return Err(Error::new(ErrorKind::NotAnArchive, "the archive is empty"));
    }
    let detected = Format::detect(&prefix[..read]);
    let mut builder = Builder::default();
    let (format, facts) = match detected {
        Format::Tar(Filter::None) if looks_like_zip(&**source)? => {
            (Format::Zip, scan_zip(source, &mut builder, progress)?)
        }
        Format::Tar(filter) => {
            let frames = match filter {
                Filter::Zstd => SeekTable::read(&**source)?.map(Arc::new),
                _ => None,
            };
            scan_tar(source, filter, frames.as_ref(), &mut builder, progress)?;
            let facts = Facts {
                // A compressed tar is one stream: reaching any member
                // decodes those before it. With a seek table, only the
                // frames that hold it.
                solid: Some(filter != Filter::None && frames.is_none()),
                ..Facts::default()
            };
            (detected, facts)
        }
        Format::Zip => (Format::Zip, scan_zip(source, &mut builder, progress)?),
        Format::SevenZip => (
            detected,
            scan_native(&**source, Container::SevenZip, &mut builder, progress)?
                .with(sevenzip::seven_zip(&**source)),
        ),
        Format::Rar => (
            detected,
            scan_native(&**source, Container::Rar, &mut builder, progress)?
                .with(sevenzip::rar(&**source)),
        ),
    };
    let mut store = builder.finish();
    if format == Format::Zip {
        zip_links(&mut store, source)?;
    }
    Ok((format, store, facts))
}

/// A ZIP stores a symlink's target as its contents: read them now, so
/// that the index has every link target.
fn zip_links(store: &mut Store, source: &Arc<dyn Source>) -> Result<()> {
    let links: Vec<usize> = (0..store.records.len())
        .filter(|&at| {
            let record = &store.records[at];
            record.kind == kind::SYMLINK && !record.has(flag::ENCRYPTED) && record.size <= 64 * 1024
        })
        .collect();
    for at in links {
        let record = store.records[at];
        let mut input = BufReader::new(Cursor::new(source.clone(), record.header, u64::MAX));
        zip::skip_local_header(&mut input)?;
        let Some(decoder) = zip::decoder(Box::new(input), &record)? else {
            continue;
        };
        let mut target = Vec::new();
        zip::Checked::new(decoder, &record)
            .read_to_end(&mut target)
            .map_err(|error| {
                let name = std::ffi::OsStr::from_bytes(store.name(&record));
                Error::from(error).at_member(Path::new(name))
            })?;
        let mut updated = record;
        store.set_link(&mut updated, &target)?;
        store.records[at] = updated;
    }
    Ok(())
}

fn scan_zip(source: &Arc<dyn Source>, builder: &mut Builder, progress: &Progress) -> Result<Facts> {
    let len = source.len();
    let mut input = Cursor::whole(source.clone());
    let facts = zip::scan(&mut input, len, builder, |read| {
        progress.external_input(read.min(len));
    })?;
    Ok(Facts {
        comment: (!facts.comment.is_empty()).then_some(facts.comment),
        creator: facts.made_by.map(zip::creator),
        encrypted_headers: facts.encrypted_directory,
        format_name: None,
        solid: Some(false),
        multi_volume: facts.disks > 1,
        prefix: facts.prefix,
    })
}

fn scan_tar(
    source: &Arc<dyn Source>,
    filter: Filter,
    frames: Option<&Arc<SeekTable>>,
    builder: &mut Builder,
    progress: &Progress,
) -> Result<()> {
    let input = BufReader::with_capacity(64 * 1024, Cursor::whole(source.clone()));
    let seek = |input: &mut BufReader<Cursor>, to: u64| input.seek(SeekFrom::Start(to)).map(drop);
    let mut add = |entry: &crate::entry::Entry,
                   header: &::tar::Header,
                   pax: &tar_reader::Pax,
                   span: tar_reader::MemberSpan|
     -> Result<()> {
        let ty = header.entry_type();
        if ty == ::tar::EntryType::XGlobalHeader || ty.as_byte() == b'V' {
            return Ok(());
        }
        let (kind, link) = match &entry.kind {
            Kind::File => (kind::FILE, None),
            Kind::Directory => (kind::DIRECTORY, None),
            Kind::Symlink(target) => (kind::SYMLINK, Some(target)),
            Kind::Hardlink(target) => (kind::HARDLINK, Some(target)),
            Kind::Unsupported => (kind::OTHER, None),
        };
        let mut record = builder.record(trim_slash(entry.path.as_os_str().as_bytes()), kind)?;
        if let Some(target) = link {
            builder.link(&mut record, target.as_os_str().as_bytes())?;
        }
        record.size = if matches!(entry.kind, Kind::File) {
            entry.size
        } else {
            0
        };
        record.flags |= flag::SIZE;
        record.header = span.start;
        record.data = span.data;
        if span.sparse {
            record.flags |= flag::SPARSE;
        } else if filter == Filter::None && matches!(entry.kind, Kind::File) {
            record.flags |= flag::DIRECT;
        }
        if let Ok(mode) = header.mode() {
            record.mode = mode & 0o7777;
            record.flags |= flag::MODE;
        }
        let number = |key: &[u8]| {
            pax.get(key)
                .and_then(|value| std::str::from_utf8(value).ok()?.parse::<u64>().ok())
        };
        if let Some(uid) = number(b"uid").or_else(|| header.uid().ok()) {
            if let Ok(uid) = u32::try_from(uid) {
                record.uid = uid;
                record.flags |= flag::UID;
            }
        }
        if let Some(gid) = number(b"gid").or_else(|| header.gid().ok()) {
            if let Ok(gid) = u32::try_from(gid) {
                record.gid = gid;
                record.flags |= flag::GID;
            }
        }
        if let Some(user) = pax.get(b"uname").or_else(|| header.username_bytes()) {
            record.user = builder.owner(user);
        }
        if let Some(group) = pax.get(b"gname").or_else(|| header.groupname_bytes()) {
            record.group = builder.owner(group);
        }
        if let Some(mtime) = entry.mtime {
            record.set_time(Time::Modified, mtime.unix_seconds(), mtime.nanoseconds());
        }
        let gnu = header.as_gnu();
        for (which, key, old) in [
            (
                Time::Accessed,
                &b"atime"[..],
                gnu.and_then(|gnu| gnu.atime().ok()),
            ),
            (
                Time::Changed,
                b"ctime",
                gnu.and_then(|gnu| gnu.ctime().ok()),
            ),
            (Time::Created, b"LIBARCHIVE.creationtime", None),
        ] {
            let pax_time = pax
                .get(key)
                .and_then(|value| tar_reader::parse_time(value).ok());
            if let Some(time) = pax_time {
                record.set_time(which, time.unix_seconds(), time.nanoseconds());
            } else if let Some(seconds) = old.filter(|&seconds| seconds != 0) {
                record.set_time(which, seconds as i64, 0);
            }
        }
        if let Some(comment) = pax.get(b"comment") {
            builder.comment(&mut record, comment);
        }
        builder.push(record)?;
        progress.external_input(frames.map_or(span.start, |table| table.compressed_at(span.start)));
        Ok(())
    };
    let result = if filter == Filter::None {
        tar_reader::scan_members(input, Some(&seek), &mut add)
    } else if let Some(table) = frames {
        // Members' data is skipped, so only frames with headers decode.
        let decoded = FramedReader::new(source.clone(), table.clone())?;
        let skip = |reader: &mut FramedReader, to: u64| reader.seek(SeekFrom::Start(to)).map(drop);
        tar_reader::scan_members(decoded, Some(&skip), &mut add)
    } else {
        // Offsets are then positions in the decoded stream.
        let decoded = filter.reader(progress.reader(input))?;
        tar_reader::scan_members(decoded, None, &mut add)
    };
    result.map_err(|error| {
        if filter != Filter::None && *error.kind() == ErrorKind::NotAnArchive {
            error.with_kind(ErrorKind::Corrupt {
                entry: None,
                offset: None,
            })
        } else {
            error
        }
    })
}

#[cfg(feature = "libarchive")]
fn scan_native(
    source: &dyn Source,
    container: Container,
    builder: &mut Builder,
    progress: &Progress,
) -> Result<Facts> {
    let mut encrypted_headers = false;
    let facts = crate::native::scan(source, container, |scanned, position| {
        let (kind, link) = match &scanned.kind {
            Kind::File => (kind::FILE, None),
            Kind::Directory => (kind::DIRECTORY, None),
            Kind::Symlink(target) => (kind::SYMLINK, Some(target)),
            Kind::Hardlink(target) => (kind::HARDLINK, Some(target)),
            Kind::Unsupported => (kind::OTHER, None),
        };
        let mut record = builder.record(trim_slash(scanned.name), kind)?;
        record.flags |= flag::UTF8;
        if let Some(target) = link {
            builder.link(&mut record, target.as_os_str().as_bytes())?;
        }
        if let Some(size) = scanned.size {
            record.size = size;
            record.flags |= flag::SIZE;
        }
        record.mode = scanned.mode & 0o7777;
        record.flags |= flag::MODE;
        if let Some(uid) = scanned.uid {
            record.uid = uid;
            record.flags |= flag::UID;
        }
        if let Some(gid) = scanned.gid {
            record.gid = gid;
            record.flags |= flag::GID;
        }
        if let Some(user) = scanned.user {
            record.user = builder.owner(user);
        }
        if let Some(group) = scanned.group {
            record.group = builder.owner(group);
        }
        for (slot, time) in scanned.times.iter().enumerate() {
            if let Some((seconds, nanos)) = time {
                let which = [Time::Modified, Time::Accessed, Time::Changed, Time::Created][slot];
                record.set_time(which, *seconds, *nanos);
            }
        }
        if scanned.encrypted {
            record.flags |= flag::ENCRYPTED;
        }
        encrypted_headers |= scanned.encrypted_metadata;
        if scanned.sparse {
            record.flags |= flag::SPARSE;
        }
        builder.push(record)?;
        progress.external_input(position);
        Ok(())
    })?;
    Ok(Facts {
        encrypted_headers,
        format_name: facts.format_name,
        ..Facts::default()
    })
}

#[cfg(not(feature = "libarchive"))]
fn scan_native(_: &dyn Source, _: Container, _: &mut Builder, _: &Progress) -> Result<Facts> {
    crate::error::fail!(
        ErrorKind::UnsupportedFormat,
        "7z and RAR need libarchive, and this build has the libarchive feature turned off"
    )
}
