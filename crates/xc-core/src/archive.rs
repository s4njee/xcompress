//! Container selection and shared entry I/O for the archive frontends.
//!
//! A tar container may wrap a byte-stream filter. ZIP, 7z, and RAR
//! choose their entry codecs inside the container instead.

use crate::Sink;
use crate::capabilities::Build;
use crate::codec::Filter;
use crate::entry::{self, Entry, EntryContent, Source, WalkDecision, WalkSettings};
use crate::error::{Context, Result, require};
#[cfg(feature = "libarchive")]
use crate::native;
use crate::progress::Progress;
use crate::tarball::{self, Style};
use crate::{Error, ErrorKind};
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// An archive format: a container, and for tar its compression filter.
///
/// What a format can do in this build is [`Format::support`].
///
/// ```
/// use std::path::Path;
/// use xc_core::archive::Format;
/// use xc_core::codec::Filter;
///
/// assert_eq!(Format::from_path(Path::new("a.tar.zst")), Some(Format::Tar(Filter::Zstd)));
/// assert_eq!(Format::detect(b"PK\x03\x04"), Format::Zip);
/// assert_eq!(Format::detect(b"\x1f\x8b"), Format::Tar(Filter::Gzip));
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// A tar archive, through a byte-stream [`Filter`] (`Filter::None` for plain tar).
    Tar(Filter),
    /// A ZIP archive. Needs the `libarchive` feature.
    Zip,
    /// A 7z archive. Needs the `libarchive` feature.
    SevenZip,
    /// A RAR archive. Reading needs the `libarchive` feature; creating also
    /// needs `rar-create` and RARLAB's `rar` program.
    Rar,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadAccess {
    Stream,
    SeekableFile,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteAccess {
    /// Writes directly to a byte sink, which can be stdout.
    Stream,
    /// Takes a byte sink but may stage compressed data before writing it.
    BufferedStream,
    /// Runs a helper in a temporary workspace, then copies to the sink.
    Staged { helper: &'static str },
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Metadata {
    /// Tar modes, timestamps and links, with extensions controlled by the tar dialect.
    TarRecords,
    /// Container modes, timestamps and symlinks. No tar-specific restore metadata.
    UnixBasics,
    /// Only regular files and directories. Staging copies a subset of attributes.
    StagedFilesAndDirectories,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputProgress {
    /// Counts bytes consumed from each file, even when output is buffered.
    PerFile,
    /// Can report phases and a final count, but no live per-file counts.
    Phases,
}

// How the frontends drive a format. Callers use [`Format::support`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Capabilities {
    pub read: ReadAccess,
    pub write: WriteAccess,
    /// Can skip unread payload by seeking over raw tar records when the
    /// source supports it. Not the same as requiring a seekable input.
    pub seek_records: bool,
    pub read_metadata: Metadata,
    pub write_metadata: Metadata,
    pub input_progress: InputProgress,
}

/// Containers that libarchive reads, recognized by their signatures. The
/// detection itself needs no libarchive.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Container {
    Zip,
    SevenZip,
    Rar,
}

impl Container {
    pub fn detect(prefix: &[u8]) -> Option<Self> {
        // An empty ZIP64 archive can start with its 64-bit end record.
        if [b"PK\x03\x04", b"PK\x05\x06", b"PK\x06\x06", b"PK\x07\x08"]
            .into_iter()
            .any(|magic| prefix.starts_with(magic))
        {
            Some(Self::Zip)
        } else if prefix.starts_with(&[55, 122, 188, 175, 39, 28]) {
            Some(Self::SevenZip)
        } else if prefix.starts_with(&[82, 97, 114, 33, 26, 7]) {
            Some(Self::Rar)
        } else {
            None
        }
    }
}

const NO_LIBARCHIVE: &str =
    "ZIP, 7z and RAR need libarchive, and this build has the libarchive feature turned off";

const NO_RAR_CREATE: &str =
    "creating RAR archives needs the rar-create feature, which this build has turned off";

impl Format {
    #[doc(hidden)]
    pub const fn capabilities(self) -> Capabilities {
        use {InputProgress::*, Metadata::*, ReadAccess::SeekableFile, WriteAccess::*};
        match self {
            Self::Tar(filter) => Capabilities {
                read: ReadAccess::Stream,
                write: Stream,
                seek_records: matches!(filter, Filter::None),
                read_metadata: TarRecords,
                write_metadata: TarRecords,
                input_progress: PerFile,
            },
            Self::Zip | Self::SevenZip => Capabilities {
                read: SeekableFile,
                write: if matches!(self, Self::Zip) {
                    Stream
                } else {
                    BufferedStream
                },
                seek_records: false,
                read_metadata: UnixBasics,
                write_metadata: UnixBasics,
                input_progress: PerFile,
            },
            Self::Rar => Capabilities {
                read: SeekableFile,
                write: Staged { helper: "rar" },
                seek_records: false,
                read_metadata: UnixBasics,
                write_metadata: StagedFilesAndDirectories,
                input_progress: Phases,
            },
        }
    }

    /// Whether this build can create the format at `level`. Does no I/O, so
    /// a request can be refused before it starts.
    /// The checks come from [`Format::support_with`], so they agree with
    /// what [`crate::capabilities`] reports.
    pub fn check_create(self, level: Option<u32>) -> Result<()> {
        let Self::Tar(filter) = self else {
            let support = self.support_with(&Build::compiled());
            if !support.create.is_available() {
                let reason = if self == Self::Rar {
                    NO_RAR_CREATE
                } else {
                    NO_LIBARCHIVE
                };
                crate::error::fail!(ErrorKind::UnsupportedFormat, "{reason}");
            }
            let levels = support.levels.expect("ZIP, 7z and RAR take levels");
            let prefix = if self == Self::Rar { "RAR c" } else { "c" };
            require!(
                level.is_none_or(|level| levels.contains(level)),
                ErrorKind::InvalidRequest,
                "{prefix}ompression level must be between {} and {}",
                levels.min,
                levels.max
            );
            return Ok(());
        };
        filter.check_available()?;
        filter.check_level(level)
    }

    /// The format a file name's extension names, such as `.tar.gz` or `.7z`,
    /// ignoring case. `-` (standard input or output) is plain tar. None for
    /// an extension xc does not know.
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.as_os_str().to_string_lossy().to_ascii_lowercase();
        let suffix = |extensions: &[&str]| extensions.iter().any(|ext| name.ends_with(ext));
        Some(if path == Path::new("-") || suffix(&[".tar"]) {
            Self::Tar(Filter::None)
        } else if suffix(&[".tar.gz", ".tgz"]) {
            Self::Tar(Filter::Gzip)
        } else if suffix(&[".tar.bz2", ".tbz2", ".tbz"]) {
            Self::Tar(Filter::Bzip2)
        } else if suffix(&[".tar.bz3", ".tbz3"]) {
            Self::Tar(Filter::Bzip3)
        } else if suffix(&[".tar.xz", ".txz"]) {
            Self::Tar(Filter::Xz)
        } else if suffix(&[".tar.zst", ".tar.zstd", ".tzst"]) {
            Self::Tar(Filter::Zstd)
        } else if suffix(&[".zip"]) {
            Self::Zip
        } else if suffix(&[".7z"]) {
            Self::SevenZip
        } else if suffix(&[".rar"]) {
            Self::Rar
        } else {
            return None;
        })
    }

    /// The format whose signature `prefix` starts with; plain tar when none matches.
    pub fn detect(prefix: &[u8]) -> Self {
        match Container::detect(prefix) {
            Some(Container::Zip) => Self::Zip,
            Some(Container::SevenZip) => Self::SevenZip,
            Some(Container::Rar) => Self::Rar,
            None => Self::Tar(Filter::detect(prefix)),
        }
    }

    fn payload_total(self, sources: &[Source]) -> Result<Option<u64>> {
        if self.capabilities().input_progress == InputProgress::Phases {
            // RARLAB does not expose a trustworthy live count. Measure the
            // exact byte total while staging, not by assuming every input
            // path will turn into a regular file.
            return Ok(None);
        }
        if matches!(self, Self::Tar(_)) {
            return tarball::total(sources).map(Some);
        }
        sources
            .iter()
            .try_fold(0u64, |sum, source| {
                sum.checked_add(source.entry.size)
                    .ok_or_else(crate::error::input_size_overflow)
            })
            .map(Some)
    }

    #[doc(hidden)]
    /// Create using XC's atomic publication policy for named destinations.
    /// All current writers accept a stream, but staged writers may emit late.
    pub fn create(
        self,
        destination: Sink<'_>,
        level: Option<u32>,
        roots: impl IntoIterator<Item = (PathBuf, PathBuf)>,
        overwrite: bool,
        progress: &Progress,
    ) -> Result<()> {
        let output = destination
            .path()
            .map(crate::canonical_output)
            .transpose()?
            .flatten();
        let outputs = output.as_deref().into_iter().collect::<Vec<_>>();
        let sources = entry::walk_sources(
            roots,
            &outputs,
            WalkSettings {
                depth_limit: usize::MAX,
                archive_inode: destination.stream_file(),
                // A job's caller decides whether to show it.
                report_output: true,
                ..WalkSettings::default()
            },
            |_| Ok(WalkDecision::Include),
            |_, _, _| true,
        )?;
        require!(
            !sources.is_empty(),
            ErrorKind::InvalidRequest,
            "no archive inputs"
        );
        progress.start(self.payload_total(&sources)?);
        crate::write_output(destination, overwrite, |output| {
            self.encode(&mut progress.writer(output), level, &sources, progress)
        })?;
        progress.finish();
        Ok(())
    }

    fn encode(
        self,
        output: &mut dyn Write,
        level: Option<u32>,
        sources: &[Source],
        progress: &Progress,
    ) -> Result<()> {
        match self {
            Self::Tar(filter) => filter.encode_archive(
                output,
                level,
                |writer| tarball::create(writer, sources, Style::Gnu, progress, None, None),
                || progress.phase(crate::progress::Phase::FinishingCompression),
            ),
            #[cfg(feature = "libarchive")]
            Self::Zip => native::create(output, Container::Zip, level, sources, progress),
            #[cfg(feature = "libarchive")]
            Self::SevenZip => native::create(output, Container::SevenZip, level, sources, progress),
            #[cfg(not(feature = "libarchive"))]
            Self::Zip | Self::SevenZip => {
                crate::error::fail!(ErrorKind::UnsupportedFormat, "{NO_LIBARCHIVE}")
            }
            #[cfg(feature = "rar-create")]
            Self::Rar => native::rar_create(output, level, sources, progress),
            #[cfg(not(feature = "rar-create"))]
            Self::Rar => crate::error::fail!(ErrorKind::UnsupportedFormat, "{NO_RAR_CREATE}"),
        }
    }
}

#[doc(hidden)]
/// Detect an archive by content and visit entries without materializing
/// their payloads. The adapter drains and validates any unread data.
pub fn visit(
    path: &Path,
    visitor: impl FnMut(&Entry, &mut dyn EntryContent) -> Result<()>,
) -> Result<()> {
    if path == Path::new("-") {
        let (prefix, input) = crate::probe(crate::open_input(path)?)?;
        if prefix.is_empty() {
            return Err(Error::new(ErrorKind::NotAnArchive, "empty archive input"));
        }
        let format = Format::detect(&prefix);
        require!(
            format.capabilities().read == ReadAccess::Stream,
            ErrorKind::InvalidRequest,
            "ZIP, 7z and RAR input needs an archive file"
        );
        let Format::Tar(filter) = format else {
            unreachable!("only tar accepts nonseekable sources")
        };
        return visit_tar(filter, input, visitor);
    }

    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut input = BufReader::new(file);
    // A named path can be a FIFO. A single read can return fewer bytes
    // than the file signature, so fill the probe before selecting a reader.
    let (prefix, _) = crate::probe(&mut input)?;
    if prefix.is_empty() {
        return Err(Error::new(ErrorKind::NotAnArchive, "empty archive input"));
    }
    let native = match Format::detect(&prefix) {
        Format::Tar(filter) => return visit_tar(filter, Cursor::new(prefix).chain(input), visitor),
        Format::Zip => Container::Zip,
        Format::SevenZip => Container::SevenZip,
        Format::Rar => Container::Rar,
    };
    let mut file = input.into_inner();
    file.rewind()
        .context("archive format needs a seekable file")
        .map_err(|error| error.with_kind(ErrorKind::InvalidRequest))?;
    #[cfg(feature = "libarchive")]
    {
        let mut visitor = visitor;
        native::visit(file, native, |entry, mut data| visitor(entry, &mut data))
    }
    #[cfg(not(feature = "libarchive"))]
    {
        let _ = (file, native);
        crate::error::fail!(ErrorKind::UnsupportedFormat, "{NO_LIBARCHIVE}")
    }
}

fn visit_tar(
    filter: Filter,
    input: impl Read + 'static,
    mut visitor: impl FnMut(&Entry, &mut dyn EntryContent) -> Result<()>,
) -> Result<()> {
    tarball::visit_metadata(filter.reader(input)?, false, |entry, header, _, data| {
        if header.entry_type().as_byte() == b'V' {
            return Ok(());
        }
        visitor(entry, data)
    })
    .map_err(|error| {
        // A recognized compressed stream that decodes to something other
        // than tar is more likely damaged than something else.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{Kind, scan};
    use std::fs;

    #[test]
    fn format_capabilities_distinguish_seeking_staging_and_progress() {
        for filter in [
            Filter::None,
            Filter::Gzip,
            Filter::Bzip2,
            Filter::Bzip3,
            Filter::Xz,
            Filter::Zstd,
        ] {
            let tar = Format::Tar(filter).capabilities();
            assert_eq!(tar.read, ReadAccess::Stream);
            assert_eq!(tar.write, WriteAccess::Stream);
            assert_eq!(tar.seek_records, filter == Filter::None);
            assert_eq!(tar.read_metadata, Metadata::TarRecords);
            assert_eq!(tar.write_metadata, Metadata::TarRecords);
            assert_eq!(tar.input_progress, InputProgress::PerFile);
        }
        for (format, write, metadata, progress) in [
            (
                Format::Zip,
                WriteAccess::Stream,
                Metadata::UnixBasics,
                InputProgress::PerFile,
            ),
            (
                Format::SevenZip,
                WriteAccess::BufferedStream,
                Metadata::UnixBasics,
                InputProgress::PerFile,
            ),
            (
                Format::Rar,
                WriteAccess::Staged { helper: "rar" },
                Metadata::StagedFilesAndDirectories,
                InputProgress::Phases,
            ),
        ] {
            let got = format.capabilities();
            assert_eq!(got.read, ReadAccess::SeekableFile);
            assert!(!got.seek_records);
            assert_eq!(got.write, write);
            assert_eq!(got.read_metadata, Metadata::UnixBasics);
            assert_eq!(got.write_metadata, metadata);
            assert_eq!(got.input_progress, progress);
        }
    }

    #[test]
    fn shared_writer_counts_payloads_and_reader_yields_partial_streams() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("one");
        let alias = root.path().join("two");
        fs::write(&source, b"contents")?;
        fs::hard_link(&source, &alias)?;
        let roots = [
            (source, PathBuf::from("one")),
            (alias, PathBuf::from("two")),
        ];
        let sources = scan(roots.clone(), None, |_| false)?;
        let tar = Format::Tar(Filter::Zstd);
        assert_eq!(tar.payload_total(&sources)?, Some(8));
        assert_eq!(Format::Zip.payload_total(&sources)?, Some(16));
        assert_eq!(Format::Rar.payload_total(&sources)?, None);

        // Neither the input suffix nor the test reader supplies the format.
        // Read only a single byte from each body and let the adapter drain it.
        for format in [tar, Format::Zip, Format::SevenZip] {
            let output = root.path().join("extensionless");
            format.create(
                crate::Sink::File(&output),
                None,
                roots.clone(),
                false,
                &Progress::default(),
            )?;
            let mut names = Vec::new();
            let mut links = Vec::new();
            visit(&output, |entry, content| {
                names.push(entry.path.clone());
                match &entry.kind {
                    Kind::Hardlink(target) => links.push(target.clone()),
                    Kind::File => {
                        let mut first = [0; 1];
                        content.read_exact(&mut first)?;
                        assert_eq!(first, *b"c");
                    }
                    other => panic!("unexpected entry type {other:?}"),
                }
                Ok(())
            })?;
            assert_eq!(names, [PathBuf::from("one"), PathBuf::from("two")]);
            if format == tar {
                assert_eq!(links, [PathBuf::from("one")]);
            } else {
                assert!(links.is_empty());
            }
            fs::remove_file(output)?;
        }
        Ok(())
    }
}
