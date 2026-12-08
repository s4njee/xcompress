//! Browsing an archive without extracting it (backlog E2).
//!
//! [`ArchiveIndex::open`] reads an archive's list of entries once and keeps
//! it: for ZIP, its central directory; for tar, every header; for 7z and
//! RAR, the headers libarchive reports. Each entry has an [`EntryId`] and
//! its metadata, as [`EntryInfo`]. Fields the format does not store are
//! `None`, never zero: `docs/browsing.md` lists which formats store which.
//!
//! An index reads any member's contents on demand ([`ArchiveIndex::read`]):
//! a ZIP member or an uncompressed tar member without reading the members
//! before it. An [`IndexCache`] keeps indexes on disk, so that opening an
//! unchanged archive again reads nothing but the cache.
//! [`ArchiveIndex::tree`] shows the entries as directories, with paths
//! normalized, implicit directories filled in and unsafe names flagged.
//! [`ArchiveIndex::info`] sums up the whole archive, names in legacy
//! encodings are guessed and can be re-decoded
//! ([`ArchiveIndex::set_name_encoding`]), and
//! [`ArchiveIndex::open_member`] opens an archive inside another.
//! [`probe`] tells whether any file is an archive, reading 8 KiB at most.
//! [`Engine::open`] builds an index on its own thread, with events and
//! cancellation, like any job.

mod cache;
mod encoding;
mod framed;
mod nested;
mod probe;
mod read;
mod scan;
mod sevenzip;
mod source;
mod store;
mod temp;
mod tree;
mod zip;

pub use cache::IndexCache;
pub use encoding::{Encoding, NameEncoding};
pub use probe::{FormatInfo, PROBE_BLOCK, ProbeKind, probe};
pub use read::MemberReader;
pub(crate) use source::Source;
pub use temp::{TempArea, TempMember};
pub use tree::{ListOptions, NodeId, NodeInfo, Page, SortBy, TreeView, UnsafeName};

use crate::Error;
use crate::archive::Format;
use crate::cancel::{self, CancelToken};
use crate::codec::Filter;
use crate::error::{Context, Result};
use crate::job::Engine;
use crate::progress::{self, Phase, Progress};
use crate::questions::Timestamp;
use serde::{Deserialize, Serialize};
use source::{FileSource, Identity};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread;
use store::{Record, Store, Time, flag, kind};

/// Facts about a whole archive, for a Properties dialog or a status bar,
/// from [`ArchiveIndex::info`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ArchiveInfo {
    /// The archive's path.
    pub path: PathBuf,
    /// Its format, and for a tar its compression.
    pub format: Format,
    /// The format's name for display, such as `tar.zst`, `ZIP` or `RAR5`.
    pub format_name: String,
    /// Whether members are compressed together, so that reaching one
    /// decodes those before it: a compressed tar, or a solid 7z or RAR.
    /// None when xc cannot tell.
    pub solid: Option<bool>,
    /// How many entries have encrypted contents.
    pub encrypted_entries: u64,
    /// Whether the list of entries itself is encrypted.
    pub encrypted_headers: bool,
    /// The archive's comment, as text.
    pub comment: Option<String>,
    /// Whether the archive says it is one volume of several.
    pub multi_volume: bool,
    /// Bytes before the archive proper, such as a self-extractor's
    /// program; zero for most archives.
    pub prefix: u64,
    /// The number of entries.
    pub entries: u64,
    /// The number of regular files.
    pub files: u64,
    /// The number of directories the archive stores.
    pub directories: u64,
    /// The total size of the files' contents.
    pub unpacked_size: u64,
    /// The total size of the files' contents inside the archive, when the
    /// format records it for every file (ZIP).
    pub packed_size: Option<u64>,
    /// The archive file's size.
    pub archive_size: u64,
    /// `archive_size` divided by `unpacked_size`; None when nothing is
    /// unpacked.
    pub ratio: Option<f64>,
    /// The program or system that made the archive, where it says.
    pub creator: Option<String>,
    /// For a `.tar.zst` with a seek table, its number of independent
    /// frames: any member is read by decoding only the frames that hold
    /// it. None for anything else.
    #[serde(default)]
    pub frames: Option<u64>,
}

/// The encoding of a ZIP file's names that are not marked UTF-8, guessed
/// from its central directory, for jobs that list or extract it through
/// libarchive. Leaves the file at its start. None when the directory
/// cannot be read.
#[cfg(feature = "libarchive")]
pub(crate) fn zip_name_encoding(file: &File) -> Option<Encoding> {
    use std::io::Seek;
    let len = file.metadata().ok()?.len();
    let mut input = file;
    let mut builder = store::Builder::default();
    let scanned = zip::scan(&mut input, len, &mut builder, |_| {});
    input.rewind().ok()?;
    scanned.ok()?;
    Some(guess_encoding(&builder.finish()).encoding)
}

/// A ZIP name or link target from libarchive, which passes on the bytes of
/// names that are not marked UTF-8: valid UTF-8 stays, anything else is
/// decoded with `encoding`, or with a guess from the name alone.
#[cfg(feature = "libarchive")]
pub(crate) fn zip_name(bytes: &[u8], encoding: Option<Encoding>) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => encoding
            .unwrap_or_else(|| encoding::guess(std::iter::once(bytes)).encoding)
            .decode(bytes),
    }
}

/// Guess the encoding of the names in `store` that are not marked UTF-8.
fn guess_encoding(store: &Store) -> NameEncoding {
    encoding::guess(
        store
            .records
            .iter()
            .filter(|record| !record.has(flag::UTF8))
            .map(|record| store.name(record)),
    )
}

/// What reading one member costs, from [`ArchiveIndex::access`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "access", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Access {
    /// Stored as it is, in a ZIP or an uncompressed tar: read straight
    /// from its offset, and seekable anywhere.
    Direct,
    /// Decoded from its own data only: a compressed ZIP member, or a sparse
    /// tar member.
    Decoded {
        /// The bytes of its data in the archive, when known.
        packed: Option<u64>,
    },
    /// Decoded from the frames that hold it, and nothing before them: a
    /// member of a `.tar.zst` with a seek table, as `xc create` writes
    /// them. It seeks anywhere, decoding at most one frame per seek.
    Framed {
        /// How many frames hold its contents.
        frames: u32,
        /// The decoded size of those frames: what reading all of it costs.
        decoded: u64,
    },
    /// Reached by decoding what comes before it: a member of a compressed
    /// tar, or of a 7z or RAR, which may be solid.
    AfterOthers {
        /// The bytes of other members' contents decoded first.
        before: u64,
        /// Whether `before` is exact. It is an upper bound for 7z and RAR,
        /// where a solid block may start after the archive's start, or
        /// members may not be solid at all.
        exact: bool,
    },
}

/// An entry's position in its archive, counting from zero in the order the
/// archive stores entries. It identifies the entry for as long as the
/// archive does not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EntryId(pub u32);

/// What an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link; see [`EntryInfo::link_target`].
    Symlink,
    /// A hard link to an earlier entry; see [`EntryInfo::link_target`].
    Hardlink,
    /// A device, FIFO or another kind xc does not extract.
    Other,
}

/// How an entry is compressed inside its archive. Only ZIP names a method
/// per entry; tar compresses the whole archive ([`crate::codec::Filter`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Method {
    /// Not compressed.
    Stored,
    /// Deflate.
    Deflate,
    /// Deflate64, which xc reads through libarchive.
    Deflate64,
    /// bzip2.
    Bzip2,
    /// LZMA.
    Lzma,
    /// PPMd, which xc reads through libarchive.
    Ppmd,
    /// xz.
    Xz,
    /// Zstandard.
    Zstd,
    /// A method xc does not know, by its number in the format.
    Other {
        /// The format's number for it.
        id: u16,
    },
}

impl Method {
    fn from_zip(id: u16) -> Self {
        match id {
            zip::STORED => Self::Stored,
            zip::DEFLATE => Self::Deflate,
            zip::DEFLATE64 => Self::Deflate64,
            zip::BZIP2 => Self::Bzip2,
            zip::LZMA => Self::Lzma,
            zip::PPMD => Self::Ppmd,
            zip::XZ => Self::Xz,
            zip::ZSTD => Self::Zstd,
            id => Self::Other { id },
        }
    }

    /// A short English name, such as "Deflate".
    pub fn label(self) -> String {
        match self {
            Self::Stored => "Stored".into(),
            Self::Deflate => "Deflate".into(),
            Self::Deflate64 => "Deflate64".into(),
            Self::Bzip2 => "bzip2".into(),
            Self::Lzma => "LZMA".into(),
            Self::Ppmd => "PPMd".into(),
            Self::Xz => "xz".into(),
            Self::Zstd => "Zstandard".into(),
            Self::Other { id } => format!("method {id}"),
        }
    }
}

/// One entry's metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EntryInfo {
    /// Its position in the archive; also its original order.
    pub id: EntryId,
    /// Its name exactly as the archive stores it, for exact round trips.
    /// A directory's trailing `/` is left out.
    pub raw_name: Vec<u8>,
    /// Its name as text, decoded for display.
    pub name: String,
    /// What it is.
    pub kind: EntryKind,
    /// Its uncompressed size in bytes. Zero for directories and links.
    pub size: u64,
    /// The bytes it takes in the archive, when the format records it.
    pub packed_size: Option<u64>,
    /// Its compression method, for formats that compress each entry.
    pub method: Option<Method>,
    /// The CRC-32 of its contents, when the archive stores one.
    pub crc32: Option<u32>,
    /// Whether its contents are encrypted.
    pub encrypted: bool,
    /// Its permission bits, including setuid, setgid and sticky.
    pub mode: Option<u32>,
    /// Its owner's user id.
    pub uid: Option<u32>,
    /// Its group id.
    pub gid: Option<u32>,
    /// Its owner's user name.
    pub user: Option<String>,
    /// Its group name.
    pub group: Option<String>,
    /// When it was last modified.
    pub modified: Option<Timestamp>,
    /// When it was last read.
    pub accessed: Option<Timestamp>,
    /// When its metadata last changed.
    pub changed: Option<Timestamp>,
    /// When it was created.
    pub created: Option<Timestamp>,
    /// What a link points to: a path for a symlink, an earlier entry's
    /// name for a hard link.
    pub link_target: Option<String>,
    /// Whether the archive stores it as a sparse file.
    pub sparse: bool,
    /// Its comment, for formats with per-entry comments.
    pub comment: Option<String>,
}

/// Facts about the whole archive, gathered while indexing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub comment: Option<Vec<u8>>,
    pub creator: Option<String>,
    pub encrypted_headers: bool,
    /// libarchive's name for the format, such as "RAR5".
    pub format_name: Option<String>,
    pub solid: Option<bool>,
    pub multi_volume: bool,
    /// Bytes before the archive proper, such as a self-extractor's program.
    pub prefix: u64,
}

impl Facts {
    /// These facts, with what the 7z or RAR headers say.
    fn with(mut self, headers: sevenzip::Headers) -> Self {
        self.solid = headers.solid;
        self.encrypted_headers |= headers.encrypted_headers;
        self.multi_volume |= headers.multi_volume;
        self
    }
}

/// How to open an index.
#[derive(Clone)]
pub struct OpenOptions {
    progress: Progress,
    cache: Option<IndexCache>,
    max_depth: u32,
    max_spool: u64,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            progress: Progress::default(),
            cache: None,
            max_depth: 8,
            max_spool: 8 << 30,
        }
    }
}

impl std::fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOptions")
            .field("cache", &self.cache)
            .field("max_depth", &self.max_depth)
            .field("max_spool", &self.max_spool)
            .finish_non_exhaustive()
    }
}

impl OpenOptions {
    /// Open with no progress reports and no cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Report to `progress`: a `Scanning` phase and the bytes read.
    pub fn progress(mut self, progress: Progress) -> Self {
        self.progress = progress;
        self
    }

    /// Load the index from `cache` when it has one for the archive as it
    /// is now, and save it there otherwise.
    pub fn cache(mut self, cache: IndexCache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Limits for archives opened inside this one
    /// ([`ArchiveIndex::open_member`]): at most `max_depth` levels below
    /// it, and at most `max_spool` bytes of members copied to temporary
    /// files at once, across every level. The defaults are 8 levels and
    /// 8 GiB. Archives opened inside keep the limits of the outermost.
    pub fn nesting(mut self, max_depth: u32, max_spool: u64) -> Self {
        self.max_depth = max_depth;
        self.max_spool = max_spool;
        self
    }
}

/// An archive's entries, read once and kept, for browsing.
///
/// Opening reads the archive's directory: ZIP's central directory, or
/// every tar or libarchive header. It does not read or decode member data,
/// except for compressed tar, where reaching each header means decoding
/// everything before it. The index keeps the archive open, and notices if
/// the file changes: reading from a changed archive fails with
/// `SourceChanged`.
///
/// ```
/// use std::io::Read;
/// use xc_core::browse::{ArchiveIndex, EntryKind};
/// use xc_core::job::{Create, Engine, Request};
///
/// let dir = tempfile::tempdir()?;
/// std::fs::write(dir.path().join("a.txt"), "hello")?;
/// let archive = dir.path().join("a.zip");
/// Engine::new()
///     .run(Request::Create(Create {
///         archive: archive.clone(),
///         sources: vec![dir.path().join("a.txt")],
///         format: None,
///         level: None,
///         overwrite: false,
///     }))
///     .into_outcome()?;
///
/// let index = ArchiveIndex::open(&archive)?;
/// let entry = index.entries().find(|entry| entry.name.ends_with("a.txt")).unwrap();
/// assert_eq!(entry.kind, EntryKind::File);
/// assert_eq!(entry.size, 5);
/// assert_eq!(entry.crc32, Some(0x3610a686));
///
/// let mut contents = String::new();
/// index.read(entry.id)?.read_to_string(&mut contents)?;
/// assert_eq!(contents, "hello");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct ArchiveIndex {
    path: PathBuf,
    format: Format,
    source: Arc<dyn Source>,
    store: Store,
    facts: Facts,
    cached: bool,
    /// Built on first use.
    tree: OnceLock<tree::Tree>,
    /// A `.tar.zst`'s seek table, when it has one.
    frames: Option<Arc<framed::SeekTable>>,
    /// For 7z and RAR, the bytes of file contents before each entry, built
    /// on first use.
    before: OnceLock<Vec<u64>>,
    /// The guessed encoding of names that are not marked UTF-8.
    guessed: NameEncoding,
    /// The caller's choice, which wins over the guess.
    chosen: Option<Encoding>,
    /// How deep inside other archives this one is, and the limits.
    nesting: nested::Nesting,
    /// The temporary copy this index reads, for an archive that was a
    /// compressed member of another. Removed when the index is dropped.
    _spool: Option<nested::Spool>,
}

impl ArchiveIndex {
    /// Index the archive at `path`, on this thread. Cancel it through
    /// [`crate::cancel::scope`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, &OpenOptions::default())
    }

    /// [`open`](Self::open), with `options`.
    pub fn open_with(path: impl AsRef<Path>, options: &OpenOptions) -> Result<Self> {
        let path = path.as_ref();
        Self::build(path, options).map_err(|error| error.in_archive(path))
    }

    fn build(path: &Path, options: &OpenOptions) -> Result<Self> {
        if path == Path::new("-") {
            return Err(Error::invalid_request(
                "browsing needs an archive file, not standard input",
            ));
        }
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let identity = Identity::of(&file)?;
        if !file.metadata()?.is_file() {
            return Err(Error::invalid_request(
                "browsing needs a regular archive file",
            ));
        }
        let progress = &options.progress;
        progress.begin(Some(identity.len), Phase::Scanning);
        let canonical = options
            .cache
            .as_ref()
            .and_then(|_| std::fs::canonicalize(path).ok());
        let cached = options
            .cache
            .as_ref()
            .zip(canonical.as_deref())
            .and_then(|(cache, canonical)| cache.load(canonical, &identity));
        let source: Arc<dyn Source> = Arc::new(FileSource { file, identity });
        let was_cached = cached.is_some();
        let (format, store, facts) = match cached {
            Some(index) => index,
            None => {
                let built = scan::build(&source, progress)?;
                if let Some((cache, canonical)) = options.cache.as_ref().zip(canonical.as_deref()) {
                    cache.save(canonical, &identity, built.0, &built.1, &built.2);
                }
                built
            }
        };
        progress.external_input(identity.len);
        progress.finish();
        let mut index = Self::assemble(path.to_owned(), format, source, store, facts);
        index.cached = was_cached;
        index.nesting = nested::Nesting::outermost(options);
        Ok(index)
    }

    /// An index of what `source` holds, read now.
    fn scan(path: PathBuf, source: Arc<dyn Source>, progress: &Progress) -> Result<Self> {
        let len = source.len();
        progress.begin(Some(len), Phase::Scanning);
        let (format, store, facts) =
            scan::build(&source, progress).map_err(|error| error.in_archive(&path))?;
        progress.external_input(len);
        progress.finish();
        Ok(Self::assemble(path, format, source, store, facts))
    }

    fn assemble(
        path: PathBuf,
        format: Format,
        source: Arc<dyn Source>,
        store: Store,
        facts: Facts,
    ) -> Self {
        let guessed = guess_encoding(&store);
        // Read again for a cached index; it is a few small reads.
        let frames = match format {
            Format::Tar(Filter::Zstd) => framed::SeekTable::read(&*source)
                .ok()
                .flatten()
                .map(Arc::new),
            _ => None,
        };
        Self {
            path,
            format,
            frames,
            source,
            store,
            facts,
            cached: false,
            tree: OnceLock::new(),
            before: OnceLock::new(),
            guessed,
            chosen: None,
            nesting: nested::Nesting::outermost(&OpenOptions::default()),
            _spool: None,
        }
    }

    /// The archive's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The archive's format.
    pub fn format(&self) -> Format {
        self.format
    }

    /// Whether this index came from an [`IndexCache`] rather than from
    /// reading the archive.
    pub fn is_cached(&self) -> bool {
        self.cached
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.store.records.len()
    }

    /// Whether the archive has no entries.
    pub fn is_empty(&self) -> bool {
        self.store.records.is_empty()
    }

    /// The entry `id`, or None when there is no such entry.
    pub fn entry(&self, id: EntryId) -> Option<EntryInfo> {
        let record = self.store.records.get(id.0 as usize)?;
        Some(self.entry_info(id, record))
    }

    /// Every entry, in archive order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = EntryInfo> + '_ {
        self.store
            .records
            .iter()
            .enumerate()
            .map(|(at, record)| self.entry_info(EntryId(at as u32), record))
    }

    /// Facts about the whole archive. Counting walks the index once.
    pub fn info(&self) -> ArchiveInfo {
        let mut info = ArchiveInfo {
            path: self.path.clone(),
            format: self.format,
            format_name: self.format_name(),
            solid: self.facts.solid,
            encrypted_entries: 0,
            encrypted_headers: self.facts.encrypted_headers,
            comment: self
                .facts
                .comment
                .as_deref()
                .map(|comment| self.text(comment, None)),
            multi_volume: self.facts.multi_volume,
            prefix: self.facts.prefix,
            entries: self.len() as u64,
            files: 0,
            directories: 0,
            unpacked_size: 0,
            packed_size: Some(0),
            archive_size: self.source.len(),
            ratio: None,
            creator: self.facts.creator.clone(),
            frames: self.frames.as_ref().map(|table| table.frames() as u64),
        };
        for record in &self.store.records {
            info.encrypted_entries += u64::from(record.has(flag::ENCRYPTED));
            match record.kind {
                kind::FILE => {
                    info.files += 1;
                    info.unpacked_size = info.unpacked_size.saturating_add(record.size);
                    info.packed_size = info
                        .packed_size
                        .filter(|_| record.has(flag::PACKED))
                        .map(|sum| sum.saturating_add(record.packed));
                }
                kind::DIRECTORY => info.directories += 1,
                _ => {}
            }
        }
        if info.files == 0 && self.format != Format::Zip {
            info.packed_size = None;
        }
        info.ratio =
            (info.unpacked_size > 0).then(|| info.archive_size as f64 / info.unpacked_size as f64);
        info
    }

    fn format_name(&self) -> String {
        match self.format {
            Format::Tar(filter) => match filter {
                Filter::None => "tar",
                Filter::Gzip => "tar.gz",
                Filter::Bzip2 => "tar.bz2",
                Filter::Bzip3 => "tar.bz3",
                Filter::Xz => "tar.xz",
                Filter::Zstd => "tar.zst",
            }
            .into(),
            Format::Zip if self.facts.prefix > 0 => "ZIP (self-extracting)".into(),
            Format::Zip => "ZIP".into(),
            Format::SevenZip => "7z".into(),
            Format::Rar => match self.facts.format_name.as_deref() {
                Some(name) if name.contains('5') => "RAR5".into(),
                _ => "RAR".into(),
            },
        }
    }

    /// The heap memory the index holds, in bytes, its tree included once
    /// built.
    pub fn memory_bytes(&self) -> usize {
        self.store.memory() + self.tree.get().map_or(0, tree::Tree::memory)
    }

    /// The archive as a directory tree: implicit directories filled in,
    /// paths normalized, repeated names kept as versions and unsafe names
    /// flagged. The first call builds it, walking every entry once; after
    /// that, listing a directory costs time in that directory's size.
    pub fn tree(&self) -> TreeView<'_> {
        let tree = self.tree.get_or_init(|| {
            let names: Vec<String> = self
                .store
                .records
                .iter()
                .map(|record| self.text(self.store.name(record), Some(record)))
                .collect();
            tree::Tree::build(&self.store, &names)
        });
        TreeView {
            tree,
            store: &self.store,
        }
    }

    /// Read the contents of entry `id`.
    ///
    /// A ZIP member and a member of an uncompressed tar are read without
    /// reading the members before them. A member of a compressed tar is
    /// reached by decoding the stream from its start, and a 7z or RAR member
    /// may need the members before it in its solid block decoded first.
    /// A hard link reads the entry it links to.
    ///
    /// Fails with `InvalidRequest` for an entry that has no contents, such
    /// as a directory, with `PasswordRequired` for an encrypted member, and
    /// with `SourceChanged` when the archive changed since it was indexed.
    pub fn read(&self, id: EntryId) -> Result<MemberReader> {
        let (id, record) = self.contents_of(id)?;
        self.source.check()?;
        read::open(
            &self.source,
            self.format,
            self.frames.as_ref(),
            id.0,
            record,
        )
        .map_err(|error| {
            error.in_archive(&self.path).at_member(Path::new(
                &String::from_utf8_lossy(self.store.name(record)).into_owned(),
            ))
        })
    }

    /// What reading entry `id` costs, known before reading it, so that a
    /// GUI can warn before a slow preview. Fails like [`read`](Self::read)
    /// for an entry without contents.
    pub fn access(&self, id: EntryId) -> Result<Access> {
        let (id, record) = self.contents_of(id)?;
        if record.has(flag::DIRECT) {
            return Ok(Access::Direct);
        }
        Ok(match self.format {
            Format::Zip => Access::Decoded {
                packed: record.has(flag::PACKED).then_some(record.packed),
            },
            Format::Tar(Filter::None) => Access::Decoded { packed: None },
            Format::Tar(_) if self.frames.is_some() => {
                let table = self.frames.as_ref().expect("checked above");
                // A sparse member's data is stored packed after its
                // headers; its logical size bounds what it spans.
                let start = if record.has(flag::SPARSE) {
                    record.header
                } else {
                    record.data
                };
                let (frames, decoded) = table.span(start, record.size);
                Access::Framed {
                    frames: frames.len() as u32,
                    decoded,
                }
            }
            Format::Tar(_) => Access::AfterOthers {
                before: record.header,
                exact: true,
            },
            Format::SevenZip | Format::Rar => {
                let before = self.before.get_or_init(|| {
                    let mut sum = 0u64;
                    self.store
                        .records
                        .iter()
                        .map(|record| {
                            let at = sum;
                            if record.kind == kind::FILE {
                                sum = sum.saturating_add(record.size);
                            }
                            at
                        })
                        .collect()
                });
                Access::AfterOthers {
                    before: before[id.0 as usize],
                    exact: false,
                }
            }
        })
    }

    /// The first `limit` bytes of entry `id`, or all of it when it is
    /// shorter: for thumbnails and sniffing a file's type. For a member
    /// stored as it is, this costs one positioned read of the archive.
    pub fn preview(&self, id: EntryId, limit: usize) -> Result<Vec<u8>> {
        let mut reader = self.read(id)?;
        let mut out = vec![0; limit.min(usize::try_from(reader.size()).unwrap_or(usize::MAX))];
        let mut done = 0;
        while done < out.len() {
            match std::io::Read::read(&mut reader, &mut out[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::from(error).in_archive(&self.path)),
            }
        }
        out.truncate(done);
        Ok(out)
    }

    /// Copy entry `id` into a new directory in `area`, for "open with",
    /// and return its path. The file keeps the member's own name, and its
    /// modification time where the archive stores one. The copy is
    /// removed when the returned [`TempMember`] is dropped, and if this
    /// fails or is cancelled. Copies left by a process that crashed are
    /// removed when the next process starts using the same area.
    pub fn extract_to_temp(&self, id: EntryId, area: &TempArea) -> Result<TempMember> {
        self.copy_to_temp(id, area, None).map(|(member, _)| member)
    }

    /// Copy entry `id` into `area`, counting what it writes against
    /// `budget` when given. Returns the copy and its size.
    fn copy_to_temp(
        &self,
        id: EntryId,
        area: &TempArea,
        budget: Option<&nested::Budget>,
    ) -> Result<(TempMember, u64)> {
        use std::os::unix::fs::OpenOptionsExt;
        let record = self
            .store
            .records
            .get(id.0 as usize)
            .ok_or_else(|| Error::invalid_request(format!("there is no entry {}", id.0)))?;
        let name = temp::file_name(&self.text(self.store.name(record), Some(record)));
        let mut reader = self.read(id)?;
        let session = area.session()?;
        let dir = session.slot()?;
        let copied = (|| -> Result<(PathBuf, u64)> {
            let path = dir.join(&name);
            let file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            let mut out = nested::Counted::new(&file, budget);
            let size = crate::copy(&mut reader, &mut out).map_err(|error| {
                Error::from(error)
                    .in_archive(&self.path)
                    .at_member(Path::new(&name))
            })?;
            out.keep();
            if let Some((seconds, nanos)) = record.time(Time::Modified) {
                let when = if seconds >= 0 {
                    std::time::UNIX_EPOCH + std::time::Duration::new(seconds as u64, nanos)
                } else {
                    std::time::UNIX_EPOCH - std::time::Duration::from_secs(seconds.unsigned_abs())
                        + std::time::Duration::from_nanos(u64::from(nanos))
                };
                let _ = file.set_modified(when);
            }
            Ok((path, size))
        })();
        match copied {
            Ok((path, size)) => Ok((TempMember::new(path, dir, session), size)),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(error)
            }
        }
    }

    /// The entry whose contents `id` has: itself, or for a hard link the
    /// entry it links to.
    fn contents_of(&self, id: EntryId) -> Result<(EntryId, &Record)> {
        let record = self
            .store
            .records
            .get(id.0 as usize)
            .ok_or_else(|| Error::invalid_request(format!("there is no entry {}", id.0)))?;
        match record.kind {
            kind::FILE => Ok((id, record)),
            kind::HARDLINK => {
                let target = self.store.link(record).unwrap_or_default();
                let target = target.strip_prefix(b"./").unwrap_or(target);
                (0..id.0)
                    .rev()
                    .map(EntryId)
                    .find(|earlier| {
                        let name = self.store.name(&self.store.records[earlier.0 as usize]);
                        name.strip_prefix(b"./").unwrap_or(name) == target
                    })
                    .ok_or_else(|| Error::corrupt("a hard link's target is not an earlier entry"))
                    .and_then(|earlier| self.contents_of(earlier))
            }
            _ => Err(Error::invalid_request("only files have contents to read")),
        }
    }

    /// The encoding of the archive's names: xc's guess, or the caller's
    /// choice.
    pub fn name_encoding(&self) -> NameEncoding {
        match self.chosen {
            Some(encoding) => NameEncoding {
                encoding,
                confidence: 1.0,
                overridden: true,
            },
            None => self.guessed,
        }
    }

    /// Decode names that are not marked UTF-8 with `encoding`, or with
    /// xc's guess again when None. Names, link targets and comments are
    /// decoded again from the bytes the index keeps; the archive is not
    /// read. A tree from [`tree`](Self::tree) is rebuilt on next use.
    pub fn set_name_encoding(&mut self, encoding: Option<Encoding>) {
        if self.chosen != encoding {
            self.chosen = encoding;
            self.tree = OnceLock::new();
        }
    }

    /// Bytes from the archive as text. A ZIP entry with the UTF-8 flag, and
    /// any 7z or RAR name, is UTF-8. Otherwise the caller's encoding
    /// applies, or else UTF-8 when the bytes are valid UTF-8, or else the
    /// guess.
    fn text(&self, bytes: &[u8], record: Option<&Record>) -> String {
        if record.is_some_and(|record| record.has(flag::UTF8)) {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        if let Some(chosen) = self.chosen {
            return chosen.decode(bytes);
        }
        match std::str::from_utf8(bytes) {
            Ok(text) => text.to_owned(),
            Err(_) => self.guessed.encoding.decode(bytes),
        }
    }

    fn entry_info(&self, id: EntryId, record: &Record) -> EntryInfo {
        let raw_name = self.store.name(record).to_vec();
        let time = |which| {
            record.time(which).map(|(seconds, nanoseconds)| Timestamp {
                seconds,
                nanoseconds,
            })
        };
        let owner = |id| {
            self.store
                .owner(id)
                .map(|name| String::from_utf8_lossy(name).into_owned())
        };
        EntryInfo {
            id,
            name: self.text(&raw_name, Some(record)),
            raw_name,
            kind: match record.kind {
                kind::FILE => EntryKind::File,
                kind::DIRECTORY => EntryKind::Directory,
                kind::SYMLINK => EntryKind::Symlink,
                kind::HARDLINK => EntryKind::Hardlink,
                _ => EntryKind::Other,
            },
            size: record.size,
            packed_size: record.has(flag::PACKED).then_some(record.packed),
            method: (record.method != store::NO_METHOD).then(|| Method::from_zip(record.method)),
            crc32: record.has(flag::CRC).then_some(record.crc),
            encrypted: record.has(flag::ENCRYPTED),
            mode: record.has(flag::MODE).then_some(record.mode),
            uid: record.has(flag::UID).then_some(record.uid),
            gid: record.has(flag::GID).then_some(record.gid),
            user: owner(record.user),
            group: owner(record.group),
            modified: time(Time::Modified),
            accessed: time(Time::Accessed),
            changed: time(Time::Changed),
            created: time(Time::Created),
            link_target: self
                .store
                .link(record)
                .map(|target| self.text(target, Some(record))),
            sparse: record.has(flag::SPARSE),
            comment: self
                .store
                .comments
                .get(&id.0)
                .map(|comment| self.text(comment, Some(record))),
        }
    }
}

impl Engine {
    /// Index the archive at `path` on a new thread, the way
    /// [`Engine::start`] runs a job: watch its events, cancel it, and
    /// wait for the index.
    pub fn open(&self, path: impl Into<PathBuf>, options: OpenOptions) -> Result<Opening> {
        let path = path.into();
        let token = CancelToken::new();
        let (sender, events) = progress::channel();
        let job_token = token.clone();
        let thread = thread::Builder::new()
            .name("xc-open".into())
            .spawn(move || {
                let options = options.progress(Progress::new(Arc::new(sender)));
                cancel::scope(&job_token, || ArchiveIndex::open_with(&path, &options))
            })
            .context("starting an index thread")?;
        Ok(Opening {
            events,
            token,
            thread,
        })
    }
}

/// An index being built on its own thread; see [`Engine::open`].
pub struct Opening {
    events: progress::Receiver,
    token: CancelToken,
    thread: thread::JoinHandle<Result<ArchiveIndex>>,
}

impl std::fmt::Debug for Opening {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opening")
            .field("finished", &self.is_finished())
            .finish_non_exhaustive()
    }
}

impl Opening {
    /// Its events: `Totals`, the `Scanning` phase, bytes read and
    /// `Finished`.
    pub fn events(&self) -> &progress::Receiver {
        &self.events
    }

    /// Stop building the index. It stops within 250 ms, and
    /// [`wait`](Self::wait) then fails with `Cancelled`.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// A token that cancels it, for another thread.
    pub fn cancel_token(&self) -> CancelToken {
        self.token.clone()
    }

    /// Whether it has ended.
    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Wait for the index.
    pub fn wait(self) -> Result<ArchiveIndex> {
        self.thread
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("the index thread panicked").into()))
    }
}

#[cfg(test)]
mod tests {
    use super::source::recording::Recording;
    use super::*;
    use crate::archive::Format;
    use crate::codec::Filter;
    use std::io::Read;

    /// An archive in `format` of 40 files with different contents.
    fn archive(format: Format) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let mut roots = Vec::new();
        for n in 0..40 {
            let name = format!("file{n:02}");
            let contents: Vec<u8> = (0..5000 + n * 100).map(|i| (i * 7 + n) as u8).collect();
            std::fs::write(dir.path().join(&name), contents).unwrap();
            roots.push((dir.path().join(&name), PathBuf::from(name)));
        }
        let out = dir.path().join("out");
        format
            .create(
                crate::Sink::File(&out),
                None,
                roots,
                false,
                &Progress::default(),
            )
            .unwrap();
        std::fs::read(out).unwrap()
    }

    /// Reading member 35 touches only bytes at or after its own header:
    /// none of the members before it.
    #[test]
    fn reading_a_member_reads_nothing_before_it() {
        for format in [Format::Zip, Format::Tar(Filter::None)] {
            let recording = Recording::new(archive(format));
            let source: Arc<dyn Source> = recording.clone();
            let (found, store, _) = scan::build(&source, &Progress::default()).unwrap();
            assert_eq!(found, format);
            recording.take();
            let id = 35;
            let record = store.records[id];
            let mut contents = Vec::new();
            read::open(&source, format, None, id as u32, &record)
                .unwrap()
                .read_to_end(&mut contents)
                .unwrap();
            assert_eq!(contents.len(), 5000 + 35 * 100);
            assert_eq!(contents[1], (7 + 35) as u8);
            let reads = recording.take();
            let start = if format == Format::Zip {
                record.header
            } else {
                record.data
            };
            assert!(
                reads.iter().all(|&(offset, _)| offset >= start),
                "{format:?}: reads {reads:?} start before {start}"
            );
            // One run of reads, each where the last stopped.
            assert!(
                reads
                    .windows(2)
                    .all(|pair| pair[1].0 == pair[0].0 + pair[0].1 as u64),
                "{format:?}: reads {reads:?} are not one contiguous run"
            );
        }
    }

    /// Previewing 64 KiB of a stored member, and seeking in it, reads
    /// one contiguous run where the member is and nothing else.
    #[test]
    fn previewing_a_stored_member_is_one_positioned_run() {
        let dir = tempfile::tempdir().unwrap();
        let big: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.path().join("before"), b"before").unwrap();
        std::fs::write(dir.path().join("big"), &big).unwrap();
        for format in [Format::Zip, Format::Tar(Filter::None)] {
            let out = dir.path().join(if format == Format::Zip {
                "out.zip"
            } else {
                "out.tar"
            });
            let roots = ["before", "big"].map(|name| (dir.path().join(name), PathBuf::from(name)));
            format
                .create(
                    crate::Sink::File(&out),
                    (format == Format::Zip).then_some(0),
                    roots.to_vec(),
                    false,
                    &Progress::default(),
                )
                .unwrap();
            let recording = Recording::new(std::fs::read(&out).unwrap());
            let source: Arc<dyn Source> = recording.clone();
            let (format, store, facts) = scan::build(&source, &Progress::default()).unwrap();
            let guessed = guess_encoding(&store);
            let index = ArchiveIndex {
                path: out.clone(),
                format,
                frames: None,
                source,
                store,
                facts,
                cached: false,
                tree: OnceLock::new(),
                before: OnceLock::new(),
                guessed,
                chosen: None,
                nesting: nested::Nesting::outermost(&OpenOptions::default()),
                _spool: None,
            };
            let id = index
                .entries()
                .find(|entry| entry.name == "big")
                .unwrap()
                .id;
            assert_eq!(index.access(id).unwrap(), Access::Direct, "{format:?}");
            recording.take();

            let preview = index.preview(id, 64 * 1024).unwrap();
            assert_eq!(preview, big[..64 * 1024]);
            let reads = recording.take();
            let record = &index.store.records[id.0 as usize];
            let start = if format == Format::Zip {
                record.header
            } else {
                record.data
            };
            assert_eq!(reads[0].0, start, "{format:?}: {reads:?}");
            assert!(reads.len() <= 3, "{format:?}: {reads:?}");
            assert!(
                reads
                    .windows(2)
                    .all(|pair| pair[1].0 == pair[0].0 + pair[0].1 as u64),
                "{format:?}: reads {reads:?} are not one contiguous run"
            );
            let total: usize = reads.iter().map(|&(_, n)| n).sum();
            assert!(total <= 64 * 1024 + 512, "{format:?}: read {total}");

            // A seek is one positioned read where it lands.
            let mut reader = index.read(id).unwrap();
            assert!(reader.is_direct());
            recording.take();
            use std::io::{Seek, SeekFrom};
            reader.seek(SeekFrom::Start(900_000)).unwrap();
            let mut four = [0; 4];
            reader.read_exact(&mut four).unwrap();
            assert_eq!(four, big[900_000..900_004]);
            let reads = recording.take();
            assert_eq!(reads.len(), 1, "{format:?}: {reads:?}");
        }
    }

    /// A `.tar.zst` that xc writes has a seek table, so a member is read
    /// by decoding only the frames that hold it, and opening it decodes
    /// only frames that hold headers.
    #[test]
    fn a_seekable_tar_zst_reads_a_member_from_its_own_frames() {
        use std::io::{Seek, SeekFrom};
        let dir = tempfile::tempdir().unwrap();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut contents = Vec::new();
        let mut roots = Vec::new();
        for name in ["first", "second"] {
            // 9 MiB of text from a small vocabulary: compressible, but not
            // to nothing.
            let mut data = Vec::with_capacity(9 << 20);
            while data.len() < 9 << 20 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                data.extend_from_slice(format!("{} ", state % 5000).as_bytes());
            }
            data.truncate(9 << 20);
            std::fs::write(dir.path().join(name), &data).unwrap();
            roots.push((dir.path().join(name), PathBuf::from(name)));
            contents.push(data);
        }
        let out = dir.path().join("out.tar.zst");
        crate::codec::seekable::TEST_FRAME_SIZE.with(|size| size.set(Some(4 << 20)));
        Format::Tar(Filter::Zstd)
            .create(
                crate::Sink::File(&out),
                None,
                roots,
                false,
                &Progress::default(),
            )
            .unwrap();
        let bytes = std::fs::read(&out).unwrap();
        // Plain zstd reads it as one stream.
        let plain = zstd::decode_all(&bytes[..]).unwrap();

        let recording = Recording::new(bytes);
        let source: Arc<dyn Source> = recording.clone();
        let index = ArchiveIndex::scan(out.clone(), source, &Progress::default()).unwrap();
        let table = index.frames.clone().expect("a seek table");
        assert_eq!(table.frames(), 5, "18 MiB and headers in 4 MiB frames");
        assert_eq!(table.decoded_len(), plain.len() as u64);
        let info = index.info();
        assert_eq!(info.frames, Some(5));
        assert_eq!(info.solid, Some(false));
        // Headers are at 0, 9 MiB and 18 MiB, in frames 0, 2 and 4: the
        // scan read nothing of frames 1 and 3.
        let reads = recording.take();
        for frame in [1u64, 3] {
            let from = table.compressed_at(frame * (4 << 20));
            let to = table.compressed_at((frame + 1) * (4 << 20));
            assert!(
                reads
                    .iter()
                    .all(|&(offset, n)| offset + n as u64 <= from || offset >= to),
                "the scan read frame {frame} ({from}..{to}): {reads:?}"
            );
        }

        let second = index
            .entries()
            .find(|entry| entry.name == "second")
            .unwrap()
            .id;
        let record = index.store.records[second.0 as usize];
        let Access::Framed { frames, decoded } = index.access(second).unwrap() else {
            panic!("{:?}", index.access(second));
        };
        assert_eq!(frames, 3);
        // Frames 2 to 4; the last is short.
        assert_eq!(decoded, table.decoded_len() - (8 << 20));

        recording.take();
        let before = table.decodes();
        let mut reader = index.read(second).unwrap();
        assert!(reader.seeks_anywhere() && !reader.is_direct());
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(all, contents[1]);
        assert_eq!(table.decodes() - before, 3);
        let (first_frame, _) = table.span(record.data, record.size);
        let start = table.compressed_at(record.data);
        assert_eq!(first_frame.start, 2);
        let reads = recording.take();
        assert!(
            reads.iter().all(|&(offset, _)| offset >= start),
            "reads {reads:?} start before frame 2 at {start}"
        );

        // Back to the start, then the last bytes: one frame each.
        let before = table.decodes();
        let mut eight = [0u8; 8];
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut eight).unwrap();
        assert_eq!(eight, contents[1][..8]);
        reader.seek(SeekFrom::End(-8)).unwrap();
        reader.read_exact(&mut eight).unwrap();
        assert_eq!(eight, contents[1][(9 << 20) - 8..]);
        assert_eq!(table.decodes() - before, 2);

        // The whole member through the CRC-checked path, from the start.
        let mut again = index.read(second).unwrap();
        let mut whole = Vec::new();
        again.read_to_end(&mut whole).unwrap();
        assert_eq!(whole.len(), 9 << 20);
    }
}
