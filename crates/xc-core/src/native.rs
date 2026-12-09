//! Thin libarchive adapter for ZIP, 7z, and RAR. Disk extraction stays in Rust.
use crate::browse::Source;
use crate::entry::{Entry, Kind, Source as InputSource};
use crate::error::{Context, Result, fail, require};
use crate::progress::Progress;
use crate::{Error, ErrorKind};
use filetime::FileTime;
use libc::{c_char, c_int, c_long, c_uint, c_void, mode_t, time_t};
use std::ffi::{CStr, CString, OsStr};
#[cfg(feature = "rar-create")]
use std::fs;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
#[cfg(feature = "rar-create")]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(feature = "rar-create")]
use std::process::{Command, Stdio};
use std::ptr::{self, NonNull};
#[cfg(feature = "rar-create")]
use std::time::Duration;

pub use crate::archive::Container as Format;

#[repr(C)]
struct Archive {
    _opaque: [u8; 0],
}
#[repr(C)]
struct ArchiveEntry {
    _opaque: [u8; 0],
}

type SimpleCb = unsafe extern "C" fn(*mut Archive, *mut c_void) -> c_int;
type WriteCb = unsafe extern "C" fn(*mut Archive, *mut c_void, *const c_void, usize) -> isize;
type ReadCb = unsafe extern "C" fn(*mut Archive, *mut c_void, *mut *const c_void) -> isize;
type SkipCb = unsafe extern "C" fn(*mut Archive, *mut c_void, i64) -> i64;
type SeekCb = unsafe extern "C" fn(*mut Archive, *mut c_void, i64, c_int) -> i64;

#[link(name = "archive")]
unsafe extern "C" {
    fn archive_error_string(a: *mut Archive) -> *const c_char;
    fn archive_errno(a: *mut Archive) -> c_int;
    fn archive_read_new() -> *mut Archive;
    fn archive_read_free(a: *mut Archive) -> c_int;
    fn archive_read_close(a: *mut Archive) -> c_int;
    fn archive_read_support_format_zip(a: *mut Archive) -> c_int;
    fn archive_read_support_format_7zip(a: *mut Archive) -> c_int;
    fn archive_read_support_format_rar(a: *mut Archive) -> c_int;
    fn archive_read_support_format_rar5(a: *mut Archive) -> c_int;
    fn archive_read_open_fd(a: *mut Archive, fd: c_int, block_size: usize) -> c_int;
    fn archive_read_next_header(a: *mut Archive, e: *mut *mut ArchiveEntry) -> c_int;
    fn archive_read_data(a: *mut Archive, buffer: *mut c_void, len: usize) -> isize;
    fn archive_write_new() -> *mut Archive;
    fn archive_write_free(a: *mut Archive) -> c_int;
    fn archive_write_fail(a: *mut Archive) -> c_int;
    fn archive_write_close(a: *mut Archive) -> c_int;
    fn archive_write_set_format_zip(a: *mut Archive) -> c_int;
    fn archive_write_set_format_7zip(a: *mut Archive) -> c_int;
    fn archive_write_set_format_option(
        a: *mut Archive,
        module: *const c_char,
        key: *const c_char,
        value: *const c_char,
    ) -> c_int;
    fn archive_write_set_bytes_per_block(a: *mut Archive, size: c_int) -> c_int;
    fn archive_write_open2(
        a: *mut Archive,
        client: *mut c_void,
        open: Option<SimpleCb>,
        write: WriteCb,
        close: Option<SimpleCb>,
        free: Option<SimpleCb>,
    ) -> c_int;
    fn archive_write_header(a: *mut Archive, e: *mut ArchiveEntry) -> c_int;
    fn archive_write_data(a: *mut Archive, buffer: *const c_void, len: usize) -> isize;
    fn archive_write_finish_entry(a: *mut Archive) -> c_int;

    fn archive_entry_new() -> *mut ArchiveEntry;
    fn archive_entry_free(e: *mut ArchiveEntry);
    fn archive_entry_pathname(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_pathname_utf8(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_symlink(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_symlink_utf8(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_hardlink(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_hardlink_utf8(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_filetype(e: *mut ArchiveEntry) -> mode_t;
    fn archive_entry_perm(e: *mut ArchiveEntry) -> mode_t;
    fn archive_entry_is_encrypted(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_size(e: *mut ArchiveEntry) -> i64;
    fn archive_entry_mtime_is_set(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_mtime(e: *mut ArchiveEntry) -> time_t;
    fn archive_entry_mtime_nsec(e: *mut ArchiveEntry) -> c_long;
    fn archive_entry_set_pathname(e: *mut ArchiveEntry, path: *const c_char);
    fn archive_entry_set_pathname_utf8(e: *mut ArchiveEntry, path: *const c_char);
    fn archive_entry_set_symlink(e: *mut ArchiveEntry, path: *const c_char);
    fn archive_entry_set_symlink_utf8(e: *mut ArchiveEntry, path: *const c_char);
    fn archive_entry_set_filetype(e: *mut ArchiveEntry, kind: c_uint);
    fn archive_entry_set_perm(e: *mut ArchiveEntry, mode: mode_t);
    fn archive_entry_set_size(e: *mut ArchiveEntry, size: i64);
    fn archive_entry_set_uid(e: *mut ArchiveEntry, id: i64);
    fn archive_entry_set_gid(e: *mut ArchiveEntry, id: i64);
    fn archive_entry_set_mtime(e: *mut ArchiveEntry, seconds: time_t, nanoseconds: c_long);
    fn archive_read_support_format_zip_seekable(a: *mut Archive) -> c_int;
    fn archive_read_set_callback_data(a: *mut Archive, data: *mut c_void) -> c_int;
    fn archive_read_set_read_callback(a: *mut Archive, callback: ReadCb) -> c_int;
    fn archive_read_set_skip_callback(a: *mut Archive, callback: SkipCb) -> c_int;
    fn archive_read_set_seek_callback(a: *mut Archive, callback: SeekCb) -> c_int;
    fn archive_read_open1(a: *mut Archive) -> c_int;
    fn archive_format_name(a: *mut Archive) -> *const c_char;
    fn archive_entry_uid(e: *mut ArchiveEntry) -> i64;
    fn archive_entry_gid(e: *mut ArchiveEntry) -> i64;
    fn archive_entry_uname_utf8(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_gname_utf8(e: *mut ArchiveEntry) -> *const c_char;
    fn archive_entry_atime_is_set(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_atime(e: *mut ArchiveEntry) -> time_t;
    fn archive_entry_atime_nsec(e: *mut ArchiveEntry) -> c_long;
    fn archive_entry_ctime_is_set(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_ctime(e: *mut ArchiveEntry) -> time_t;
    fn archive_entry_ctime_nsec(e: *mut ArchiveEntry) -> c_long;
    fn archive_entry_birthtime_is_set(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_birthtime(e: *mut ArchiveEntry) -> time_t;
    fn archive_entry_birthtime_nsec(e: *mut ArchiveEntry) -> c_long;
    fn archive_entry_size_is_set(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_is_data_encrypted(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_is_metadata_encrypted(e: *mut ArchiveEntry) -> c_int;
    fn archive_entry_sparse_count(e: *mut ArchiveEntry) -> c_int;
}

// Thread safety: libarchive handles are not thread-safe, so each job owns
// its own `struct archive` and never shares it. The raw pointers inside
// these wrappers make them neither `Send` nor `Sync`, so the compiler keeps
// a handle on the thread that created it. Character conversion uses a
// per-thread locale (`Utf8Locale`), never the process locale.
struct Reader(NonNull<Archive>);
struct Writer(NonNull<Archive>);
struct OwnedEntry(NonNull<ArchiveEntry>);

// Libarchive performs character conversion with the calling thread's C locale.
// Rust's Unix paths are bytes, and the process C locale can remain ASCII even
// when the shell is using UTF-8. Do not change the locale of other threads.
struct Utf8Locale {
    selected: libc::locale_t,
    previous: libc::locale_t,
    // The LC_ALL value for the rar helper.
    #[cfg_attr(not(feature = "rar-create"), allow(dead_code))]
    name: &'static str,
}

impl Utf8Locale {
    fn select() -> Result<Self> {
        for name in [c"C.UTF-8", c"en_US.UTF-8", c"UTF-8"] {
            // SAFETY: name is a static C string. The locale stays live until drop.
            let selected =
                unsafe { libc::newlocale(libc::LC_CTYPE_MASK, name.as_ptr(), ptr::null_mut()) };
            if !selected.is_null() {
                let previous = unsafe { libc::uselocale(selected) };
                if !previous.is_null() {
                    return Ok(Self {
                        selected,
                        previous,
                        name: name.to_str()?,
                    });
                }
                unsafe { libc::freelocale(selected) };
            }
        }
        fail!(
            ErrorKind::HelperMissing {
                helper: "UTF-8 locale"
            },
            "ZIP, 7z and RAR require an installed UTF-8 locale"
        )
    }
}

impl Drop for Utf8Locale {
    fn drop(&mut self) {
        // SAFETY: Restore the previous thread-local locale before freeing our locale.
        unsafe {
            libc::uselocale(self.previous);
            libc::freelocale(self.selected);
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: Each wrapper owns one live libarchive handle.
        unsafe {
            archive_read_free(self.0.as_ptr());
        }
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        // SAFETY: Prevent implicit finalization on error, then free the owned handle.
        unsafe {
            archive_write_fail(self.0.as_ptr());
            archive_write_free(self.0.as_ptr());
        }
    }
}
impl Drop for OwnedEntry {
    fn drop(&mut self) {
        // SAFETY: The entry was created by archive_entry_new and is not retained by the writer.
        unsafe {
            archive_entry_free(self.0.as_ptr());
        }
    }
}

fn message(a: NonNull<Archive>) -> String {
    // SAFETY: Borrow the error string from a live handle and copy it immediately.
    unsafe {
        let ptr = archive_error_string(a.as_ptr());
        if ptr.is_null() {
            "libarchive error".into()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

fn failure(a: NonNull<Archive>) -> io::Error {
    io::Error::other(message(a))
}

/// Error numbers with which libarchive reports a failed read of the file
/// itself. It reports problems with the archive's contents with its own
/// codes, which vary between builds.
const IO_ERRNOS: [c_int; 13] = [
    libc::EIO,
    libc::EINTR,
    libc::ENOSPC,
    libc::EDQUOT,
    libc::EACCES,
    libc::EPERM,
    libc::ENOENT,
    libc::EISDIR,
    libc::EBADF,
    libc::ENXIO,
    libc::ENODEV,
    libc::ESTALE,
    libc::ENOMEM,
];

/// A failure while reading an archive: an I/O error when libarchive's read
/// of the file failed, otherwise a problem with the archive's contents.
fn read_failure(a: NonNull<Archive>) -> io::Error {
    let message = message(a);
    // SAFETY: Reads the error number of a live handle.
    let errno = unsafe { archive_errno(a.as_ptr()) };
    let kind = if IO_ERRNOS.contains(&errno) {
        io::Error::from_raw_os_error(errno).kind()
    } else if message.starts_with("Truncated") {
        io::ErrorKind::UnexpectedEof
    } else {
        io::ErrorKind::InvalidData
    };
    io::Error::new(kind, message)
}

fn status(a: NonNull<Archive>, code: c_int) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(failure(a)) }
}

fn read_status(a: NonNull<Archive>, code: c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(read_failure(a))
    }
}

unsafe fn path(ptr: *const c_char) -> Option<PathBuf> {
    // SAFETY: The caller must provide a null pointer or a valid NUL-terminated string.
    (!ptr.is_null())
        .then(|| unsafe { PathBuf::from(OsStr::from_bytes(CStr::from_ptr(ptr).to_bytes())) })
}

/// The current entry's data, from a source reader.
struct SourceData<'r, 'a>(&'r mut SourceReader<'a>);

impl Read for SourceData<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let a = self.0.reader.0;
        // SAFETY: The reader is borrowed for this entry and buf is writable for its stated size.
        let n = unsafe { archive_read_data(a.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(self
                .0
                .client
                .error
                .take()
                .unwrap_or_else(|| read_failure(a)))
        } else {
            Ok(n as usize)
        }
    }
}

struct EntryData<'a>(&'a mut Reader);
impl Read for EntryData<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: The reader is borrowed for this entry and buf is writable for its stated size.
        let n = unsafe { archive_read_data(self.0.0.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(read_failure(self.0.0))
        } else {
            Ok(n as usize)
        }
    }
}

/// One entry's metadata, as libarchive reports it, for the archive index.
pub(crate) struct Scanned<'a> {
    pub name: &'a [u8],
    pub kind: Kind,
    pub size: Option<u64>,
    pub mode: u32,
    /// Owner ids. libarchive cannot tell a stored zero from none, so they
    /// are only given with an owner name or when not zero.
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub user: Option<&'a [u8]>,
    pub group: Option<&'a [u8]>,
    /// Modified, accessed, changed and created.
    pub times: [Option<(i64, u32)>; 4],
    pub encrypted: bool,
    pub encrypted_metadata: bool,
    pub sparse: bool,
}

/// What libarchive says about the whole archive.
pub(crate) struct ScanFacts {
    /// libarchive's name for the format, such as "RAR5".
    pub format_name: Option<String>,
}

/// What libarchive's callbacks read from: a browse source, through
/// positioned reads, so that readers never share a file offset.
struct Client<'a> {
    source: &'a dyn Source,
    position: u64,
    buffer: Vec<u8>,
    /// Why a callback failed: libarchive only learns that it did.
    error: Option<io::Error>,
}

unsafe extern "C" fn read_source(
    _: *mut Archive,
    client: *mut c_void,
    buffer: *mut *const c_void,
) -> isize {
    // SAFETY: client is the Client this reader was opened with, alive
    // until the reader is freed.
    let client = unsafe { &mut *client.cast::<Client<'_>>() };
    if let Err(error) = crate::check_interrupt() {
        client.error = Some(error);
        return -1;
    }
    match client.source.read_at(&mut client.buffer, client.position) {
        Ok(n) => {
            client.position += n as u64;
            // SAFETY: libarchive gave a valid out pointer.
            unsafe { *buffer = client.buffer.as_ptr().cast() };
            n as isize
        }
        Err(error) => {
            client.error = Some(error);
            -1
        }
    }
}

unsafe extern "C" fn skip_source(_: *mut Archive, client: *mut c_void, request: i64) -> i64 {
    // SAFETY: as in read_source.
    let client = unsafe { &mut *client.cast::<Client<'_>>() };
    let room = client.source.len().saturating_sub(client.position);
    let skipped = (request.max(0) as u64).min(room);
    client.position += skipped;
    skipped as i64
}

unsafe extern "C" fn seek_source(
    _: *mut Archive,
    client: *mut c_void,
    offset: i64,
    whence: c_int,
) -> i64 {
    // SAFETY: as in read_source.
    let client = unsafe { &mut *client.cast::<Client<'_>>() };
    let base = match whence {
        libc::SEEK_SET => 0,
        libc::SEEK_CUR => client.position as i64,
        libc::SEEK_END => client.source.len() as i64,
        _ => return -30,
    };
    match base.checked_add(offset) {
        Some(position) if position >= 0 => {
            client.position = position as u64;
            position
        }
        _ => -30, // ARCHIVE_FATAL
    }
}

/// A libarchive reader over a browse source. The reader is freed before
/// the client it reads through.
struct SourceReader<'a> {
    reader: Reader,
    client: Box<Client<'a>>,
}

impl SourceReader<'_> {
    /// The error behind a failed libarchive call: a callback's own, such as
    /// a cancellation, before libarchive's message.
    fn failure(&mut self, code: c_int) -> Result<()> {
        if code == 0 {
            return Ok(());
        }
        if let Some(error) = self.client.error.take() {
            return Err(error.into());
        }
        read_status(self.reader.0, code).map_err(Into::into)
    }
}

fn open_source(
    source: &dyn Source,
    format: Format,
    seekable_zip: bool,
) -> Result<SourceReader<'_>> {
    // SAFETY: The handle is checked for null, then uniquely owned by the wrapper.
    let reader =
        Reader(NonNull::new(unsafe { archive_read_new() }).context("allocating archive reader")?);
    let mut client = Box::new(Client {
        source,
        position: 0,
        buffer: vec![0; 64 * 1024],
        error: None,
    });
    let a = reader.0;
    // SAFETY: Configuration precedes opening. The client is boxed, so its
    // address is stable, and SourceReader frees the reader before it.
    unsafe {
        match format {
            Format::Zip if seekable_zip => {
                status(a, archive_read_support_format_zip_seekable(a.as_ptr()))?
            }
            Format::Zip => status(a, archive_read_support_format_zip(a.as_ptr()))?,
            Format::SevenZip => status(a, archive_read_support_format_7zip(a.as_ptr()))?,
            Format::Rar => {
                status(a, archive_read_support_format_rar(a.as_ptr()))?;
                status(a, archive_read_support_format_rar5(a.as_ptr()))?;
            }
        }
        let data: *mut Client<'_> = &mut *client;
        status(a, archive_read_set_callback_data(a.as_ptr(), data.cast()))?;
        status(a, archive_read_set_read_callback(a.as_ptr(), read_source))?;
        status(a, archive_read_set_skip_callback(a.as_ptr(), skip_source))?;
        status(a, archive_read_set_seek_callback(a.as_ptr(), seek_source))?;
    }
    let mut opened = SourceReader { reader, client };
    // SAFETY: A configured handle.
    let code = unsafe { archive_read_open1(a.as_ptr()) };
    opened.failure(code)?;
    Ok(opened)
}

/// # Safety
/// `ptr` is null or a valid NUL-terminated string that outlives the result.
unsafe fn bytes<'a>(ptr: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: as the caller promises.
    (!ptr.is_null()).then(|| unsafe { CStr::from_ptr(ptr).to_bytes() })
}

/// List the entries of `file` without reading their data, so that
/// libarchive can skip over it, solid blocks included.
pub(crate) fn scan(
    source: &dyn Source,
    format: Format,
    mut visit: impl FnMut(Scanned<'_>, u64) -> Result<()>,
) -> Result<ScanFacts> {
    let _locale = Utf8Locale::select()?;
    let mut reader = open_source(source, format, false)?;
    let a = reader.reader.0;
    let mut format_name = None;
    loop {
        crate::check_interrupt()?;
        let mut raw = ptr::null_mut();
        // SAFETY: libarchive owns this entry pointer until the next
        // header; every field is copied or used before then.
        unsafe {
            let result = archive_read_next_header(a.as_ptr(), &mut raw);
            if result == 1 {
                break;
            }
            reader.failure(result)?;
            if format_name.is_none() {
                format_name = bytes(archive_format_name(a.as_ptr()))
                    .map(|name| String::from_utf8_lossy(name).into_owned());
            }
            let name = bytes(archive_entry_pathname_utf8(raw))
                .or_else(|| bytes(archive_entry_pathname(raw)))
                .ok_or_else(|| Error::corrupt("missing archive member name"))?;
            let kind = if let Some(target) =
                path(archive_entry_hardlink_utf8(raw)).or_else(|| path(archive_entry_hardlink(raw)))
            {
                Kind::Hardlink(target)
            } else {
                match archive_entry_filetype(raw) {
                    libc::S_IFREG => Kind::File,
                    libc::S_IFDIR => Kind::Directory,
                    libc::S_IFLNK => Kind::Symlink(
                        path(archive_entry_symlink_utf8(raw))
                            .or_else(|| path(archive_entry_symlink(raw)))
                            .unwrap_or_default(),
                    ),
                    _ => Kind::Unsupported,
                }
            };
            let time = |set: c_int, seconds: time_t, nanos: c_long| -> Option<(i64, u32)> {
                (set != 0).then_some((seconds as _, nanos as u32))
            };
            let user = bytes(archive_entry_uname_utf8(raw)).filter(|name| !name.is_empty());
            let group = bytes(archive_entry_gname_utf8(raw)).filter(|name| !name.is_empty());
            let id = |id: i64, named: bool| u32::try_from(id).ok().filter(|&id| id != 0 || named);
            visit(
                Scanned {
                    name,
                    kind,
                    size: (archive_entry_size_is_set(raw) != 0)
                        .then(|| u64::try_from(archive_entry_size(raw)).unwrap_or(0)),
                    mode: archive_entry_perm(raw) as u32,
                    uid: id(archive_entry_uid(raw), user.is_some()),
                    gid: id(archive_entry_gid(raw), group.is_some()),
                    user,
                    group,
                    times: [
                        time(
                            archive_entry_mtime_is_set(raw),
                            archive_entry_mtime(raw),
                            archive_entry_mtime_nsec(raw),
                        ),
                        time(
                            archive_entry_atime_is_set(raw),
                            archive_entry_atime(raw),
                            archive_entry_atime_nsec(raw),
                        ),
                        time(
                            archive_entry_ctime_is_set(raw),
                            archive_entry_ctime(raw),
                            archive_entry_ctime_nsec(raw),
                        ),
                        time(
                            archive_entry_birthtime_is_set(raw),
                            archive_entry_birthtime(raw),
                            archive_entry_birthtime_nsec(raw),
                        ),
                    ],
                    encrypted: archive_entry_is_data_encrypted(raw) != 0,
                    encrypted_metadata: archive_entry_is_metadata_encrypted(raw) != 0,
                    sparse: archive_entry_sparse_count(raw) > 0,
                },
                reader.client.position,
            )?;
        }
    }
    // SAFETY: a live handle, finished reading.
    let code = unsafe { archive_read_close(a.as_ptr()) };
    reader.failure(code)?;
    Ok(ScanFacts { format_name })
}

/// Read the data of entry number `index` (counting from zero, in archive
/// order) of `file`, handing it to `read`. Reaching it may mean decoding
/// every entry before it in the same solid block.
pub(crate) fn read_entry(
    source: &dyn Source,
    format: Format,
    index: u32,
    read: impl FnOnce(&mut dyn Read) -> Result<()>,
) -> Result<()> {
    let _locale = Utf8Locale::select()?;
    let mut reader = open_source(source, format, true)?;
    let a = reader.reader.0;
    let mut at = 0u32;
    loop {
        crate::check_interrupt()?;
        let mut raw = ptr::null_mut();
        // SAFETY: a live handle; the entry pointer is not kept.
        let result = unsafe { archive_read_next_header(a.as_ptr(), &mut raw) };
        if result == 1 {
            return Err(Error::corrupt(format!(
                "archive has no entry number {index}"
            )));
        }
        reader.failure(result)?;
        if at == index {
            // SAFETY: the current entry's flag, read before its data.
            if unsafe { archive_entry_is_data_encrypted(raw) } != 0 {
                return Err(Error::new(
                    ErrorKind::PasswordRequired,
                    "this member is encrypted",
                ));
            }
            let mut data = SourceData(&mut reader);
            return read(&mut data);
        }
        at += 1;
    }
}

pub fn visit(
    file: File,
    format: Format,
    mut visit: impl FnMut(&Entry, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let _locale = Utf8Locale::select()?;
    // ZIP names not marked UTF-8 arrive as bytes in an unknown code page:
    // guess it once for the whole archive (backlog BRW-6).
    let zip = (format == Format::Zip).then(|| crate::browse::zip_name_encoding(&file));
    // SAFETY: A null pointer or a NUL-terminated string from libarchive.
    let named = |utf8: *const c_char, raw: *const c_char| unsafe {
        match zip {
            Some(encoding) => (!raw.is_null()).then(|| {
                PathBuf::from(crate::browse::zip_name(
                    CStr::from_ptr(raw).to_bytes(),
                    encoding,
                ))
            }),
            None => path(utf8).or_else(|| path(raw)),
        }
    };
    // SAFETY: The handle is checked for null, then uniquely owned by the wrapper.
    let mut reader =
        Reader(NonNull::new(unsafe { archive_read_new() }).context("allocating archive reader")?);
    let a = reader.0;
    // SAFETY: Read configuration precedes opening, and file stays live until after close/free.
    unsafe {
        match format {
            Format::Zip => status(a, archive_read_support_format_zip(a.as_ptr()))?,
            Format::SevenZip => status(a, archive_read_support_format_7zip(a.as_ptr()))?,
            Format::Rar => {
                status(a, archive_read_support_format_rar(a.as_ptr()))?;
                status(a, archive_read_support_format_rar5(a.as_ptr()))?;
            }
        }
        read_status(
            a,
            archive_read_open_fd(a.as_ptr(), file.as_raw_fd(), 64 * 1024),
        )?;
    }
    loop {
        crate::check_interrupt()?;
        let mut raw = ptr::null_mut();
        // SAFETY: libarchive owns this entry pointer. Copy entry fields before reading the next entry.
        let entry = unsafe {
            let result = archive_read_next_header(a.as_ptr(), &mut raw);
            if result == 1 {
                break;
            } // ARCHIVE_EOF
            read_status(a, result)?;
            let name = named(
                archive_entry_pathname_utf8(raw),
                archive_entry_pathname(raw),
            )
            .ok_or_else(|| Error::corrupt("missing archive member name"))?;
            if name.as_os_str().is_empty() {
                return Err(Error::corrupt("empty archive member name"));
            }
            if archive_entry_is_encrypted(raw) != 0 {
                return Err(Error::new(
                    ErrorKind::UnsupportedMethod {
                        method: "encryption".into(),
                    },
                    format!(
                        "encrypted archive member {} is not supported",
                        name.display()
                    ),
                )
                .at_member(&name));
            }
            let kind = if let Some(target) = named(
                archive_entry_hardlink_utf8(raw),
                archive_entry_hardlink(raw),
            ) {
                Kind::Hardlink(target)
            } else {
                match archive_entry_filetype(raw) {
                    libc::S_IFREG => Kind::File,
                    libc::S_IFDIR => Kind::Directory,
                    libc::S_IFLNK => Kind::Symlink(
                        named(archive_entry_symlink_utf8(raw), archive_entry_symlink(raw))
                            .ok_or_else(|| Error::corrupt("missing symlink target"))?,
                    ),
                    _ => Kind::Unsupported,
                }
            };
            Entry {
                path: name,
                kind,
                size: archive_entry_size(raw)
                    .try_into()
                    .map_err(|_| Error::corrupt("negative entry size"))?,
                mode: archive_entry_perm(raw) as _,
                mtime: (archive_entry_mtime_is_set(raw) != 0).then(|| {
                    FileTime::from_unix_time(
                        archive_entry_mtime(raw) as _,
                        archive_entry_mtime_nsec(raw) as u32,
                    )
                }),
            }
        };
        let mut data = EntryData(&mut reader);
        visit(&entry, &mut data)
            .with_context(|| format!("archive member {}", entry.path.display()))?;
        if matches!(entry.kind, Kind::File) {
            crate::copy(&mut data, &mut io::sink())
                .with_context(|| format!("reading archive member {}", entry.path.display()))?;
        }
    }
    // SAFETY: This live handle is finished reading, and the file descriptor is still valid.
    read_status(a, unsafe { archive_read_close(a.as_ptr()) })?;
    Ok(())
}

struct Sink<'a> {
    writer: &'a mut dyn Write,
    error: Option<io::Error>,
}

unsafe extern "C" fn send(
    _a: *mut Archive,
    sink: *mut c_void,
    bytes: *const c_void,
    n: usize,
) -> isize {
    // SAFETY: archive_write_open2 received a stable Sink pointer. The buffer is
    // readable for n bytes for the duration of this non-reentrant callback.
    let state = unsafe { &mut *sink.cast::<Sink<'_>>() };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if n > 0 {
            let data = unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), n) };
            state.writer.write_all(data)?;
        }
        Ok::<_, io::Error>(())
    }));
    match result {
        Ok(Ok(())) => n as isize,
        other => {
            state.error = Some(match other {
                Ok(Err(e)) => e,
                _ => io::Error::other("output writer panicked"),
            });
            -1
        }
    }
}

struct EntryOutput<'a>(&'a mut Writer);
impl Write for EntryOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: Sequential access to the open libarchive writer with a valid input slice.
        let n = unsafe { archive_write_data(self.0.0.as_ptr(), buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(failure(self.0.0))
        } else {
            Ok(n as usize)
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn create(
    output: &mut dyn Write,
    format: Format,
    level: Option<u32>,
    sources: &[InputSource],
    progress: &Progress,
) -> Result<()> {
    let _locale = Utf8Locale::select()?;
    let mut sink = Sink {
        writer: output,
        error: None,
    };
    let result = write_archive(&mut sink, format, level, sources, progress);
    if let Some(error) = sink.error {
        Err(error.into())
    } else {
        result
    }
}

fn write_archive(
    sink: &mut Sink<'_>,
    format: Format,
    level: Option<u32>,
    sources: &[InputSource],
    progress: &Progress,
) -> Result<()> {
    // SAFETY: The allocated archive handle is uniquely owned and the sink outlives it.
    let mut writer =
        Writer(NonNull::new(unsafe { archive_write_new() }).context("allocating archive writer")?);
    let a = writer.0;
    unsafe {
        match format {
            Format::Zip => status(a, archive_write_set_format_zip(a.as_ptr()))?,
            Format::SevenZip => {
                status(a, archive_write_set_format_7zip(a.as_ptr()))?;
                status(
                    a,
                    archive_write_set_format_option(
                        a.as_ptr(),
                        ptr::null(),
                        c"compression".as_ptr(),
                        c"lzma2".as_ptr(),
                    ),
                )?;
            }
            Format::Rar => fail!(
                ErrorKind::HelperMissing { helper: "rar" },
                "RAR creation requires the external rar command"
            ),
        }
        if let Some(level) = level {
            require!(
                level <= 9,
                ErrorKind::InvalidRequest,
                "compression level must be between 0 and 9"
            );
            let level = CString::new(level.to_string())?;
            status(
                a,
                archive_write_set_format_option(
                    a.as_ptr(),
                    ptr::null(),
                    c"compression-level".as_ptr(),
                    level.as_ptr(),
                ),
            )?;
        }
        status(a, archive_write_set_bytes_per_block(a.as_ptr(), 0))?;
        status(
            a,
            archive_write_open2(
                a.as_ptr(),
                (sink as *mut Sink<'_>).cast(),
                None,
                send,
                None,
                None,
            ),
        )?;
    }
    for source in sources {
        crate::check_interrupt()?;
        if source.entry.path == Path::new(".") && matches!(source.entry.kind, Kind::Directory) {
            continue;
        }
        let raw = OwnedEntry(
            NonNull::new(unsafe { archive_entry_new() }).context("allocating archive entry")?,
        );
        let e = raw.0.as_ptr();
        let member =
            crate::entry::stripped(&source.entry.path, 0)?.context("missing archive member")?;
        let name = CString::new(member.as_os_str().as_bytes())?;
        // SAFETY: Setters copy strings, and e is not retained after writing the header.
        unsafe {
            if name.to_str().is_ok() {
                archive_entry_set_pathname_utf8(e, name.as_ptr());
            } else {
                archive_entry_set_pathname(e, name.as_ptr());
            }
            let kind = match &source.entry.kind {
                Kind::File => libc::S_IFREG,
                Kind::Directory => libc::S_IFDIR,
                Kind::Symlink(target) => {
                    let target = CString::new(target.as_os_str().as_bytes())?;
                    if target.to_str().is_ok() {
                        archive_entry_set_symlink_utf8(e, target.as_ptr());
                    } else {
                        archive_entry_set_symlink(e, target.as_ptr());
                    }
                    libc::S_IFLNK
                }
                _ => fail!(
                    ErrorKind::UnsupportedFormat,
                    "unsupported archive source {}",
                    source.disk.display()
                ),
            };
            archive_entry_set_filetype(e, kind as c_uint);
            archive_entry_set_perm(e, source.entry.mode as mode_t);
            archive_entry_set_uid(e, i64::from(source.metadata.uid()));
            archive_entry_set_gid(e, i64::from(source.metadata.gid()));
            archive_entry_set_size(e, source.entry.size.try_into()?);
            if let Some(mtime) = source.entry.mtime {
                archive_entry_set_mtime(
                    e,
                    mtime.unix_seconds() as time_t,
                    mtime.nanoseconds() as c_long,
                );
            }
            status(a, archive_write_header(a.as_ptr(), e))
                .with_context(|| format!("writing {}", member.display()))?;
        }
        if matches!(source.entry.kind, Kind::File) {
            progress.file(&source.entry.path, Some(source.entry.size));
            let mut file = source.open()?;
            let mut input = progress.reader((&mut file).take(source.entry.size));
            let copied = crate::copy(&mut input, &mut EntryOutput(&mut writer))?;
            require!(
                copied == source.entry.size,
                ErrorKind::SourceChanged,
                "{} shrank while archiving",
                source.disk.display()
            );
            source.check_file(&file)?;
            progress.file_done();
        }
        // SAFETY: This entry is open and all payload bytes have been written.
        status(a, unsafe { archive_write_finish_entry(a.as_ptr()) })?;
    }
    progress.phase(crate::progress::Phase::FinalizingArchive);
    // SAFETY: The output callback remains valid while close writes the footer.
    status(a, unsafe { archive_write_close(a.as_ptr()) })?;
    Ok(())
}

#[cfg(feature = "rar-create")]
pub fn rar_create(
    output: &mut dyn Write,
    level: Option<u32>,
    sources: &[InputSource],
    progress: &Progress,
) -> Result<()> {
    require!(
        level.is_none_or(|n| n <= 5),
        ErrorKind::InvalidRequest,
        "RAR compression level must be between 0 and 5"
    );
    let program = rar_executable()?;
    let locale = Utf8Locale::select()?;
    let workspace = tempfile::tempdir()?;
    let stage = workspace.path().join("input");
    let archive = workspace.path().join("archive.rar");
    fs::create_dir(&stage)?;
    progress.phase(crate::progress::Phase::StagingForRar);
    let mut bytes = 0u64;
    let mut directories = Vec::new();
    for source in sources {
        let member =
            crate::entry::stripped(&source.entry.path, 0)?.context("missing archive member")?;
        if member.as_os_str().is_empty() {
            continue;
        }
        let path = stage.join(member);
        fs::create_dir_all(crate::parent_of(&path))?;
        match &source.entry.kind {
            Kind::Directory => {
                fs::create_dir_all(&path)?;
                directories.push((path, source));
            }
            Kind::File => {
                let mut input = source.open()?;
                let mut output = fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)?;
                let count = crate::copy(&mut (&mut input).take(source.entry.size), &mut output)?;
                require!(
                    count == source.entry.size,
                    ErrorKind::SourceChanged,
                    "{} shrank while archiving",
                    source.disk.display()
                );
                source.check_file(&input)?;
                bytes = bytes.checked_add(count).context("input size overflow")?;
                output.set_permissions(fs::Permissions::from_mode(source.entry.mode & 0o777))?;
                crate::times::set_file_handle_times(&output, None, source.entry.mtime)?;
            }
            Kind::Symlink(_) => fail!(
                ErrorKind::UnsupportedFormat,
                "RAR creation does not currently accept symbolic links"
            ),
            _ => fail!(
                ErrorKind::UnsupportedFormat,
                "unsupported RAR input: {}",
                source.disk.display()
            ),
        }
    }
    for (path, source) in directories.into_iter().rev() {
        if let Some(mtime) = source.entry.mtime {
            crate::times::set_file_mtime(&path, mtime)?;
        }
    }
    progress.phase(crate::progress::Phase::CompressingWithRar);
    let mut rar = Command::new(&program);
    rar.current_dir(&stage)
        .env("LC_ALL", locale.name)
        .args(["a", "-cfg-", "-idq", "-y", "-r", "-@", "-ep1"]);
    if let Some(level) = level {
        rar.arg(format!("-m{level}"));
    }
    rar.arg("--").arg(&archive).arg(".");
    run_rar(rar)?;
    progress.phase(crate::progress::Phase::VerifyingRar);
    let mut verify = Command::new(&program);
    verify
        .env("LC_ALL", locale.name)
        .args(["t", "-cfg-", "-idq", "-y", "--"])
        .arg(&archive);
    run_rar(verify)?;
    progress.external_input(bytes);
    progress.phase(crate::progress::Phase::FinalizingArchive);
    crate::copy(&mut File::open(archive)?, output)?;
    Ok(())
}

#[cfg(feature = "rar-create")]
fn rar_executable() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("rar");
            if fs::metadata(&candidate).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0) {
                // Resolve relative PATH entries before changing to the staging directory.
                return fs::canonicalize(&candidate)
                    .with_context(|| format!("locating RARLAB rar at {}", candidate.display()));
            }
        }
    }
    fail!(
        ErrorKind::HelperMissing { helper: "rar" },
        "RARLAB rar not found (install rar and put it on PATH to create RAR archives)"
    )
}

#[cfg(feature = "rar-create")]
fn run_rar(mut command: Command) -> Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting RARLAB rar (install rar and put it on PATH to create RAR archives)")
        .map_err(|error| error.with_kind(ErrorKind::HelperMissing { helper: "rar" }))?;
    loop {
        if let Err(error) = crate::check_interrupt() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                require!(
                    exit.success(),
                    ErrorKind::HelperFailed { helper: "rar" },
                    "rar failed with {exit}"
                );
                return Ok(());
            }
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("waiting for RARLAB rar");
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Seek, SeekFrom};
    use std::process::Command;

    #[test]
    fn zip_writer_uses_zip64_when_member_count_exceeds_u16() {
        let scratch = tempfile::tempdir().unwrap();
        let archive = scratch.path().join("count.zip");
        let reference = fs::metadata(scratch.path()).unwrap();
        let count = usize::from(u16::MAX) + 1;
        // Directory headers exercise the ZIP64 central-directory threshold
        // without allocating or reading 65,536 real inputs.
        let sources = (0..count)
            .map(|index| InputSource {
                follow_symlinks: false,
                disk: scratch.path().into(),
                metadata: reference.clone(),
                entry: Entry {
                    path: PathBuf::from(format!("entry-{index:05}")),
                    kind: Kind::Directory,
                    size: 0,
                    mode: 0o755,
                    mtime: None,
                },
            })
            .collect::<Vec<_>>();
        let mut file = File::create(&archive).unwrap();
        create(
            &mut file,
            Format::Zip,
            Some(0),
            &sources,
            &Progress::default(),
        )
        .unwrap();
        drop(file);
        let mut file = File::open(&archive).unwrap();
        file.seek(SeekFrom::End(-98)).unwrap();
        let mut footer = [0; 98];
        file.read_exact(&mut footer).unwrap();
        assert_eq!(&footer[..4], b"PK\x06\x06");
        assert_eq!(
            u64::from_le_bytes(footer[32..40].try_into().unwrap()),
            count as u64
        );
        assert_eq!(&footer[56..60], b"PK\x06\x07");
        assert_eq!(&footer[76..80], b"PK\x05\x06");

        if Command::new("python3").arg("--version").output().is_err() {
            eprintln!("skipping Python ZIP64 writer cross-check");
            return;
        }
        let output = Command::new("python3")
            .arg("-c")
            .arg("import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as z:\n names=z.namelist()\n assert len(names)==65536 and names[0]=='entry-00000/' and names[-1]=='entry-65535/', (len(names), names[:1], names[-1:])")
            .arg(archive)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
