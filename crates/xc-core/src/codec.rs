//! Byte-stream compression filters for tar archives: detection by
//! signature or file name, and the levels each takes.

use crate::ErrorKind;
use crate::error::{Result, fail};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;

#[cfg(feature = "experimental-bzip3")]
mod bzip3;
pub(crate) mod seekable;

const BZIP3_MAGIC: &[u8; 5] = b"BZ3v1";
pub(crate) const BZIP3_MAX_BLOCK_MIB: u32 = 32;
const BZIP3_DISABLED: &str = "bzip3 is experimental. Rebuild with --features experimental-bzip3";

/// A byte-stream compression filter around a tar archive.
///
/// What each takes in this build is [`Filter::levels`] and
/// [`Format::support`](crate::archive::Format::support).
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    /// No compression.
    None,
    /// gzip (`.gz`, `.tgz`).
    Gzip,
    /// bzip2 (`.bz2`, `.tbz2`, `.tbz`).
    Bzip2,
    /// bzip3 (`.bz3`, `.tbz3`). Experimental: only in builds with the
    /// `experimental-bzip3` feature.
    Bzip3,
    /// xz (`.xz`, `.txz`).
    Xz,
    /// Zstandard (`.zst`, `.zstd`, `.tzst`).
    Zstd,
}

/// Marks an error reading the compressed input, so that [`Decoded`] can tell
/// it from an error the decoder raised about the data.
#[derive(Debug)]
struct FromSource(io::Error);

impl fmt::Display for FromSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for FromSource {}

/// The compressed input of a decoder.
struct Source<R>(R);

impl<R: Read> Read for Source<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0
            .read(buf)
            .map_err(|error| io::Error::new(error.kind(), FromSource(error)))
    }
}

/// A decoder's output, with its errors sorted into input and data errors.
struct Decoded<D>(D);

impl<D: Read> Read for Decoded<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(|error| {
            if error
                .get_ref()
                .is_some_and(|inner| inner.is::<FromSource>())
            {
                let inner = error.into_inner().expect("checked above");
                return inner.downcast::<FromSource>().expect("checked above").0;
            }
            match error.kind() {
                io::ErrorKind::UnexpectedEof
                | io::ErrorKind::InvalidData
                | io::ErrorKind::Interrupted => error,
                _ => io::Error::new(io::ErrorKind::InvalidData, error),
            }
        })
    }
}

impl Filter {
    /// The filter whose signature `prefix` starts with; [`Filter::None`]
    /// when none matches. Eight bytes are enough.
    pub fn detect(prefix: &[u8]) -> Self {
        if prefix.starts_with(b"\x1f\x8b") {
            Self::Gzip
        } else if prefix.starts_with(b"BZh") {
            Self::Bzip2
        } else if prefix.starts_with(BZIP3_MAGIC) {
            Self::Bzip3
        } else if prefix.starts_with(b"\xfd7zXZ\0") {
            Self::Xz
        } else if prefix.starts_with(b"\x28\xb5\x2f\xfd")
            || (prefix.len() >= 4
                && (prefix[0] & 0xf0) == 0x50
                && prefix[1..4] == [0x2a, 0x4d, 0x18])
        {
            Self::Zstd
        } else {
            Self::None
        }
    }

    /// The filter a file name's extension names, ignoring case; None when
    /// it names no compression.
    pub fn from_suffix(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".gz") || name.ends_with(".tgz") {
            Some(Self::Gzip)
        } else if name.ends_with(".bz2") || name.ends_with(".tbz") || name.ends_with(".tbz2") {
            Some(Self::Bzip2)
        } else if name.ends_with(".bz3") || name.ends_with(".tbz3") {
            Some(Self::Bzip3)
        } else if name.ends_with(".xz") || name.ends_with(".txz") {
            Some(Self::Xz)
        } else if name.ends_with(".zst") || name.ends_with(".zstd") || name.ends_with(".tzst") {
            Some(Self::Zstd)
        } else {
            None
        }
    }

    /// A reader of the decompressed stream. An error reading `reader` comes
    /// back unchanged; an error the decoder raises about the data is
    /// `InvalidData`, or `UnexpectedEof` when the stream ends early.
    pub fn reader<'a, R: Read + 'a>(self, reader: R) -> Result<Box<dyn Read + 'a>> {
        if self == Self::None {
            return Ok(Box::new(reader));
        }
        Ok(Box::new(Decoded(self.decoder(Source(reader))?)))
    }

    fn decoder<'a, R: Read + 'a>(self, reader: R) -> Result<Box<dyn Read + 'a>> {
        Ok(match self {
            Self::None => Box::new(reader),
            Self::Gzip => Box::new(flate2::read::MultiGzDecoder::new(reader)),
            Self::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(reader)),
            Self::Bzip3 => {
                #[cfg(feature = "experimental-bzip3")]
                {
                    Box::new(bzip3::Reader::new(reader)?)
                }
                #[cfg(not(feature = "experimental-bzip3"))]
                fail!(ErrorKind::UnsupportedFormat, "{BZIP3_DISABLED}")
            }
            Self::Xz => {
                let stream = xz2::stream::Stream::new_stream_decoder(
                    256 * 1024 * 1024,
                    xz2::stream::CONCATENATED,
                )?;
                Box::new(xz2::read::XzDecoder::new_stream(reader, stream))
            }
            Self::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new(reader)?;
                decoder.window_log_max(27)?;
                Box::new(decoder)
            }
        })
    }

    #[doc(hidden)]
    pub fn encode<W: Write>(
        self,
        output: W,
        level: Option<u32>,
        payload: impl FnOnce(&mut dyn Write) -> Result<()>,
        finalizing: impl FnOnce(),
    ) -> Result<()> {
        let mut encoder = self.encoder(output, level)?;
        payload(&mut encoder)?;
        finalizing();
        encoder.finish()?.flush()?;
        Ok(())
    }

    /// [`encode`](Self::encode) for a whole tar archive. zstd is written
    /// in the seekable format: independent frames, compressed on several
    /// threads, then a seek table that lets a reader decode any member
    /// without the ones before it. Plain zstd decoders read it as one
    /// stream.
    pub(crate) fn encode_archive<W: Write>(
        self,
        output: W,
        level: Option<u32>,
        payload: impl FnOnce(&mut dyn Write) -> Result<()>,
        finalizing: impl FnOnce(),
    ) -> Result<()> {
        if self != Self::Zstd {
            return self.encode(output, level, payload, finalizing);
        }
        self.check_level(level)?;
        let level = level.unwrap_or(3);
        let frame_size = seekable::frame_size_for(level);
        let mut writer = seekable::Writer::new(
            output,
            level as i32,
            frame_size,
            seekable::threads_for(frame_size),
        )?;
        payload(&mut writer)?;
        finalizing();
        writer.finish()?.flush()?;
        Ok(())
    }

    /// Whether `level` is valid for this codec ([`Filter::levels`]). Does
    /// no I/O.
    pub fn check_level(self, level: Option<u32>) -> Result<()> {
        if let Some(level) = level {
            if !self.levels().is_some_and(|levels| levels.contains(level)) {
                fail!(
                    ErrorKind::InvalidRequest,
                    "invalid compression level {level} for {self:?}"
                );
            }
        }
        Ok(())
    }

    /// Whether this build includes the codec.
    pub fn check_available(self) -> Result<()> {
        let support =
            crate::archive::Format::Tar(self).support_with(&crate::capabilities::Build::compiled());
        if !support.create.is_available() {
            fail!(ErrorKind::UnsupportedFormat, "{}", BZIP3_DISABLED);
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn encoder<W: Write>(self, output: W, level: Option<u32>) -> Result<Encoder<W>> {
        self.check_level(level)?;
        Ok(match self {
            Self::None => Encoder::Plain(output),
            Self::Gzip => Encoder::Gzip(flate2::write::GzEncoder::new(
                output,
                flate2::Compression::new(level.unwrap_or(6)),
            )),
            Self::Bzip2 => Encoder::Bzip2(bzip2::write::BzEncoder::new(
                output,
                bzip2::Compression::new(level.unwrap_or(6)),
            )),
            Self::Bzip3 => {
                #[cfg(feature = "experimental-bzip3")]
                {
                    Encoder::Bzip3(bzip3::Writer::new(output, level.unwrap_or(16))?)
                }
                #[cfg(not(feature = "experimental-bzip3"))]
                fail!(ErrorKind::UnsupportedFormat, "{BZIP3_DISABLED}")
            }
            Self::Xz => Encoder::Xz(xz2::write::XzEncoder::new(output, level.unwrap_or(6))),
            Self::Zstd => Encoder::Zstd(zstd::stream::write::Encoder::new(
                output,
                level.unwrap_or(3) as i32,
            )?),
        })
    }
}

#[doc(hidden)]
pub enum Encoder<W: Write> {
    Plain(W),
    Gzip(flate2::write::GzEncoder<W>),
    Bzip2(bzip2::write::BzEncoder<W>),
    #[cfg(feature = "experimental-bzip3")]
    Bzip3(bzip3::Writer<W>),
    Xz(xz2::write::XzEncoder<W>),
    Zstd(zstd::stream::write::Encoder<'static, W>),
}

impl<W: Write> Encoder<W> {
    pub fn finish(self) -> io::Result<W> {
        match self {
            Self::Plain(w) => Ok(w),
            Self::Gzip(w) => w.finish(),
            Self::Bzip2(w) => w.finish(),
            #[cfg(feature = "experimental-bzip3")]
            Self::Bzip3(w) => w.finish(),
            Self::Xz(w) => w.finish(),
            Self::Zstd(w) => w.finish(),
        }
    }

    fn writer(&mut self) -> &mut dyn Write {
        match self {
            Self::Plain(w) => w,
            Self::Gzip(w) => w,
            Self::Bzip2(w) => w,
            #[cfg(feature = "experimental-bzip3")]
            Self::Bzip3(w) => w,
            Self::Xz(w) => w,
            Self::Zstd(w) => w,
        }
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer().flush()
    }
}
