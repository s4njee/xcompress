//! Reading one member's contents out of an indexed archive.

use super::framed::{FramedReader, SeekTable, Window};
use super::source::{Cursor, Source};
use super::store::{Record, flag};
use super::zip;
use crate::archive::{Container, Format};
use crate::cancel::{self, CancelToken};
use crate::codec::Filter;
use crate::error::Result;
use crate::tarball::reader as tar_reader;
use crate::{Error, ErrorKind};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;

/// One member's contents, as they are read. Reads check the member's size,
/// and its CRC-32 where the archive stores one, so a damaged archive fails
/// rather than giving wrong bytes. Reads also stop when the job reading
/// them is cancelled ([`crate::cancel`]).
///
/// It seeks. A member the archive stores as it is ([`Access::Direct`])
/// seeks anywhere at the cost of one positioned read, and a member of a
/// `.tar.zst` with a seek table ([`Access::Framed`]) at the cost of
/// decoding one frame. Any other member
/// is decoded as it is read, so it seeks forward only, by decoding and
/// discarding; seeking back fails with [`io::ErrorKind::Unsupported`].
/// The CRC-32 is checked only when a read runs from the start to the end.
///
/// [`Access::Direct`]: super::Access::Direct
/// [`Access::Framed`]: super::Access::Framed
pub struct MemberReader {
    inner: Inner,
}

enum Inner {
    /// Stored bytes, read straight from the archive.
    Direct(zip::Checked<Cursor>),
    /// Decoded from the frames of a seekable `.tar.zst` that hold it.
    Framed(zip::Checked<Window>),
    /// Decoded here, or on a producer thread that stops when this is
    /// dropped.
    Decoded(zip::Checked<Box<dyn Read + Send>>),
}

impl std::fmt::Debug for MemberReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let how = match self.inner {
            Inner::Direct(_) => "direct",
            Inner::Framed(_) => "framed",
            Inner::Decoded(_) => "decoded",
        };
        f.debug_struct("MemberReader").field("read", &how).finish()
    }
}

impl Read for MemberReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Direct(reader) => reader.read(buf),
            Inner::Framed(reader) => reader.read(buf),
            Inner::Decoded(reader) => reader.read(buf),
        }
    }
}

impl MemberReader {
    /// Whether it is stored as it is, and so seeks anywhere for the cost
    /// of a positioned read.
    pub fn is_direct(&self) -> bool {
        matches!(self.inner, Inner::Direct(_))
    }

    /// Whether it seeks backwards as well as forwards: a member stored as
    /// it is, or in a `.tar.zst` with a seek table.
    pub fn seeks_anywhere(&self) -> bool {
        matches!(self.inner, Inner::Direct(_) | Inner::Framed(_))
    }

    /// The member's size.
    pub fn size(&self) -> u64 {
        match &self.inner {
            Inner::Direct(reader) => reader.size(),
            Inner::Framed(reader) => reader.size(),
            Inner::Decoded(reader) => reader.size(),
        }
    }
}

impl Seek for MemberReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let (position, size) = match &self.inner {
            Inner::Direct(reader) => (reader.position(), reader.size()),
            Inner::Framed(reader) => (reader.position(), reader.size()),
            Inner::Decoded(reader) => (reader.position(), reader.size()),
        };
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => position.checked_add_signed(delta),
            SeekFrom::End(delta) => size.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        match &mut self.inner {
            Inner::Direct(reader) => reader.seek_to(target),
            Inner::Framed(reader) => reader.seek_to(target),
            Inner::Decoded(reader) => {
                if target < position {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "this member is decoded as it is read, so it seeks only forward",
                    ));
                }
                // Decode up to the target, or to the end if it is past it.
                let wanted = target.min(size) - position;
                let skipped = io::copy(&mut reader.take(wanted), &mut io::sink())?;
                if skipped < wanted {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the member is shorter than the archive says",
                    ));
                }
                Ok(position + skipped)
            }
        }
    }
}

/// Chunks from a producer thread. The last message is its result.
enum Message {
    Data(Vec<u8>),
    Done(std::result::Result<(), crate::ErrorReport>),
}

struct Streamed {
    receiver: Receiver<Message>,
    token: CancelToken,
    chunk: Vec<u8>,
    at: usize,
    done: bool,
}

impl Read for Streamed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        crate::check_interrupt()?;
        loop {
            if self.at < self.chunk.len() {
                let n = buf.len().min(self.chunk.len() - self.at);
                buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
                self.at += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.receiver.recv() {
                Ok(Message::Data(chunk)) => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                Ok(Message::Done(Ok(()))) => self.done = true,
                Ok(Message::Done(Err(report))) => {
                    self.done = true;
                    return Err(io::Error::other(report.to_error()));
                }
                Err(_) => {
                    self.done = true;
                    return Err(io::Error::other("the member reader stopped unexpectedly"));
                }
            }
        }
    }
}

impl Drop for Streamed {
    fn drop(&mut self) {
        // The producer notices within one chunk or one cancellation check.
        self.token.cancel();
    }
}

/// Writes chunks to the reader; fails once the reader is gone.
struct Sender(SyncSender<Message>);

impl io::Write for Sender {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        crate::check_interrupt()?;
        self.0
            .send(Message::Data(buf.to_vec()))
            .map_err(|_| io::Error::other(cancel::Cancelled))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes a member's contents, on a producer thread.
type Producer = Box<dyn FnOnce(&mut dyn io::Write) -> Result<()> + Send>;

/// Run `produce` on its own thread and read what it writes.
fn streamed(
    produce: impl FnOnce(&mut dyn io::Write) -> Result<()> + Send + 'static,
) -> Result<Streamed> {
    let (sender, receiver) = sync_channel(4);
    let token = CancelToken::new();
    let producer = token.clone();
    thread::Builder::new()
        .name("xc-member".into())
        .spawn(move || {
            let mut out = Sender(sender.clone());
            let result = cancel::scope(&producer, || produce(&mut out));
            let _ = sender.send(Message::Done(
                result.map_err(|error| crate::ErrorReport::from(&error)),
            ));
        })
        .map_err(|error| Error::from(error).context("starting a member reader"))?;
    Ok(Streamed {
        receiver,
        token,
        chunk: Vec::new(),
        at: 0,
        done: false,
    })
}

/// Copy `input` into `out` in chunks of at most 64 KiB.
fn pump(input: &mut dyn Read, out: &mut dyn io::Write) -> Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        crate::check_interrupt()?;
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        out.write_all(&buf[..n])?;
    }
}

/// Where the contents of a member stored as it is ([`flag::DIRECT`])
/// start in the archive.
pub(crate) fn direct_start(
    source: &Arc<dyn Source>,
    format: Format,
    record: &Record,
) -> Result<u64> {
    Ok(match format {
        Format::Zip => {
            let mut local = Cursor::new(source.clone(), record.header, u64::MAX);
            record.header + zip::skip_local_header(&mut local)?
        }
        _ => record.data,
    })
}

/// A reader of the member `record`, entry number `id`, of an archive in
/// `format` read from `source`.
pub(crate) fn open(
    source: &Arc<dyn Source>,
    format: Format,
    frames: Option<&Arc<SeekTable>>,
    id: u32,
    record: &Record,
) -> Result<MemberReader> {
    let source = source.clone();
    if record.has(flag::DIRECT) {
        let data = direct_start(&source, format, record)?;
        let cursor = Cursor::new(source, data, record.size);
        return Ok(MemberReader {
            inner: Inner::Direct(zip::Checked::new(cursor, record)),
        });
    }
    if record.has(flag::ENCRYPTED) {
        return Err(Error::new(
            ErrorKind::PasswordRequired,
            "this member is encrypted; reading encrypted members is not supported yet",
        ));
    }
    if let (Format::Tar(_), Some(table), false) = (format, frames, record.has(flag::SPARSE)) {
        let decoded = FramedReader::new(source, table.clone())?;
        let window = Window::new(decoded, record.data, record.size);
        return Ok(MemberReader {
            inner: Inner::Framed(zip::Checked::new(window, record)),
        });
    }
    let record = *record;
    let frames = frames.cloned();
    let produce: Producer = match format {
        Format::Zip => {
            let mut input = BufReader::with_capacity(
                64 * 1024,
                Cursor::new(source.clone(), record.header, u64::MAX),
            );
            zip::skip_local_header(&mut input)?;
            if let Some(decoder) = zip::decoder(Box::new(input), &record)? {
                return Ok(MemberReader {
                    inner: Inner::Decoded(zip::Checked::new(decoder, &record)),
                });
            }
            Box::new(move |out| native(&*source, Container::Zip, id, out))
        }
        Format::Tar(filter) => {
            Box::new(move |out| tar_member(&source, filter, frames.as_ref(), &record, out))
        }
        Format::SevenZip => Box::new(move |out| native(&*source, Container::SevenZip, id, out)),
        Format::Rar => Box::new(move |out| native(&*source, Container::Rar, id, out)),
    };
    let reader = streamed(produce)?;
    Ok(MemberReader {
        inner: Inner::Decoded(zip::Checked::new(Box::new(reader), &record)),
    })
}

/// A tar member that is not stored as-is: sparse, or in a compressed
/// stream, which has to be decoded from its start.
fn tar_member(
    source: &Arc<dyn Source>,
    filter: Filter,
    frames: Option<&Arc<SeekTable>>,
    record: &Record,
    out: &mut dyn io::Write,
) -> Result<()> {
    let read = |entry: &crate::entry::Entry, data: &mut dyn Read| -> Result<()> {
        let _ = entry;
        pump(data, out)
    };
    if filter == Filter::None {
        let start = Cursor::new(source.clone(), record.header, source.len());
        return tar_reader::read_member(BufReader::with_capacity(64 * 1024, start), read);
    }
    if let Some(table) = frames {
        let mut decoded = FramedReader::new(source.clone(), table.clone())?;
        decoded.seek(SeekFrom::Start(record.header))?;
        return tar_reader::read_member(decoded, read);
    }
    let mut decoded = filter.reader(BufReader::with_capacity(
        64 * 1024,
        Cursor::whole(source.clone()),
    ))?;
    let skipped = crate::copy(&mut (&mut decoded).take(record.header), &mut io::sink())?;
    if skipped != record.header {
        return Err(Error::truncated("the archive ends before the member"));
    }
    tar_reader::read_member(decoded, read)
}

#[cfg(feature = "libarchive")]
fn native(
    source: &dyn Source,
    container: Container,
    id: u32,
    out: &mut dyn io::Write,
) -> Result<()> {
    crate::native::read_entry(source, container, id, |data| pump(data, out))
}

#[cfg(not(feature = "libarchive"))]
fn native(_: &dyn Source, _: Container, _: u32, _: &mut dyn io::Write) -> Result<()> {
    crate::error::fail!(
        ErrorKind::UnsupportedFormat,
        "this member needs libarchive, and this build has the libarchive feature turned off"
    )
}
