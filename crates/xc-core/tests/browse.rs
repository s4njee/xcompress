//! Browsing archives (backlog E2): the metadata each format stores
//! (BRW-1); reading members, the cache and opening as a job (BRW-2); the
//! directory tree (BRW-3); previews, seeking and temporary copies (BRW-4);
//! archive information (BRW-5); name encodings (BRW-6); probing (BRW-7);
//! and archives inside archives (BRW-8).

#[path = "support/zip.rs"]
mod zip;

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use xc_core::ErrorKind;
use xc_core::archive::Format;
use xc_core::browse::{
    Access, ArchiveIndex, Encoding, EntryId, EntryInfo, EntryKind, IndexCache, ListOptions, Method,
    NodeId, OpenOptions, SortBy, TempArea, UnsafeName,
};
use xc_core::cancel::{self, CancelToken};
use xc_core::codec::Filter;
use xc_core::job::{Create, Engine, Request};
use xc_core::progress::{Event, Phase};
use xc_core::questions::Timestamp;

fn at(seconds: i64, nanoseconds: u32) -> Option<Timestamp> {
    Some(Timestamp {
        seconds,
        nanoseconds,
    })
}

fn by_name<'a>(entries: &'a [EntryInfo], name: &str) -> &'a EntryInfo {
    entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("no {name} in {entries:#?}"))
}

fn rar_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../xc-cli/tests/fixtures")
        .join(name)
}

/// A ZIP with every field the format can store, in the extras that carry
/// them.
fn rich_zip() -> Vec<u8> {
    let mut plain = zip::Member::file("dir/plain.txt", b"hello hello hello hello");
    plain.method = 8;
    plain.comment = b"a comment".to_vec();
    plain.extra = [
        // Extended timestamp: mtime only, as central records carry it.
        zip::extra(0x5455, &[1, 0x40, 0xe2, 0x01, 0x5f]),
        // Info-ZIP Unix: uid 1000, gid 100.
        zip::extra(0x7875, &[1, 4, 0xe8, 0x03, 0, 0, 4, 100, 0, 0, 0]),
    ]
    .concat();
    let mut ntfs = zip::Member::file("ntfs.bin", b"\0\x01\x02");
    ntfs.made_by = (10 << 8) | 20;
    ntfs.external = 0x20;
    // 2021-01-01T00:00:00.1234567Z as a Windows FILETIME, three times.
    let ticks = (1_609_459_200u64 + 11_644_473_600) * 10_000_000 + 1_234_567;
    let mut times = vec![0, 0, 0, 0, 1, 0, 24, 0];
    for _ in 0..3 {
        times.extend(ticks.to_le_bytes());
    }
    ntfs.extra = zip::extra(0x000a, &times);
    let mut dir = zip::Member::file("dir/", b"");
    dir.external = (0o40755) << 16;
    let mut link = zip::Member::file("link", b"dir/plain.txt");
    link.external = (0o120777) << 16;
    let mut locked = zip::Member::file("locked.txt", b"secret!!");
    locked.flags = 1;
    let mut unicode = zip::Member::file("caf?.txt", b"");
    let crc = crc32fast::hash(b"caf?.txt").to_le_bytes();
    unicode.extra = zip::extra(0x7075, &[&[1][..], &crc, "café.txt".as_bytes()].concat());
    let mut big = zip::Member::file("zip64.bin", b"0123456789");
    big.zip64 = true;
    zip::build(
        &[plain, ntfs, dir, link, locked, unicode, big],
        b"archive comment",
        b"",
    )
}

#[test]
fn zip_entries_carry_every_field_zip_stores() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.zip");
    fs::write(&path, rich_zip()).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(index.format(), Format::Zip);
    let entries: Vec<_> = index.entries().collect();
    assert_eq!(entries.len(), 7);
    for (at, entry) in entries.iter().enumerate() {
        assert_eq!(entry.id.0 as usize, at, "ids follow archive order");
    }

    let plain = by_name(&entries, "dir/plain.txt");
    assert_eq!(plain.kind, EntryKind::File);
    assert_eq!(plain.raw_name, b"dir/plain.txt");
    assert_eq!(plain.size, 23);
    assert!(plain.packed_size.unwrap() < 23);
    assert_eq!(plain.method, Some(Method::Deflate));
    assert_eq!(
        plain.crc32,
        Some(crc32fast::hash(b"hello hello hello hello"))
    );
    assert!(!plain.encrypted);
    assert_eq!(plain.mode, Some(0o644));
    assert_eq!((plain.uid, plain.gid), (Some(1000), Some(100)));
    assert_eq!(
        (plain.user.as_deref(), plain.group.as_deref()),
        (None, None)
    );
    assert_eq!(plain.modified, at(0x5f01_e240, 0));
    assert_eq!(
        (plain.accessed, plain.changed, plain.created),
        (None, None, None)
    );
    assert_eq!(plain.comment.as_deref(), Some("a comment"));
    assert_eq!(plain.link_target, None);
    assert!(!plain.sparse);

    // Windows: no mode, no owner; NTFS times to 100 ns.
    let ntfs = by_name(&entries, "ntfs.bin");
    assert_eq!(ntfs.method, Some(Method::Stored));
    assert_eq!(ntfs.packed_size, Some(3));
    assert_eq!(ntfs.mode, None);
    assert_eq!((ntfs.uid, ntfs.gid), (None, None));
    let windows = at(1_609_459_200, 123_456_700);
    assert_eq!(
        (ntfs.modified, ntfs.accessed, ntfs.created),
        (windows, windows, windows)
    );
    assert_eq!(ntfs.changed, None);

    let directory = by_name(&entries, "dir");
    assert_eq!(directory.kind, EntryKind::Directory);
    assert_eq!(directory.raw_name, b"dir");
    assert_eq!(directory.mode, Some(0o755));

    let link = by_name(&entries, "link");
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(link.link_target.as_deref(), Some("dir/plain.txt"));
    assert_eq!(link.mode, Some(0o777));

    assert!(by_name(&entries, "locked.txt").encrypted);

    // The Unicode path extra wins over the stored name.
    let unicode = by_name(&entries, "café.txt");
    assert_eq!(unicode.raw_name, "café.txt".as_bytes());

    let big = by_name(&entries, "zip64.bin");
    assert_eq!((big.size, big.packed_size), (10, Some(10)));
    // Without an extended timestamp, the MS-DOS time, as local time.
    assert!(big.modified.is_some());
}

#[test]
fn a_self_extracting_zip_is_still_a_zip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.exe");
    let stub = [b"MZ".as_slice(), &[0x90; 4000]].concat();
    let mut big = zip::Member::file("inside.txt", b"in");
    big.zip64 = true;
    fs::write(
        &path,
        zip::build(&[zip::Member::file("a", b"a"), big], b"", &stub),
    )
    .unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(index.format(), Format::Zip);
    let names: Vec<_> = index.entries().map(|entry| entry.name).collect();
    assert_eq!(names, ["a", "inside.txt"]);
}

/// A PAX tar with owners, three times, a comment, links and a GNU sparse
/// member.
fn rich_tar() -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_pax_extensions([
            ("mtime", b"1600000000.25".as_slice()),
            ("atime", b"1600000001.5"),
            ("ctime", b"1600000002"),
            ("LIBARCHIVE.creationtime", b"1500000000"),
            ("uname", b"alice"),
            ("gname", b"staff"),
            ("uid", b"5000000"),
            ("comment", b"made for a test"),
        ])
        .unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_path("docs/readme.txt").unwrap();
    header.set_size(5);
    header.set_mode(0o4750);
    header.set_uid(12);
    header.set_gid(34);
    header.set_mtime(1);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    builder.append(&header, b"hello".as_slice()).unwrap();

    let mut dir = tar::Header::new_gnu();
    dir.set_path("docs/").unwrap();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_size(0);
    dir.set_mtime(1_600_000_000);
    dir.set_username("bob").unwrap();
    dir.set_groupname("staff").unwrap();
    let gnu = dir.as_gnu_mut().unwrap();
    gnu.atime = *b"13727410400\0"; // 1600000256, in octal
    dir.set_cksum();
    builder.append(&dir, std::io::empty()).unwrap();

    for (name, ty, target) in [
        ("docs/link", tar::EntryType::Symlink, "readme.txt"),
        ("docs/hard", tar::EntryType::Link, "docs/readme.txt"),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_path(name).unwrap();
        header.set_entry_type(ty);
        header.set_link_name(target).unwrap();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        builder.append(&header, std::io::empty()).unwrap();
    }

    // An old GNU sparse member: 4 data bytes at offset 8192 of 10000.
    let mut sparse = tar::Header::new_gnu();
    sparse.set_path("holes.img").unwrap();
    sparse.set_entry_type(tar::EntryType::GNUSparse);
    sparse.set_size(4);
    sparse.set_mode(0o600);
    let gnu = sparse.as_gnu_mut().unwrap();
    gnu.realsize = *b"00000023420\0";
    gnu.sparse[0].offset = *b"00000020000\0";
    gnu.sparse[0].numbytes = *b"00000000004\0";
    sparse.set_cksum();
    builder.append(&sparse, b"DATA".as_slice()).unwrap();
    builder.into_inner().unwrap()
}

fn check_rich_tar(entries: &[EntryInfo]) {
    assert_eq!(entries.len(), 5, "{entries:#?}");
    let readme = by_name(entries, "docs/readme.txt");
    assert_eq!(readme.kind, EntryKind::File);
    assert_eq!(readme.size, 5);
    assert_eq!(readme.mode, Some(0o4750));
    assert_eq!((readme.uid, readme.gid), (Some(5_000_000), Some(34)));
    assert_eq!(readme.user.as_deref(), Some("alice"));
    assert_eq!(readme.group.as_deref(), Some("staff"));
    assert_eq!(readme.modified, at(1_600_000_000, 250_000_000));
    assert_eq!(readme.accessed, at(1_600_000_001, 500_000_000));
    assert_eq!(readme.changed, at(1_600_000_002, 0));
    assert_eq!(readme.created, at(1_500_000_000, 0));
    assert_eq!(readme.comment.as_deref(), Some("made for a test"));
    // Tar compresses no single member and checksums only headers.
    assert_eq!(
        (readme.packed_size, readme.method, readme.crc32),
        (None, None, None)
    );

    let docs = by_name(entries, "docs");
    assert_eq!(docs.kind, EntryKind::Directory);
    assert_eq!(docs.user.as_deref(), Some("bob"));
    assert_eq!(docs.accessed, at(1_600_000_256, 0));
    assert_eq!(docs.created, None);

    let link = by_name(entries, "docs/link");
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(link.link_target.as_deref(), Some("readme.txt"));
    let hard = by_name(entries, "docs/hard");
    assert_eq!(hard.kind, EntryKind::Hardlink);
    assert_eq!(hard.link_target.as_deref(), Some("docs/readme.txt"));

    let holes = by_name(entries, "holes.img");
    assert!(holes.sparse);
    assert_eq!(holes.size, 10000);
}

#[test]
fn tar_entries_carry_every_field_tar_stores() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.tar");
    fs::write(&path, rich_tar()).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(index.format(), Format::Tar(Filter::None));
    check_rich_tar(&index.entries().collect::<Vec<_>>());
}

#[test]
fn compressed_tar_entries_match_plain_tar() {
    let dir = tempfile::tempdir().unwrap();
    for (name, filter) in [
        ("rich.tar.gz", Filter::Gzip),
        ("rich.tar.xz", Filter::Xz),
        ("rich.tar.zst", Filter::Zstd),
        ("rich.tar.bz2", Filter::Bzip2),
    ] {
        let path = dir.path().join(name);
        let mut encoder = filter.encoder(Vec::new(), None).unwrap();
        std::io::Write::write_all(&mut encoder, &rich_tar()).unwrap();
        fs::write(&path, encoder.finish().unwrap()).unwrap();
        let index = ArchiveIndex::open(&path).unwrap();
        assert_eq!(index.format(), Format::Tar(filter));
        check_rich_tar(&index.entries().collect::<Vec<_>>());
    }
}

#[test]
fn seven_zip_entries_carry_what_libarchive_reports() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("sub/a.txt"), "seven").unwrap();
    xc_core::times::set_file_mtime(
        source.join("sub/a.txt"),
        filetime::FileTime::from_unix_time(1_234_567_890, 0),
    )
    .unwrap();
    let archive = dir.path().join("a.7z");
    Engine::new()
        .run(Request::Create(Create {
            archive: archive.clone(),
            sources: vec![source],
            format: None,
            level: None,
            overwrite: false,
        }))
        .into_outcome()
        .unwrap();
    let index = ArchiveIndex::open(&archive).unwrap();
    assert_eq!(index.format(), Format::SevenZip);
    let entries: Vec<_> = index.entries().collect();
    let file = entries
        .iter()
        .find(|entry| entry.name.ends_with("sub/a.txt"))
        .unwrap();
    assert_eq!(file.kind, EntryKind::File);
    assert_eq!(file.size, 5);
    assert_eq!(file.modified.map(|time| time.seconds), Some(1_234_567_890));
    assert!(file.mode.is_some());
    // libarchive does not report 7z's method, CRC or packed size.
    assert_eq!(
        (file.method, file.crc32, file.packed_size),
        (None, None, None)
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == EntryKind::Directory && entry.name.ends_with("sub"))
    );
}

#[test]
fn rar_entries_carry_what_libarchive_reports() {
    let index = ArchiveIndex::open(rar_fixture("rar4.rar")).unwrap();
    assert_eq!(index.format(), Format::Rar);
    let entries: Vec<_> = index.entries().collect();
    let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "test.txt",
            "testlink",
            "testdir/test.txt",
            "testdir",
            "testemptydir"
        ]
    );
    let link = by_name(&entries, "testlink");
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(link.link_target.as_deref(), Some("test.txt"));
    assert_eq!(by_name(&entries, "testdir").kind, EntryKind::Directory);
    let text = by_name(&entries, "test.txt");
    assert_eq!(text.size, 20);
    assert!(text.modified.is_some());

    let index = ArchiveIndex::open(rar_fixture("rar5.rar")).unwrap();
    let entries: Vec<_> = index.entries().collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].name.as_str(), entries[0].size),
        ("test.bin", 1200)
    );

    let index = ArchiveIndex::open(rar_fixture("rar4-encrypted.rar")).unwrap();
    assert!(index.entries().all(|entry| entry.encrypted));
}

#[test]
fn what_is_not_an_archive_fails_with_a_kind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    fs::write(
        &path,
        "just some text, long enough to fill a tar header? no",
    )
    .unwrap();
    let error = ArchiveIndex::open(&path).unwrap_err();
    assert!(
        matches!(error.kind(), ErrorKind::NotAnArchive | ErrorKind::Truncated),
        "{error:#}"
    );
    assert_eq!(error.archive(), Some(path.as_path()));
    let empty = dir.path().join("empty.zip");
    fs::write(&empty, "").unwrap();
    assert_eq!(
        ArchiveIndex::open(&empty).unwrap_err().kind(),
        &ErrorKind::NotAnArchive
    );
}

#[test]
fn entries_round_trip_through_json() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.zip");
    fs::write(&path, rich_zip()).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    for entry in index.entries() {
        let json = serde_json::to_string(&entry).unwrap();
        assert_eq!(serde_json::from_str::<EntryInfo>(&json).unwrap(), entry);
    }
    let plain = serde_json::to_value(index.entry(xc_core::browse::EntryId(0)).unwrap()).unwrap();
    assert_eq!(plain["method"], serde_json::json!({"method": "deflate"}));
    assert_eq!(plain["kind"], "file");
}

// BRW-2: reading members, the cache, and opening as a job.

fn read_all(index: &ArchiveIndex, name: &str) -> Vec<u8> {
    let entry = index
        .entries()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("no {name}"));
    let mut contents = Vec::new();
    std::io::Read::read_to_end(&mut index.read(entry.id).unwrap(), &mut contents)
        .unwrap_or_else(|error| panic!("reading {name}: {error}"));
    contents
}

#[test]
fn zip_members_read_back_and_check_their_crc() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.zip");
    fs::write(&path, rich_zip()).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(
        read_all(&index, "dir/plain.txt"),
        b"hello hello hello hello"
    );
    assert_eq!(read_all(&index, "ntfs.bin"), b"\0\x01\x02");
    assert_eq!(read_all(&index, "zip64.bin"), b"0123456789");
    let locked = index.entries().find(|e| e.name == "locked.txt").unwrap();
    assert_eq!(
        index.read(locked.id).unwrap_err().kind(),
        &ErrorKind::PasswordRequired
    );
    let directory = index.entries().find(|e| e.name == "dir").unwrap();
    assert_eq!(
        index.read(directory.id).unwrap_err().kind(),
        &ErrorKind::InvalidRequest
    );

    // A member whose bytes do not match its CRC fails at the end.
    let mut damaged = rich_zip();
    let at = damaged
        .windows(4)
        .position(|window| window == b"\0\x01\x02P")
        .unwrap();
    damaged[at + 1] = 9;
    fs::write(&path, &damaged).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    let ntfs = index.entries().find(|e| e.name == "ntfs.bin").unwrap();
    let mut out = Vec::new();
    let error =
        std::io::Read::read_to_end(&mut index.read(ntfs.id).unwrap(), &mut out).unwrap_err();
    assert!(error.to_string().contains("CRC"), "{error}");
}

#[test]
fn tar_members_read_back_including_links_and_holes() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("rich.tar");
    fs::write(&plain, rich_tar()).unwrap();
    let gz = dir.path().join("rich.tar.gz");
    let mut encoder = Filter::Gzip.encoder(Vec::new(), None).unwrap();
    std::io::Write::write_all(&mut encoder, &rich_tar()).unwrap();
    fs::write(&gz, encoder.finish().unwrap()).unwrap();
    for path in [plain, gz] {
        let index = ArchiveIndex::open(&path).unwrap();
        assert_eq!(read_all(&index, "docs/readme.txt"), b"hello");
        // A hard link reads what it links to.
        assert_eq!(read_all(&index, "docs/hard"), b"hello");
        let holes = read_all(&index, "holes.img");
        assert_eq!(holes.len(), 10000);
        assert_eq!(&holes[8192..8196], b"DATA");
        assert!(holes[..8192].iter().all(|&byte| byte == 0));
    }
}

#[test]
fn seven_zip_and_rar_members_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    fs::create_dir(&source).unwrap();
    let payload: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    fs::write(source.join("a.bin"), &payload).unwrap();
    fs::write(source.join("b.txt"), "second").unwrap();
    let archive = dir.path().join("a.7z");
    Engine::new()
        .run(Request::Create(Create {
            archive: archive.clone(),
            sources: vec![source],
            format: None,
            level: None,
            overwrite: false,
        }))
        .into_outcome()
        .unwrap();
    let index = ArchiveIndex::open(&archive).unwrap();
    let name = |suffix: &str| {
        index
            .entries()
            .find(|entry| entry.name.ends_with(suffix))
            .unwrap()
            .name
    };
    assert_eq!(read_all(&index, &name("b.txt")), b"second");
    assert_eq!(read_all(&index, &name("a.bin")), payload);

    let index = ArchiveIndex::open(rar_fixture("rar5.rar")).unwrap();
    assert_eq!(read_all(&index, "test.bin").len(), 1200);
    let index = ArchiveIndex::open(rar_fixture("rar4.rar")).unwrap();
    assert_eq!(read_all(&index, "testdir/test.txt").len(), 20);
    let index = ArchiveIndex::open(rar_fixture("rar4-encrypted.rar")).unwrap();
    let foo = index.entries().next().unwrap();
    assert_eq!(
        index.read(foo.id).unwrap_err().kind(),
        &ErrorKind::PasswordRequired
    );
}

#[test]
fn dropping_a_member_reader_early_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.tar.gz");
    let mut builder = tar::Builder::new(Vec::new());
    let data = vec![7u8; 4 << 20];
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, "big", data.as_slice())
        .unwrap();
    let mut encoder = Filter::Gzip.encoder(Vec::new(), None).unwrap();
    std::io::Write::write_all(&mut encoder, &builder.into_inner().unwrap()).unwrap();
    fs::write(&path, encoder.finish().unwrap()).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    for _ in 0..20 {
        let mut reader = index.read(xc_core::browse::EntryId(0)).unwrap();
        let mut head = [0u8; 100];
        std::io::Read::read_exact(&mut reader, &mut head).unwrap();
        assert_eq!(head, [7; 100]);
    }
}

#[test]
fn reading_a_changed_archive_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.zip");
    fs::write(&path, rich_zip()).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"appended")
        .unwrap();
    let error = index.read(xc_core::browse::EntryId(0)).unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::SourceChanged);
}

#[test]
fn the_cache_returns_the_same_index_until_the_archive_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.tar");
    fs::write(&path, rich_tar()).unwrap();
    let cache = IndexCache::new(dir.path().join("cache"));
    let options = OpenOptions::new().cache(cache.clone());
    let first = ArchiveIndex::open_with(&path, &options).unwrap();
    assert!(!first.is_cached());
    let second = ArchiveIndex::open_with(&path, &options).unwrap();
    assert!(second.is_cached());
    assert_eq!(
        first.entries().collect::<Vec<_>>(),
        second.entries().collect::<Vec<_>>()
    );
    assert_eq!(read_all(&second, "holes.img")[8192..8196], *b"DATA");

    // Any change to the archive's size or time sends the next open back
    // to the archive.
    xc_core::times::set_file_mtime(&path, filetime::FileTime::from_unix_time(1, 0)).unwrap();
    let third = ArchiveIndex::open_with(&path, &options).unwrap();
    assert!(!third.is_cached());
    assert!(
        ArchiveIndex::open_with(&path, &options)
            .unwrap()
            .is_cached()
    );

    // A damaged cache file is ignored, not trusted.
    for entry in fs::read_dir(cache.dir()).unwrap() {
        let file = entry.unwrap().path();
        let mut bytes = fs::read(&file).unwrap();
        bytes.truncate(bytes.len() / 2);
        fs::write(&file, bytes).unwrap();
    }
    let fourth = ArchiveIndex::open_with(&path, &options).unwrap();
    assert!(!fourth.is_cached());
    assert_eq!(fourth.len(), 5);
}

#[test]
fn opening_as_a_job_reports_scanning_and_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.zip");
    fs::write(&path, rich_zip()).unwrap();
    let opening = Engine::new().open(&path, OpenOptions::new()).unwrap();
    let mut events = Vec::new();
    while let Some(event) = opening.events().recv() {
        events.push(event);
    }
    let index = opening.wait().unwrap();
    assert_eq!(index.len(), 7);
    assert!(
        matches!(events.first(), Some(Event::Totals { .. })),
        "{events:?}"
    );
    assert!(
        events.contains(&Event::Phase(Phase::Scanning)),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(Event::Finished(_))),
        "{events:?}"
    );

    // A compressed tar of many members takes long enough to cancel.
    let big = dir.path().join("many.tar.gz");
    let mut builder = tar::Builder::new(Vec::new());
    for n in 0..20_000 {
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("file{n}"), std::io::empty())
            .unwrap();
    }
    let mut encoder = Filter::Gzip.encoder(Vec::new(), None).unwrap();
    std::io::Write::write_all(&mut encoder, &builder.into_inner().unwrap()).unwrap();
    fs::write(&big, encoder.finish().unwrap()).unwrap();
    let opening = Engine::new().open(&big, OpenOptions::new()).unwrap();
    let cancelled = std::time::Instant::now();
    opening.cancel();
    let error = opening.wait().unwrap_err();
    assert!(error.is_cancelled(), "{error:#}");
    assert!(cancelled.elapsed() < std::time::Duration::from_millis(250));
}

/// Names that archives really contain: spelled several ways, stored twice,
/// without their directories, or unsafe to extract as they are.
const MALFORMED: &[(&str, &[u8])] = &[
    ("a/b.txt", b"old"),
    ("./a/c.txt", b"cc"),
    ("a//d.txt", b"ddd"),
    ("deep/er/still/file.txt", b"four"),
    ("/etc/passwd", b"root"),
    ("../escape.txt", b"up"),
    ("x/../../y.txt", b"up2"),
    ("line\nbreak.txt", b"nl"),
    ("./a/b.txt", b"new"),
    ("empty/", b""),
    ("./", b""),
];

fn malformed_zip() -> Vec<u8> {
    let members: Vec<_> = MALFORMED
        .iter()
        .map(|(name, data)| {
            let mut member = zip::Member::file(name, data);
            if name.ends_with('/') {
                member.external = 0o40755 << 16;
            }
            member
        })
        .collect();
    zip::build(&members, b"", b"")
}

fn malformed_tar() -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in MALFORMED {
        let mut header = tar::Header::new_gnu();
        // Raw bytes: the tar crate refuses to write such names itself.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(if name.ends_with('/') {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

/// Every entry is in exactly one node, every node is where its path says,
/// and every directory's totals add up.
fn assert_consistent(index: &ArchiveIndex) {
    let tree = index.tree();
    let mut seen = vec![0; index.len()];
    let mut stack = vec![tree.root()];
    let mut nodes = 0;
    while let Some(id) = stack.pop() {
        nodes += 1;
        let node = tree.node(id).unwrap();
        assert_eq!(tree.lookup(&node.path), Some(id), "{node:?}");
        assert_eq!(node.path, tree.path(id));
        assert_eq!(node.entry, node.versions.last().copied());
        assert_eq!(node.implicit, node.versions.is_empty());
        for version in &node.versions {
            seen[version.0 as usize] += 1;
            assert_eq!(tree.node_of(*version), Some(id));
        }
        let page = tree.list(id, &ListOptions::new());
        assert_eq!(page.total, node.children as usize);
        let own = node
            .entry
            .and_then(|entry| index.entry(entry))
            .filter(|entry| entry.kind == EntryKind::File)
            .map_or(0, |entry| entry.size);
        let below: u64 = page.nodes.iter().map(|child| child.size).sum();
        assert_eq!(node.size, own + below, "{node:?}");
        let counted: u64 = page.nodes.iter().map(|child| child.entries).sum();
        assert_eq!(node.entries, counted + u64::from(node.entry.is_some()));
        for child in page.nodes {
            assert_eq!(tree.parent(child.id), Some(id));
            if node.unsafe_name.is_some() {
                assert!(child.unsafe_name.is_some(), "{child:?}");
            }
            stack.push(child.id);
        }
    }
    assert_eq!(nodes, tree.len());
    assert!(seen.iter().all(|&count| count == 1), "{seen:?}");
}

#[test]
fn the_tree_is_consistent_for_malformed_paths() {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [("bad.zip", malformed_zip()), ("bad.tar", malformed_tar())] {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        let index = ArchiveIndex::open(&path).unwrap();
        assert_consistent(&index);
        let tree = index.tree();

        // `./a`, `a//` and `a` are one directory, made up since no entry
        // names it.
        let a = tree.node(tree.lookup("a").unwrap()).unwrap();
        assert!(a.implicit, "{name}");
        assert_eq!(a.kind, EntryKind::Directory);
        // Entries in effect: `b.txt` once, though stored twice.
        assert_eq!((a.children, a.entries, a.size), (3, 3, 3 + 2 + 3), "{name}");

        // Stored twice: both kept, the later one in effect.
        let b = tree.node(tree.lookup("./a/b.txt").unwrap()).unwrap();
        assert_eq!(b.versions, [EntryId(0), EntryId(8)], "{name}");
        assert_eq!(b.entry, Some(EntryId(8)));
        let mut contents = String::new();
        index
            .read(b.entry.unwrap())
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "new", "{name}");

        let deep = tree.lookup("deep/er/still").unwrap();
        assert!(tree.node(deep).unwrap().implicit);
        assert_eq!(tree.node(tree.lookup("deep").unwrap()).unwrap().size, 4);

        // Unsafe names are listed and flagged, apart from safe ones.
        let flagged = |path: &str| tree.node(tree.lookup(path).unwrap()).unwrap().unsafe_name;
        assert_eq!(flagged("/etc/passwd"), Some(UnsafeName::Absolute));
        assert_eq!(flagged("/"), Some(UnsafeName::Absolute));
        assert_eq!(tree.lookup("etc"), None);
        assert_eq!(flagged("../escape.txt"), Some(UnsafeName::ParentDirectory));
        assert_eq!(flagged("x"), None);
        assert_eq!(flagged("x/../../y.txt"), Some(UnsafeName::ParentDirectory));
        assert_eq!(
            flagged("line\nbreak.txt"),
            Some(UnsafeName::ControlCharacter)
        );
        assert_eq!(flagged("a/b.txt"), None);

        // `./` names the root itself.
        let root = tree.node(tree.root()).unwrap();
        assert!(!root.implicit);
        assert_eq!(root.entries, MALFORMED.len() as u64 - 1);
        assert!(tree.node(tree.lookup("empty").unwrap()).unwrap().children == 0);
    }
}

#[test]
fn directories_list_sorted_filtered_and_paged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("list.zip");
    let mut members = vec![
        zip::Member::file("file10.txt", b"1234567890"),
        zip::Member::file("File2.txt", b"12"),
        zip::Member::file("file1.txt", b"1"),
        zip::Member::file("zdir/inner.txt", b"123"),
        zip::Member::file("adir/", b""),
    ];
    members[4].external = 0o40755 << 16;
    fs::write(&path, zip::build(&members, b"", b"")).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    let tree = index.tree();
    let names = |options: ListOptions| -> Vec<String> {
        tree.list(tree.root(), &options)
            .nodes
            .into_iter()
            .map(|node| node.name)
            .collect()
    };
    assert_eq!(
        names(ListOptions::new()),
        ["adir", "zdir", "file1.txt", "File2.txt", "file10.txt"]
    );
    assert_eq!(
        names(ListOptions::new().sort(SortBy::Size, true)),
        ["zdir", "adir", "file10.txt", "File2.txt", "file1.txt"]
    );
    let mut flat = ListOptions::new().sort(SortBy::Archive, false);
    flat.directories_first = false;
    assert_eq!(
        names(flat),
        ["file10.txt", "File2.txt", "file1.txt", "zdir", "adir"]
    );
    assert_eq!(
        names(ListOptions::new().filter("FILE1")),
        ["file1.txt", "file10.txt"]
    );
    let page = tree.list(tree.root(), &ListOptions::new().page(1, 2));
    assert_eq!(page.total, 5);
    let paged: Vec<_> = page.nodes.iter().map(|node| node.name.as_str()).collect();
    assert_eq!(paged, ["zdir", "file1.txt"]);
    assert_eq!(tree.list(NodeId(999), &ListOptions::new()).total, 0);

    // A node serializes for a GUI that talks JSON.
    let zdir = tree.node(tree.lookup("zdir").unwrap()).unwrap();
    let json = serde_json::to_value(&zdir).unwrap();
    assert_eq!(json["path"], "zdir");
    assert_eq!(json["kind"], "directory");
    assert_eq!(json["implicit"], true);
    assert_eq!(json["size"], 3);
    assert_eq!(json["packed_size"], 3);
    assert_eq!(json["unsafe_name"], serde_json::Value::Null);
}

const TEN_GB: u64 = 10 << 30;

/// A tar whose first member is 10 GB of zeros, written as a hole so the
/// test needs no disk space for it, followed by one small member.
fn sparse_tar(path: &Path) {
    let mut file = fs::File::create(path).unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_path("huge.bin").unwrap();
    header.set_size(TEN_GB);
    header.set_mode(0o644);
    header.set_cksum();
    file.write_all(header.as_bytes()).unwrap();
    file.set_len(512 + TEN_GB).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_path("after.txt").unwrap();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    file.write_all(header.as_bytes()).unwrap();
    file.write_all(&[b"after".as_slice(), &[0; 507], &[0; 1024]].concat())
        .unwrap();
}

/// A ZIP64 whose one member is 10 GB of stored zeros, as a hole.
fn sparse_zip(path: &Path) {
    let name = b"huge.bin";
    let mut file = fs::File::create(path).unwrap();
    let mut local = Vec::new();
    local.extend(0x0403_4b50u32.to_le_bytes());
    local.extend(45u16.to_le_bytes());
    local.extend([0; 4]); // flags, method: stored
    local.extend([0; 4]); // time, date
    local.extend(0u32.to_le_bytes()); // CRC: not checked by a preview
    local.extend(u32::MAX.to_le_bytes());
    local.extend(u32::MAX.to_le_bytes());
    local.extend((name.len() as u16).to_le_bytes());
    local.extend(20u16.to_le_bytes());
    local.extend(name);
    local.extend(zip::extra(
        1,
        &[TEN_GB.to_le_bytes(), TEN_GB.to_le_bytes()].concat(),
    ));
    file.write_all(&local).unwrap();
    let directory = local.len() as u64 + TEN_GB;
    file.set_len(directory).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    let mut central = Vec::new();
    central.extend(0x0201_4b50u32.to_le_bytes());
    central.extend(((3u16 << 8) | 45).to_le_bytes());
    central.extend(45u16.to_le_bytes());
    central.extend([0; 8]);
    central.extend(0u32.to_le_bytes());
    central.extend(u32::MAX.to_le_bytes());
    central.extend(u32::MAX.to_le_bytes());
    central.extend((name.len() as u16).to_le_bytes());
    central.extend(20u16.to_le_bytes());
    central.extend([0; 6]); // comment length, disk, internal attributes
    central.extend((0o100644u32 << 16).to_le_bytes());
    central.extend(0u32.to_le_bytes()); // local header offset
    central.extend(name);
    central.extend(zip::extra(
        1,
        &[TEN_GB.to_le_bytes(), TEN_GB.to_le_bytes()].concat(),
    ));
    let end64 = directory + central.len() as u64;
    let mut trailer = central.clone();
    trailer.extend(0x0606_4b50u32.to_le_bytes());
    trailer.extend(44u64.to_le_bytes());
    trailer.extend(45u16.to_le_bytes());
    trailer.extend(45u16.to_le_bytes());
    trailer.extend([0; 8]);
    trailer.extend(1u64.to_le_bytes());
    trailer.extend(1u64.to_le_bytes());
    trailer.extend((central.len() as u64).to_le_bytes());
    trailer.extend(directory.to_le_bytes());
    trailer.extend(0x0706_4b50u32.to_le_bytes());
    trailer.extend(0u32.to_le_bytes());
    trailer.extend(end64.to_le_bytes());
    trailer.extend(1u32.to_le_bytes());
    trailer.extend(0x0605_4b50u32.to_le_bytes());
    trailer.extend([0; 4]);
    trailer.extend(1u16.to_le_bytes());
    trailer.extend(1u16.to_le_bytes());
    trailer.extend((central.len() as u32).to_le_bytes());
    trailer.extend(u32::MAX.to_le_bytes());
    trailer.extend(0u16.to_le_bytes());
    file.write_all(&trailer).unwrap();
}

#[test]
fn previewing_a_10_gb_member_reads_only_its_start() {
    let dir = tempfile::tempdir().unwrap();
    for (name, write) in [
        ("huge.tar", sparse_tar as fn(&Path)),
        ("huge.zip", sparse_zip as fn(&Path)),
    ] {
        let path = dir.path().join(name);
        write(&path);
        let index = ArchiveIndex::open(&path).unwrap();
        let names: Vec<_> = index
            .entries()
            .map(|entry| (entry.name, entry.size))
            .collect();
        let huge = index
            .entries()
            .find(|entry| entry.name == "huge.bin")
            .unwrap_or_else(|| panic!("{name}: {names:?}"));
        assert_eq!(huge.size, TEN_GB, "{name}");
        assert_eq!(index.access(huge.id).unwrap(), Access::Direct, "{name}");
        // Reading 10 GB would take seconds; one 64 KiB read does not.
        let started = std::time::Instant::now();
        let preview = index.preview(huge.id, 64 * 1024).unwrap();
        assert_eq!(preview.len(), 64 * 1024);
        assert!(preview.iter().all(|&byte| byte == 0));
        let mut reader = index.read(huge.id).unwrap();
        assert_eq!(reader.seek(SeekFrom::End(-4)).unwrap(), TEN_GB - 4);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, [0; 4]);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "{name}: {elapsed:?}"
        );
    }
    let index = ArchiveIndex::open(dir.path().join("huge.tar")).unwrap();
    let after = index
        .entries()
        .find(|entry| entry.name == "after.txt")
        .unwrap();
    assert_eq!(index.preview(after.id, 100).unwrap(), b"after");
}

#[test]
fn access_says_up_front_what_reaching_a_member_costs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.zip");
    let mut deflated = zip::Member::file("deflated.txt", &[b'x'; 10_000]);
    deflated.method = 8;
    let mut directory = zip::Member::file("dir/", b"");
    directory.external = 0o40755 << 16;
    let members = [
        zip::Member::file("stored.txt", b"stored"),
        deflated,
        directory,
    ];
    fs::write(&path, zip::build(&members, b"", b"")).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(index.access(EntryId(0)).unwrap(), Access::Direct);
    let packed = index.entry(EntryId(1)).unwrap().packed_size;
    assert!(packed.unwrap() < 10_000);
    assert_eq!(
        index.access(EntryId(1)).unwrap(),
        Access::Decoded { packed }
    );
    assert_eq!(
        index.access(EntryId(2)).unwrap_err().kind(),
        &ErrorKind::InvalidRequest
    );

    // A compressed tar decodes everything before a member first.
    let source = dir.path().join("src");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("a.txt"), vec![b'a'; 3000]).unwrap();
    fs::write(source.join("b.txt"), b"bee").unwrap();
    let create = |archive: &Path| {
        Engine::new()
            .run(Request::Create(Create {
                archive: archive.to_owned(),
                sources: vec![source.join("a.txt"), source.join("b.txt")],
                format: None,
                level: None,
                overwrite: false,
            }))
            .into_outcome()
            .unwrap();
    };
    let archive = dir.path().join("t.tar.gz");
    create(&archive);
    let index = ArchiveIndex::open(&archive).unwrap();
    let b = index
        .entries()
        .find(|entry| entry.name.ends_with("b.txt"))
        .unwrap();
    match index.access(b.id).unwrap() {
        Access::AfterOthers { before, exact } => {
            assert!(exact);
            // Its header comes after a's header and 3000 bytes of data.
            assert!(before >= 512 + 3000, "{before}");
        }
        other => panic!("{other:?}"),
    }

    // 7z gives an upper bound: the contents of every file before it.
    let archive = dir.path().join("t.7z");
    create(&archive);
    let index = ArchiveIndex::open(&archive).unwrap();
    let files: Vec<_> = index
        .entries()
        .filter(|entry| entry.kind == EntryKind::File)
        .collect();
    let last = files.last().unwrap();
    let expected: u64 = files[..files.len() - 1]
        .iter()
        .map(|entry| entry.size)
        .sum();
    assert_eq!(
        index.access(last.id).unwrap(),
        Access::AfterOthers {
            before: expected,
            exact: false
        }
    );
    let json = serde_json::to_value(index.access(last.id).unwrap()).unwrap();
    assert_eq!(json["access"], "after_others");
}

#[test]
fn decoded_members_seek_forward_and_keep_their_checks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deflate.zip");
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 97) as u8).collect();
    let mut member = zip::Member::file("data.bin", &data);
    member.method = 8;
    fs::write(&path, zip::build(&[member], b"", b"")).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    let mut reader = index.read(EntryId(0)).unwrap();
    assert!(!reader.is_direct());
    assert_eq!(reader.seek(SeekFrom::Start(50_000)).unwrap(), 50_000);
    let mut four = [0; 4];
    reader.read_exact(&mut four).unwrap();
    assert_eq!(four, data[50_000..50_004]);
    let error = reader.seek(SeekFrom::Start(10)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    // A forward seek decodes what it skips, so the CRC is still checked.
    reader.seek(SeekFrom::Current(10)).unwrap();
    std::io::copy(&mut reader, &mut std::io::sink()).unwrap();

    // A damaged stored member: a seek and partial read do not check the
    // CRC, a seek back to the start and a full read do.
    let mut stored = zip::build(&[zip::Member::file("s.txt", b"0123456789")], b"", b"");
    let at = stored.windows(10).position(|w| w == b"0123456789").unwrap();
    stored[at + 9] = b'X';
    fs::write(&path, &stored).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    let mut reader = index.read(EntryId(0)).unwrap();
    reader.seek(SeekFrom::Start(5)).unwrap();
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "5678X");
    reader.seek(SeekFrom::Start(0)).unwrap();
    let error = reader.read_to_end(&mut Vec::new()).unwrap_err();
    assert!(error.to_string().contains("CRC"), "{error}");
}

#[test]
fn temporary_copies_are_removed_on_drop_on_cancel_and_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.zip");
    let mut member = zip::Member::file("docs/report final.txt", b"contents");
    member.dos = ((45 << 9) | (6 << 5) | 15, (12 << 11) | (30 << 5));
    let big = zip::Member::file("big.bin", &vec![7; 1 << 20]);
    fs::write(&path, zip::build(&[member, big], b"", b"")).unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    let root = dir.path().join("temp");

    // A crashed process's session: its lock file is held by nobody. A
    // live one's lock is held, here by this test.
    let crashed = root.join("session-crashed");
    fs::create_dir_all(&crashed).unwrap();
    fs::write(crashed.join("lock"), b"").unwrap();
    fs::write(crashed.join("left.txt"), b"left behind").unwrap();
    let live = root.join("session-live");
    fs::create_dir_all(&live).unwrap();
    let held = fs::File::create(live.join("lock")).unwrap();
    // SAFETY: flock only reads the descriptor `held` keeps open.
    assert_eq!(
        unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&held),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        },
        0
    );

    let engine = Engine::with_temp_area(TempArea::new(&root));
    let copy = index
        .extract_to_temp(EntryId(0), engine.temp_area())
        .unwrap();
    assert!(!crashed.exists(), "the crashed session is swept");
    assert!(live.exists(), "a live session is left alone");
    assert_eq!(copy.path().file_name().unwrap(), "report final.txt");
    assert_eq!(fs::read(copy.path()).unwrap(), b"contents");
    let modified = index.entry(EntryId(0)).unwrap().modified.unwrap();
    let on_disk = fs::metadata(copy.path())
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    assert_eq!(on_disk.as_secs() as i64, modified.seconds);
    let session = copy.path().parent().unwrap().parent().unwrap().to_owned();
    assert!(session.starts_with(&root));

    let kept = copy.path().to_owned();
    drop(copy);
    assert!(!kept.exists());
    assert!(!kept.parent().unwrap().exists());

    // Cancelled: nothing is left but the session's lock.
    let token = CancelToken::new();
    token.cancel();
    let error = cancel::scope(&token, || {
        index.extract_to_temp(EntryId(1), engine.temp_area())
    })
    .unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::Cancelled);
    let left: Vec<_> = fs::read_dir(&session)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["lock"]);

    // The session goes with the engine once no copy is in use.
    let copy = index
        .extract_to_temp(EntryId(1), engine.temp_area())
        .unwrap();
    drop(engine);
    assert!(copy.path().exists(), "a copy in use outlives the engine");
    drop(copy);
    assert!(!session.exists());
    assert!(live.exists());
}

#[test]
fn archive_info_for_every_format() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("a.txt"), vec![b'a'; 30_000]).unwrap();
    fs::write(source.join("sub/b.txt"), b"bee").unwrap();
    let create = |name: &str, sources: Vec<PathBuf>| {
        let archive = dir.path().join(name);
        Engine::new()
            .run(Request::Create(Create {
                archive: archive.clone(),
                sources,
                format: None,
                level: None,
                overwrite: false,
            }))
            .into_outcome()
            .unwrap();
        ArchiveIndex::open(&archive).unwrap().info()
    };
    for (name, format_name, solid) in [
        ("x.tar", "tar", Some(false)),
        ("x.tar.gz", "tar.gz", Some(true)),
        ("x.zip", "ZIP", Some(false)),
        ("x.7z", "7z", Some(true)),
    ] {
        let info = create(name, vec![source.clone()]);
        assert_eq!(info.format_name, format_name);
        assert_eq!(info.solid, solid, "{name}");
        assert_eq!(
            (info.entries, info.files, info.directories),
            (4, 2, 2),
            "{name}"
        );
        assert_eq!(info.unpacked_size, 30_003, "{name}");
        assert_eq!(info.archive_size, fs::metadata(&info.path).unwrap().len());
        let ratio = info.ratio.unwrap();
        assert!((ratio - info.archive_size as f64 / 30_003.0).abs() < 1e-12);
        assert_eq!(info.packed_size.is_some(), name.ends_with(".zip"), "{name}");
        assert!(!info.encrypted_headers && info.encrypted_entries == 0);
        assert!(!info.multi_volume);
    }
    // One file in a 7z is one folder: not solid.
    assert_eq!(
        create("one.7z", vec![source.join("a.txt")]).solid,
        Some(false)
    );

    // A ZIP's comment and creator, and a self-extractor's stub.
    let path = dir.path().join("rich.zip");
    fs::write(&path, rich_zip()).unwrap();
    let info = ArchiveIndex::open(&path).unwrap().info();
    assert_eq!(info.comment.as_deref(), Some("archive comment"));
    assert_eq!(info.creator.as_deref(), Some("Unix, ZIP 3.0"));
    assert_eq!(info.encrypted_entries, 1);
    assert_eq!(info.prefix, 0);
    let stub = b"MZ self-extractor stub".repeat(10);
    let path = dir.path().join("sfx.exe");
    fs::write(
        &path,
        zip::build(&[zip::Member::file("a", b"a")], b"", &stub),
    )
    .unwrap();
    let info = ArchiveIndex::open(&path).unwrap().info();
    assert_eq!(info.prefix, stub.len() as u64);
    assert_eq!(info.format_name, "ZIP (self-extracting)");

    for (name, format_name, encrypted) in [
        ("rar4.rar", "RAR", 0),
        ("rar5.rar", "RAR5", 0),
        ("rar4-encrypted.rar", "RAR", 2),
    ] {
        let info = ArchiveIndex::open(rar_fixture(name)).unwrap().info();
        assert_eq!(info.format_name, format_name);
        assert_eq!(info.solid, Some(false), "{name}");
        assert_eq!(info.encrypted_entries, encrypted, "{name}");
    }

    // Archive facts survive the cache.
    let options = OpenOptions::new().cache(IndexCache::new(dir.path().join("cache")));
    let archive = dir.path().join("x.7z");
    let first = ArchiveIndex::open_with(&archive, &options).unwrap();
    let again = ArchiveIndex::open_with(&archive, &options).unwrap();
    assert!(again.is_cached());
    assert_eq!(first.info(), again.info());
    let json = serde_json::to_value(again.info()).unwrap();
    assert_eq!(json["solid"], true);
    assert_eq!(json["format_name"], "7z");
}

/// Two names: their bytes in an archive, and as text.
type Names = [(&'static [u8], &'static str); 2];

/// Names as old archivers stored them, without the UTF-8 flag: two per
/// code page, the second in a directory.
const LEGACY_NAMES: [(&str, Names); 4] = [
    (
        "cp437",
        [
            (b"Caf\x82 Men\x81.txt", "Café Menü.txt"),
            (b"Gr\x94\xe1e/\x9abersicht.pdf", "Größe/Übersicht.pdf"),
        ],
    ),
    (
        "cp866",
        [
            (
                b"\x8e\xe2\xe7\xf1\xe2 \xa7\xa0 \xa3\xae\xa4.txt",
                "Отчёт за год.txt",
            ),
            (
                b"\x84\xae\xaa\xe3\xac\xa5\xad\xe2\xeb/\xaf\xab\xa0\xad.xlsx",
                "Документы/план.xlsx",
            ),
        ],
    ),
    (
        "shift_jis",
        [
            (
                b"\x93\xfa\x96{\x8c\xea\x82\xcc\x83t\x83@\x83C\x83\x8b.txt",
                "日本語のファイル.txt",
            ),
            (b"\x8e\xca\x90^/\x97\xb7\x8ds.jpg", "写真/旅行.jpg"),
        ],
    ),
    (
        "gbk",
        [
            (
                b"\xd6\xd0\xce\xc4\xce\xc4\xbc\xfe\xc3\xfb.txt",
                "中文文件名.txt",
            ),
            (b"\xd5\xd5\xc6\xac/\xc2\xc3\xd0\xd0.jpg", "照片/旅行.jpg"),
        ],
    ),
];

fn legacy_zip(names: &[(&[u8], &str)]) -> Vec<u8> {
    let members: Vec<_> = names
        .iter()
        .map(|(raw, _)| {
            let mut member = zip::Member::file("x", b"data");
            member.name = raw.to_vec();
            member.made_by = 20; // MS-DOS
            member
        })
        .collect();
    zip::build(&members, b"", b"")
}

#[test]
fn legacy_names_are_guessed_and_can_be_overridden() {
    let dir = tempfile::tempdir().unwrap();
    for (label, names) in LEGACY_NAMES {
        let path = dir.path().join(format!("{label}.zip"));
        fs::write(&path, legacy_zip(&names)).unwrap();
        let mut index = ArchiveIndex::open(&path).unwrap();
        let guessed = index.name_encoding();
        assert!(!guessed.overridden);
        assert!(guessed.confidence > 0.5, "{label}: {guessed:?}");
        assert_eq!(
            serde_json::to_value(guessed.encoding).unwrap(),
            label,
            "{label}"
        );
        let decoded: Vec<_> = index.entries().map(|entry| entry.name).collect();
        let expected: Vec<_> = names.iter().map(|(_, name)| name.to_string()).collect();
        assert_eq!(decoded, expected);
        // Raw bytes stay exact.
        assert_eq!(index.entry(EntryId(0)).unwrap().raw_name, names[0].0);
        // The tree uses the decoded names.
        let tree = index.tree();
        assert!(tree.lookup(names[1].1).is_some(), "{label}");

        // Choosing another encoding re-renders without reading the file:
        // even with the archive gone.
        fs::remove_file(&path).unwrap();
        index.set_name_encoding(Some(Encoding::Cp437));
        let choice = index.name_encoding();
        assert!(choice.overridden);
        assert_eq!(choice.encoding, Encoding::Cp437);
        let first = index.entry(EntryId(0)).unwrap().name;
        assert_eq!(first == names[0].1, label == "cp437", "{label}: {first}");
        assert!(index.tree().lookup(&first).is_some());
        index.set_name_encoding(None);
        assert_eq!(index.entry(EntryId(0)).unwrap().name, names[0].1);
        assert_eq!(index.name_encoding(), guessed);
    }

    // A UTF-8-flagged name stays UTF-8 whatever the choice.
    let path = dir.path().join("flagged.zip");
    let mut flagged = zip::Member::file("naïve café.txt", b"x");
    flagged.flags = 0x800;
    let legacy = zip::Member {
        name: b"Caf\x82.txt".to_vec(),
        ..zip::Member::file("x", b"y")
    };
    fs::write(&path, zip::build(&[flagged, legacy], b"", b"")).unwrap();
    let mut index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(index.name_encoding().encoding, Encoding::Cp437);
    index.set_name_encoding(Some(Encoding::ShiftJis));
    assert_eq!(index.entry(EntryId(0)).unwrap().name, "naïve café.txt");

    // UTF-8 names without the flag, as many tools write them, are UTF-8
    // for sure.
    let path = dir.path().join("unflagged.zip");
    fs::write(
        &path,
        zip::build(&[zip::Member::file("naïve café.txt", b"x")], b"", b""),
    )
    .unwrap();
    let index = ArchiveIndex::open(&path).unwrap();
    assert_eq!(index.name_encoding().encoding, Encoding::Utf8);
    assert_eq!(index.name_encoding().confidence, 1.0);
    assert_eq!(index.entry(EntryId(0)).unwrap().name, "naïve café.txt");
    assert_eq!(Encoding::ALL.len(), 5);
}

#[test]
fn probing_tells_archives_compressed_files_and_disk_images_apart() {
    use xc_core::browse::{FormatInfo, ProbeKind, probe};
    use xc_core::job::Compress;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("src");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("a.txt"), b"hello ".repeat(2000)).unwrap();
    let engine = Engine::new();
    for name in [
        "x.tar",
        "x.tar.gz",
        "x.tar.xz",
        "x.tar.zst",
        "x.tar.bz2",
        "x.zip",
        "x.7z",
    ] {
        engine
            .run(Request::Create(Create {
                archive: root.join(name),
                sources: vec![source.clone()],
                format: None,
                level: None,
                overwrite: false,
            }))
            .into_outcome()
            .unwrap();
    }
    for name in ["a.txt.gz", "a.txt.xz", "a.txt.zst", "a.txt.bz2"] {
        engine
            .run(Request::Compress(Compress {
                input: source.join("a.txt"),
                output: root.join(name),
                format: None,
                level: None,
                overwrite: false,
            }))
            .into_outcome()
            .unwrap();
    }
    // bzip2 decodes nothing until a whole block is in: with 4 KiB of an
    // incompressible tar, only the name can say it is a tar.
    let noise = root.join("noise");
    fs::create_dir(&noise).unwrap();
    let mut state = 1u32;
    let random: Vec<u8> = (0..50_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    fs::write(noise.join("random.bin"), random).unwrap();
    engine
        .run(Request::Create(Create {
            archive: root.join("big.tar.bz2"),
            sources: vec![noise],
            format: None,
            level: None,
            overwrite: false,
        }))
        .into_outcome()
        .unwrap();
    fs::copy(root.join("big.tar.bz2"), root.join("mystery.bz2")).unwrap();
    let stub = b"MZ"
        .iter()
        .copied()
        .chain([0x90; 5000])
        .collect::<Vec<_>>();
    fs::write(
        root.join("setup.exe"),
        zip::build(&[zip::Member::file("a", b"a")], b"", &stub),
    )
    .unwrap();
    let mut iso = vec![0; 64 * 1024];
    iso[32 * 1024 + 1..32 * 1024 + 6].copy_from_slice(b"CD001");
    fs::write(root.join("disc.iso"), iso).unwrap();
    fs::write(root.join("vm.qcow2"), b"QFI\xfb\0\0\0\x03 and the rest").unwrap();
    let mut dmg = vec![0; 10_000];
    dmg[10_000 - 512..10_000 - 508].copy_from_slice(b"koly");
    fs::write(root.join("app.dmg"), dmg).unwrap();
    fs::write(root.join("notes.txt"), "just some text\n".repeat(500)).unwrap();
    fs::write(root.join("empty"), b"").unwrap();

    let summary = |info: Option<FormatInfo>| {
        info.map(|info| (info.kind, info.name, info.format, info.filter, info.by_name))
    };
    let archive = |name: &str, format| {
        Some((
            ProbeKind::Archive,
            name.to_owned(),
            Some(format),
            None,
            false,
        ))
    };
    let single = |name: &str, filter| {
        Some((
            ProbeKind::Compressed,
            name.to_owned(),
            None,
            Some(filter),
            false,
        ))
    };
    let disk = |name: &str| Some((ProbeKind::DiskImage, name.to_owned(), None, None, false));
    let cases = [
        ("x.tar", archive("tar", Format::Tar(Filter::None))),
        ("x.tar.gz", archive("tar.gz", Format::Tar(Filter::Gzip))),
        ("x.tar.xz", archive("tar.xz", Format::Tar(Filter::Xz))),
        ("x.tar.zst", archive("tar.zst", Format::Tar(Filter::Zstd))),
        ("x.tar.bz2", archive("tar.bz2", Format::Tar(Filter::Bzip2))),
        (
            "big.tar.bz2",
            Some((
                ProbeKind::Archive,
                "tar.bz2".to_owned(),
                Some(Format::Tar(Filter::Bzip2)),
                None,
                true,
            )),
        ),
        ("x.zip", archive("ZIP", Format::Zip)),
        ("x.7z", archive("7z", Format::SevenZip)),
        ("a.txt.gz", single("gzip", Filter::Gzip)),
        ("a.txt.xz", single("xz", Filter::Xz)),
        ("a.txt.zst", single("Zstandard", Filter::Zstd)),
        ("a.txt.bz2", single("bzip2", Filter::Bzip2)),
        (
            "mystery.bz2",
            Some((
                ProbeKind::Compressed,
                "bzip2".to_owned(),
                None,
                Some(Filter::Bzip2),
                true,
            )),
        ),
        ("setup.exe", archive("ZIP", Format::Zip)),
        ("disc.iso", disk("ISO 9660")),
        ("vm.qcow2", disk("QCOW")),
        ("app.dmg", disk("Apple disk image")),
        ("notes.txt", None),
        ("empty", None),
        ("src", None),
        ("missing", None),
    ];
    for (name, expected) in &cases {
        assert_eq!(summary(probe(root.join(name))), *expected, "{name}");
    }
    let sfx = probe(root.join("setup.exe")).unwrap();
    assert_eq!(sfx.prefix, stub.len() as u64);
    assert_eq!(sfx.mime, "application/zip");
    assert_eq!(sfx.icon, "package-x-generic");
    let tgz = probe(root.join("x.tar.gz")).unwrap();
    assert_eq!(tgz.mime, "application/x-compressed-tar");
    let json = serde_json::to_value(&tgz).unwrap();
    assert_eq!(json["kind"], "archive");

    // 10,000 files, a mix of all of the above, in under a second.
    let many = root.join("many");
    fs::create_dir(&many).unwrap();
    let files: Vec<_> = cases
        .iter()
        .filter(|(name, _)| root.join(name).is_file())
        .collect();
    let mut paths = Vec::new();
    for n in 0..10_000 {
        let (name, _) = files[n % files.len()];
        let path = many.join(format!("{n:05}-{name}"));
        fs::copy(root.join(name), &path).unwrap();
        paths.push(path);
    }
    let started = std::time::Instant::now();
    let found = paths.iter().filter_map(probe).count();
    let elapsed = started.elapsed();
    assert!(found > 7_000, "{found}");
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "probing 10,000 files took {elapsed:?}"
    );
}

/// Every file left in `root`, a temp area, other than session locks.
fn spooled_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name() != Some("lock".as_ref()) {
                found.push(path);
            }
        }
    }
    found
}

/// outer.zip holds middle.tar twice, stored and deflated; middle.tar holds
/// inner.tar.gz; inner.tar.gz holds innermost.zip, which holds a secret.
fn nested_fixture(root: &Path) -> PathBuf {
    let engine = Engine::new();
    let make = |archive: &Path, sources: Vec<PathBuf>| {
        engine
            .run(Request::Create(Create {
                archive: archive.to_owned(),
                sources,
                format: None,
                level: None,
                overwrite: false,
            }))
            .into_outcome()
            .unwrap();
    };
    let level3 = root.join("l3");
    fs::create_dir_all(&level3).unwrap();
    fs::write(
        level3.join("innermost.zip"),
        zip::build(
            &[zip::Member::file("deep/secret.txt", b"found me")],
            b"",
            b"",
        ),
    )
    .unwrap();
    fs::write(level3.join("padding.bin"), vec![9; 200_000]).unwrap();
    let level2 = root.join("l2");
    fs::create_dir_all(&level2).unwrap();
    make(
        &level2.join("inner.tar.gz"),
        vec![level3.join("padding.bin"), level3.join("innermost.zip")],
    );
    let middle = root.join("middle.tar");
    make(&middle, vec![level2.join("inner.tar.gz")]);
    let middle = fs::read(middle).unwrap();
    let stored = zip::Member::file("middle.tar", &middle);
    let mut deflated = zip::Member::file("packed/middle.tar", &middle);
    deflated.method = 8;
    let outer = root.join("outer.zip");
    fs::write(&outer, zip::build(&[stored, deflated], b"", b"")).unwrap();
    outer
}

fn find(index: &ArchiveIndex, suffix: &str) -> EntryId {
    index
        .entries()
        .find(|entry| entry.name.ends_with(suffix))
        .unwrap_or_else(|| panic!("no {suffix} in {}", index.path().display()))
        .id
}

#[test]
fn archives_open_three_levels_deep_and_their_spools_go_with_them() {
    let dir = tempfile::tempdir().unwrap();
    let outer = nested_fixture(dir.path());
    let temp = dir.path().join("temp");
    let area = TempArea::new(&temp);
    let options = OpenOptions::new();

    let level0 = ArchiveIndex::open(&outer).unwrap();
    // Stored in the ZIP: read in place, nothing spooled.
    let level1 = level0
        .open_member(find(&level0, "middle.tar"), &area, &options)
        .unwrap();
    assert_eq!(level1.depth(), 1);
    assert_eq!(level1.format(), Format::Tar(Filter::None));
    assert!(spooled_files(&temp).is_empty());
    assert_eq!(level1.path(), outer.join("middle.tar"));
    // A plain tar member: in place again.
    let level2 = level1
        .open_member(find(&level1, "inner.tar.gz"), &area, &options)
        .unwrap();
    assert_eq!(level2.format(), Format::Tar(Filter::Gzip));
    assert!(spooled_files(&temp).is_empty());
    // Inside a compressed tar: spooled.
    let level3 = level2
        .open_member(find(&level2, "innermost.zip"), &area, &options)
        .unwrap();
    assert_eq!(level3.depth(), 3);
    assert_eq!(spooled_files(&temp).len(), 1);
    let mut secret = String::new();
    level3
        .read(find(&level3, "secret.txt"))
        .unwrap()
        .read_to_string(&mut secret)
        .unwrap();
    assert_eq!(secret, "found me");

    // A deflated member is spooled too.
    let packed = level0
        .open_member(find(&level0, "packed/middle.tar"), &area, &options)
        .unwrap();
    assert_eq!(spooled_files(&temp).len(), 2);
    assert_eq!(packed.len(), level1.len());

    drop(level3);
    assert_eq!(spooled_files(&temp).len(), 1);
    drop(packed);
    assert!(spooled_files(&temp).is_empty());

    // Opening something that is not an archive fails, and leaves nothing.
    let error = level2
        .open_member(find(&level2, "padding.bin"), &area, &options)
        .unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::NotAnArchive);
    assert!(spooled_files(&temp).is_empty());
}

#[test]
fn nesting_limits_and_cancelling_leave_no_spools() {
    let dir = tempfile::tempdir().unwrap();
    let outer = nested_fixture(dir.path());
    let temp = dir.path().join("temp");
    let area = TempArea::new(&temp);
    let any = OpenOptions::new();

    // Depth: one level below the outermost only.
    let shallow = ArchiveIndex::open_with(&outer, &OpenOptions::new().nesting(1, 1 << 30)).unwrap();
    let level1 = shallow
        .open_member(find(&shallow, "middle.tar"), &area, &any)
        .unwrap();
    let error = level1
        .open_member(find(&level1, "inner.tar.gz"), &area, &any)
        .unwrap_err();
    assert!(
        matches!(error.kind(), ErrorKind::LimitExceeded { limit } if limit == "nesting depth"),
        "{error:?}"
    );

    // Spool space: the deflated middle.tar is bigger than 1,000 bytes.
    let tight = ArchiveIndex::open_with(&outer, &OpenOptions::new().nesting(8, 1_000)).unwrap();
    let error = tight
        .open_member(find(&tight, "packed/middle.tar"), &area, &any)
        .unwrap_err();
    assert!(
        matches!(error.kind(), ErrorKind::LimitExceeded { limit } if limit == "temporary space"),
        "{error:?}"
    );
    assert!(spooled_files(&temp).is_empty());
    // The failed copy gave its space back: a stored member still opens.
    tight
        .open_member(find(&tight, "middle.tar"), &area, &any)
        .unwrap();

    // Cancelled while spooling: nothing is left.
    let index = ArchiveIndex::open(&outer).unwrap();
    let token = CancelToken::new();
    token.cancel();
    let error = cancel::scope(&token, || {
        index.open_member(find(&index, "packed/middle.tar"), &area, &any)
    })
    .unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::Cancelled);
    assert!(spooled_files(&temp).is_empty());
}
