use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::tempdir;

const XC: &str = env!("CARGO_BIN_EXE_xc");
const XCT: &str = env!("CARGO_BIN_EXE_xct");

fn cmd(dir: &Path, exe: &str, args: &[&str], input: Option<&[u8]>) -> Output {
    let mut command = Command::new(exe);
    command
        .args(args)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env_remove("TAR_OPTIONS")
        .current_dir(dir);
    run_command(command, input)
}

fn run_command(mut command: Command, input: Option<&[u8]>) -> Output {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{command:?}: {error}"));
    if let Some(input) = input {
        let mut stdin = child.stdin.take().unwrap();
        return std::thread::scope(|scope| {
            let send = scope.spawn(move || stdin.write_all(input));
            let output = child.wait_with_output().unwrap();
            if let Err(error) = send.join().unwrap() {
                // Archive readers can finish at their end marker or reject
                // an option without reading the entire input stream.
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            }
            output
        });
    }
    child.wait_with_output().unwrap()
}

fn console_command(dir: &Path, exe: &str, args: &[&str], input: &[u8]) -> (i32, Vec<u8>) {
    use std::io::{Read, Seek};
    let mut console = tempfile::tempfile().unwrap();
    let mut child = Command::new(exe)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env_remove("TAR_OPTIONS")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(console.try_clone().unwrap()))
        .stderr(Stdio::from(console.try_clone().unwrap()))
        .spawn()
        .unwrap();
    if let Err(error) = child.stdin.take().unwrap().write_all(input) {
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }
    let status = child.wait().unwrap().code().unwrap();
    console.rewind().unwrap();
    let mut text = Vec::new();
    console.read_to_end(&mut text).unwrap();
    (status, text)
}

fn ok(dir: &Path, exe: &str, args: &[&str], input: Option<&[u8]>) -> Output {
    let output = cmd(dir, exe, args, input);
    assert!(
        output.status.success(),
        "{exe} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn present(exe: &str) -> bool {
    Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .is_ok()
}

#[test]
fn containers_roundtrip_unicode_links_and_empty_directories() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/empty")).unwrap();
    fs::write(root.join("src/café"), b"text\0data").unwrap();
    symlink("café", root.join("src/link")).unwrap();
    for extension in ["tar", "tar.gz", "tar.bz2", "tar.xz", "tar.zst", "zip", "7z"] {
        let archive = format!("a.{extension}");
        let output = ok(root, XC, &["create", &archive, "src"], None);
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        let list = ok(root, XC, &["list", &archive], None);
        assert!(
            list.stdout
                .windows("src/café\n".len())
                .any(|s| s == "src/café\n".as_bytes())
        );
        let dest = format!("out-{extension}");
        ok(root, XC, &["extract", &archive, "-C", &dest], None);
        assert_eq!(
            fs::read(root.join(&dest).join("src/café")).unwrap(),
            b"text\0data"
        );
        assert!(root.join(&dest).join("src/empty").is_dir());
        assert_eq!(
            fs::read_link(root.join(&dest).join("src/link")).unwrap(),
            Path::new("café")
        );
    }
}

#[test]
fn tar_hardlinks_and_permissions_survive_roundtrip() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("d")).unwrap();
    fs::write(root.join("d/one"), b"hello").unwrap();
    fs::hard_link(root.join("d/one"), root.join("d/two")).unwrap();
    ok(root, XC, &["create", "a.tar", "d"], None);
    ok(root, XC, &["extract", "a.tar", "-C", "result"], None);
    assert_eq!(
        fs::metadata(root.join("result/d/one")).unwrap().ino(),
        fs::metadata(root.join("result/d/two")).unwrap().ino()
    );
}

#[test]
fn native_decoders_reject_truncated_frames_without_publishing() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let payload = b"decoder regression fixture\n".repeat(2048);
    fs::write(root.join("payload"), &payload).unwrap();
    for (codec, flag) in [("gz", "-z"), ("bz2", "-j"), ("xz", "-J"), ("zst", "--zstd")] {
        let raw = ok(
            root,
            XC,
            &[
                "--progress=never",
                "compress",
                "payload",
                "-",
                "--format",
                codec,
            ],
            None,
        )
        .stdout;
        let existing = root.join("existing");
        fs::write(&existing, b"previous contents").unwrap();
        let cut = &raw[..raw.len() - 1];
        let rejected = cmd(
            root,
            XC,
            &["decompress", "-", "existing", "--overwrite"],
            Some(cut),
        );
        assert_eq!(rejected.status.code(), Some(1), "{codec}");
        assert_eq!(
            fs::read(&existing).unwrap(),
            b"previous contents",
            "{codec}"
        );
        let rejected = cmd(root, XC, &["decompress", "-", "new-file"], Some(cut));
        assert_eq!(rejected.status.code(), Some(1), "{codec}");
        assert!(!root.join("new-file").exists(), "{codec}");

        let format = format!("tar.{codec}");
        let archive = ok(
            root,
            XC,
            &[
                "--progress=never",
                "create",
                "-",
                "--format",
                &format,
                "payload",
            ],
            None,
        )
        .stdout;
        // The decoded tar has its end blocks. The compressed footer is
        // nevertheless incomplete and must not be mistaken for success.
        let cut = &archive[..archive.len() - 1];
        assert_eq!(
            cmd(root, XC, &["list", "-"], Some(cut)).status.code(),
            Some(1),
            "{codec}"
        );
        assert_eq!(
            cmd(root, XCT, &["-t", flag, "-f", "-"], Some(cut))
                .status
                .code(),
            Some(2),
            "{codec}"
        );
    }

    // The CLI encoder doesn't enable Zstandard frame checksums. Use a
    // checksum-bearing frame to make an otherwise decodable footer fail.
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(&payload).unwrap();
    let mut frame = encoder.finish().unwrap();
    let checksum = frame.last_mut().unwrap();
    *checksum ^= 1;
    let rejected = cmd(root, XC, &["decompress", "-", "new-file"], Some(&frame));
    assert_eq!(rejected.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .to_ascii_lowercase()
            .contains("checksum")
    );
    assert!(!root.join("new-file").exists());
}

#[test]
fn native_decoder_limits_reject_large_windows_and_metadata_before_payloads() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    // XZ stream and block headers with valid CRCs. The LZMA2 dictionary
    // property 0x22 requests 512 MiB, above the 256 MiB decoder budget.
    let xz = b"\xfd7zXZ\0\0\x04\xe6\xd6\xb4\x46\x02\0\x21\x01\x22\0\0\0\x82\x40\xac\xdc";
    // Zstandard window descriptor 0x90 requests 256 MiB, above the 128
    // MiB budget, even though the actual final raw block is empty.
    let zst = b"\x28\xb5\x2f\xfd\0\x90\x01\0\0";
    for (header, flag, message) in [
        (xz.as_slice(), "-J", "memory limit"),
        (zst.as_slice(), "--zstd", "too much memory"),
    ] {
        let rejected = cmd(root, XC, &["decompress", "-", "output"], Some(header));
        assert_eq!(rejected.status.code(), Some(1), "{flag}");
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains(message),
            "{flag}"
        );
        assert!(!root.join("output").exists());
        let rejected = cmd(root, XCT, &["-t", flag, "-f", "-"], Some(header));
        assert_eq!(rejected.status.code(), Some(2), "{flag}");
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains(message),
            "{flag}"
        );
    }

    let mut metadata = tar::Header::new_ustar();
    metadata.set_path("PaxHeader").unwrap();
    metadata.set_mode(0o644);
    metadata.set_size(16 * 1024 * 1024 + 1);
    metadata.set_entry_type(tar::EntryType::XHeader);
    metadata.set_cksum();
    let archived = ok(
        root,
        XC,
        &["--progress=never", "compress", "-", "-", "--format", "zst"],
        Some(metadata.as_bytes()),
    );
    let rejected = cmd(root, XC, &["list", "-"], Some(&archived.stdout));
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("header exceeds 16 MiB"));
    assert!(rejected.stdout.is_empty());
}

#[test]
fn raw_streams_roundtrip_via_pipes_and_reference_codecs() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let input = b"Hello world with compressible text!".repeat(20);
    for (format, program) in [
        ("gz", "gzip"),
        ("bz2", "bzip2"),
        ("xz", "xz"),
        ("zst", "zstd"),
    ] {
        let encoded = ok(
            root,
            XC,
            &["compress", "-", "-", "--format", format],
            Some(&input),
        );
        let decoded = ok(root, XC, &["decompress", "-", "-"], Some(&encoded.stdout));
        assert_eq!(input, decoded.stdout);
        if present(program) {
            let decoded = ok(root, program, &["-dc"], Some(&encoded.stdout));
            assert_eq!(input, decoded.stdout);
            let encoded = ok(root, program, &["-c"], Some(&input));
            let decoded = ok(root, XC, &["decompress", "-", "-"], Some(&encoded.stdout));
            assert_eq!(input, decoded.stdout);
        } else {
            eprintln!("skipping external {program} interoperability");
        }
    }
}

#[cfg(not(feature = "experimental-bzip3"))]
#[test]
fn bzip3_reports_that_the_default_build_has_it_disabled() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let stream = b"BZ3v1\0\0\x10\0";
    for (args, input) in [
        (["compress", "-", "out.bz3"], b"data".as_slice()),
        (["decompress", "-", "out"], stream.as_slice()),
    ] {
        let result = cmd(root, XC, &args, Some(input));
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("--features experimental-bzip3"));
        assert!(!root.join(args[2]).exists());
    }
}

#[cfg(feature = "experimental-bzip3")]
#[test]
fn bzip3_raw_roundtrips_empty_and_multiple_blocks() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mib = 1024 * 1024;
    let mut payload = vec![b'a'; mib];
    payload.extend((0..mib).map(|i| (i % 251) as u8));
    payload.extend_from_slice(b"small final block\0");
    for input in [&[][..], b"literal\0", &payload] {
        let stream = ok(
            root,
            XC,
            &["compress", "-", "-", "--format=bzip3", "--level=1"],
            Some(input),
        )
        .stdout;
        assert_eq!(&stream[..9], b"BZ3v1\0\0\x10\0");
        let mut remaining = &stream[9..];
        let mut block_sizes = Vec::new();
        while !remaining.is_empty() {
            let encoded = u32::from_le_bytes(remaining[..4].try_into().unwrap()) as usize;
            block_sizes.push(u32::from_le_bytes(remaining[4..8].try_into().unwrap()) as usize);
            remaining = &remaining[8 + encoded..];
        }
        assert_eq!(
            block_sizes,
            input.chunks(mib).map(<[u8]>::len).collect::<Vec<_>>()
        );
        let output = ok(root, XC, &["decompress", "-", "-"], Some(&stream));
        assert_eq!(output.stdout, input);
    }

    let stream = ok(root, XC, &["compress", "-", "raw.BZ3"], Some(b"raw"));
    assert!(stream.stdout.is_empty());
    assert_eq!(
        &fs::read(root.join("raw.BZ3")).unwrap()[..9],
        b"BZ3v1\0\0\0\x01"
    );
    assert_eq!(
        ok(root, XC, &["decompress", "raw.BZ3", "-"], None).stdout,
        b"raw"
    );
}

#[cfg(feature = "experimental-bzip3")]
#[test]
fn bzip3_tar_supports_suffixes_pipes_and_content_detection() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("payload"), b"tar member\0").unwrap();
    for archive in ["archive.tar.bz3", "archive.TBZ3"] {
        ok(root, XC, &["create", archive, "--level=1", "payload"], None);
        assert_eq!(ok(root, XC, &["list", archive], None).stdout, b"payload\n");
    }
    fs::rename(root.join("archive.TBZ3"), root.join("mislabeled.gz")).unwrap();
    assert_eq!(
        ok(root, XC, &["list", "mislabeled.gz"], None).stdout,
        b"payload\n"
    );
    assert_eq!(
        ok(root, XCT, &["-tf", "mislabeled.gz"], None).stdout,
        b"payload\n"
    );

    let stream = ok(
        root,
        XC,
        &["create", "-", "--format=tar.bz3", "--level=1", "payload"],
        None,
    )
    .stdout;
    assert_eq!(
        ok(root, XC, &["list", "-"], Some(&stream)).stdout,
        b"payload\n"
    );
    ok(root, XC, &["extract", "-", "-C", "restored"], Some(&stream));
    assert_eq!(
        fs::read(root.join("restored/payload")).unwrap(),
        b"tar member\0"
    );

    let mut truncated = stream;
    truncated.push(1); // A partial block header after a complete tar must still fail.
    let result = cmd(root, XC, &["list", "-"], Some(&truncated));
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("truncated bzip3 block header"));
}

#[cfg(feature = "experimental-bzip3")]
#[test]
fn bzip3_rejects_bad_blocks_without_publishing_output() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("out"), b"previous output").unwrap();
    let stream = ok(
        root,
        XC,
        &["compress", "-", "-", "--format=bz3", "--level=1"],
        Some(b"data"),
    )
    .stdout;
    let mut bad_crc = stream.clone();
    bad_crc[17] ^= 1;
    let mut oversized_block = stream.clone();
    oversized_block[5..9].copy_from_slice(&(33_u32 * 1024 * 1024).to_le_bytes());
    let mut invalid_length = stream.clone();
    invalid_length[9..13].copy_from_slice(&u32::MAX.to_le_bytes());
    for (damaged, message) in [
        (&stream[..8], "truncated bzip3 file header"),
        (&stream[..12], "truncated bzip3 block header"),
        (&stream[..stream.len() - 1], "truncated bzip3 block payload"),
        (&bad_crc, "CRC32 check failed"),
        (&oversized_block, "32 MiB decoder limit"),
        (&invalid_length, "invalid bzip3 block lengths"),
    ] {
        let result = cmd(
            root,
            XC,
            &["decompress", "-", "out", "--overwrite"],
            Some(damaged),
        );
        assert_eq!(result.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(message), "{stderr}");
        assert_eq!(fs::read(root.join("out")).unwrap(), b"previous output");
    }
    for level in ["--level=0", "--level=33"] {
        let result = cmd(
            root,
            XC,
            &["compress", "-", "bad.bz3", level],
            Some(b"data"),
        );
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("invalid compression level"));
        assert!(!root.join("bad.bz3").exists());
    }
}

#[cfg(feature = "experimental-bzip3")]
#[test]
fn bzip3_interoperates_with_upstream_cli() {
    if !present("bzip3") {
        eprintln!("skipping experimental bzip3 interoperability (bzip3 not installed)");
        return;
    }
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let payload = b"a longer payload for testing multiple bzip3 blocks\0".repeat(24_000);
    fs::write(root.join("payload"), &payload).unwrap();
    let tar = ok(root, XC, &["create", "-", "payload"], None).stdout;
    let sources = [
        (
            vec!["compress", "payload", "-", "--format=bz3", "--level=1"],
            payload.as_slice(),
        ),
        (
            vec!["create", "-", "--format=tar.bz3", "--level=1", "payload"],
            tar.as_slice(),
        ),
    ];
    for (args, plain) in sources {
        let xc = ok(root, XC, &args, None).stdout;
        assert_eq!(ok(root, "bzip3", &["-d", "-c"], Some(&xc)).stdout, plain);
        let reference = ok(root, "bzip3", &["-c", "-b", "1"], Some(plain)).stdout;
        assert_eq!(
            ok(root, XC, &["decompress", "-", "-"], Some(&reference)).stdout,
            plain
        );
        if args[0] == "create" {
            assert_eq!(
                ok(root, XC, &["list", "-"], Some(&reference)).stdout,
                b"payload\n"
            );
        }
    }
}

#[test]
fn progress_stays_off_stdout_and_reports_final_ratio() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("large"), vec![1; 1024 * 1024]).unwrap();
    fs::write(root.join("small"), vec![2; 512 * 1024]).unwrap();
    let stream = ok(
        root,
        XC,
        &[
            "create",
            "-",
            "--format",
            "tar.gz",
            "--progress=always",
            "large",
            "small",
        ],
        None,
    );
    assert!(stream.stdout.starts_with(&[0x1f, 0x8b]));
    let messages = String::from_utf8(stream.stderr).unwrap();
    let ratio = format!(
        "ratio {:.1}%",
        stream.stdout.len() as f64 * 100.0 / (1536.0 * 1024.0)
    );
    assert!(messages.contains("File "));
    assert!(messages.contains("Total "));
    assert!(messages.contains("MiB/s"));
    assert!(messages.lines().last().unwrap().ends_with(&ratio));
    let listed = ok(root, XC, &["list", "-"], Some(&stream.stdout));
    assert_eq!(listed.stdout, b"large\nsmall\n");
}

#[test]
fn archive_errors_do_not_publish_replacement() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("old.tar.gz"), b"keep this").unwrap();
    fs::write(root.join("src"), b"new bytes").unwrap();
    let out = cmd(
        root,
        XC,
        &["create", "old.tar.gz", "--overwrite", "--level=50", "src"],
        None,
    );
    assert!(!out.status.success());
    assert_eq!(fs::read(root.join("old.tar.gz")).unwrap(), b"keep this");
    let out = ok(
        root,
        XC,
        &["create", "-", "--format", "tar.gz", "src"],
        None,
    );
    let damaged = &out.stdout[..out.stdout.len() - 4];
    assert!(
        !cmd(root, XC, &["list", "-"], Some(damaged))
            .status
            .success()
    );
    assert!(
        !cmd(root, XC, &["decompress", "-", "new"], Some(damaged))
            .status
            .success()
    );
    assert!(!root.join("new").exists());
}

#[test]
fn an_existing_directory_link_does_not_escape_extraction() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("source/sub")).unwrap();
    fs::create_dir_all(root.join("dest/source")).unwrap();
    fs::create_dir(root.join("outside")).unwrap();
    symlink(root.join("outside"), root.join("dest/source/sub")).unwrap();
    fs::write(root.join("source/sub/file"), b"payload").unwrap();
    ok(root, XC, &["create", "a.tar", "source"], None);
    let result = cmd(
        root,
        XC,
        &["extract", "a.tar", "-C", "dest", "--overwrite"],
        None,
    );
    assert!(!result.status.success());
    assert!(!root.join("outside/file").exists());
}

#[test]
fn rarlab_and_xc_extract_each_others_rar5_archives() {
    if !present("rar") {
        eprintln!("skipping RARLAB write interoperability (rar not installed)");
        return;
    }
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("source/empty")).unwrap();
    // These names would have special meaning if passed to rar as arguments.
    let members = ["-switch", "@list", "with space", "café"];
    for member in members {
        fs::write(root.join("source").join(member), member).unwrap();
    }
    let rar = |args: &[&str]| {
        let output = Command::new("rar")
            .args(args)
            .current_dir(root)
            // RARLAB uses the process locale when converting native filenames.
            .env("LC_ALL", "C.UTF-8")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr),
        );
        output.stdout
    };
    ok(root, XC, &["create", "ours.rar", "source"], None);
    assert!(
        fs::read(root.join("ours.rar"))
            .unwrap()
            .starts_with(b"Rar!\x1a\x07\x01\x00")
    );
    rar(&["t", "ours.rar"]);
    fs::create_dir(root.join("rar-out")).unwrap();
    rar(&["x", "ours.rar", "rar-out/"]);
    rar(&["a", "reference.rar", "source"]);
    let sorted_names = |output: Vec<u8>| {
        let mut names = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|name| name.trim_end_matches('/').to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let expected = sorted_names(
        format!(
            "source\nsource/empty\n{}",
            members.map(|member| format!("source/{member}\n")).concat()
        )
        .into_bytes(),
    );
    for archive in ["ours.rar", "reference.rar"] {
        assert_eq!(sorted_names(rar(&["lb", archive])), expected);
        assert_eq!(
            sorted_names(ok(root, XC, &["list", archive], None).stdout),
            expected
        );
    }
    let stream = ok(root, XC, &["create", "-", "--format=rar", "source"], None);
    fs::write(root.join("piped.rar"), stream.stdout).unwrap();
    rar(&["t", "piped.rar"]);
    assert_eq!(sorted_names(rar(&["lb", "piped.rar"])), expected);
    ok(
        root,
        XC,
        &["extract", "reference.rar", "-C", "xc-out"],
        None,
    );
    for out in ["rar-out", "xc-out"] {
        let tree = root.join(out).join("source");
        assert!(tree.join("empty").is_dir());
        for member in members {
            let path = tree.join(member);
            assert_eq!(
                fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
                member.as_bytes()
            );
        }
    }
}

fn gnu_tar(dir: &Path) -> bool {
    if !present("tar") {
        return false;
    }
    cmd(dir, "tar", &["--version"], None)
        .stdout
        .starts_with(b"tar (GNU tar)")
}

fn same_tar_result(dir: &Path, args: &[&str]) {
    let want = cmd(dir, "tar", args, None);
    let got = cmd(dir, XCT, args, None);
    assert_same_tar_output(&want, &got, args);
}

fn assert_same_tar_output(want: &Output, got: &Output, args: &[&str]) {
    let mut stderr = String::new();
    for line in String::from_utf8_lossy(&want.stderr).split_inclusive('\n') {
        if let Some(message) = line.strip_prefix("tar: ") {
            stderr.push_str("xct: ");
            stderr.push_str(message);
        } else if line.starts_with('\x07') {
            stderr.push_str(&line.replace("and hit return: tar: ", "and hit return: xct: "));
        } else {
            stderr.push_str(line);
        }
    }
    let stderr = stderr.replace("'tar --", "'xct --");
    assert_eq!(got.status.code(), want.status.code(), "{args:?}");
    assert_eq!(got.stdout, want.stdout, "{args:?}");
    assert_eq!(String::from_utf8_lossy(&got.stderr), stderr, "{args:?}");
}

fn ordered_archive(path: &Path) {
    let mut tar = tar::Builder::new(fs::File::create(path).unwrap());
    for (i, name) in [
        "a", "a", "b", "d/", "d/sub", "c", "a", "b", "d/sub", "d/", "d/sub", "c", " space ",
        "-dash",
    ]
    .iter()
    .enumerate()
    {
        let mut header = tar::Header::new_gnu();
        let dir = name.ends_with('/');
        let body = if dir {
            Vec::new()
        } else {
            format!("{i}\n").into_bytes()
        };
        header.set_entry_type(if dir {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_mode(if dir { 0o755 } else { 0o644 });
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(body.len() as u64);
        tar.append_data(&mut header, name, &body[..]).unwrap();
    }
    tar.finish().unwrap();
}

#[test]
fn gnu_tar_same_order_selection() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    ordered_archive(&root.join("a.tar"));
    fs::write(root.join("names"), "c\n-T nested\n").unwrap();
    fs::write(root.join("nested"), "a\nd\n").unwrap();
    fs::write(root.join("names-nul"), b"c\0a\0d\0").unwrap();
    fs::write(root.join("mixed-list"), b"a\nb\0c\0").unwrap();
    fs::write(root.join("empty"), "").unwrap();
    fs::write(root.join("filters"), "--exclude=a\na\n").unwrap();
    fs::write(root.join("spaces"), " space \n").unwrap();
    fs::write(root.join("verbatim"), " space \n-dash\n").unwrap();
    fs::write(root.join("dirs"), "-C out1\nb\n-C ../out2\na\n").unwrap();
    for args in [
        &["-tsf", "a.tar", "a", "a", "b"][..],
        &["tsf", "a.tar", "b", "a"],
        &["--same-order", "-tf", "a.tar", "c", "a", "d"],
        &["--preserve-order", "-tf", "a.tar", "d", "c"],
        &["-s", "-tf", "a.tar", "a", "missing", "b"],
        &["-s", "-tf", "a.tar", "a", "missing///", "b/"],
        &["-s", "-tf", "a.tar", "a", "a", "a"],
        &["-s", "-tf", "a.tar", "", "b"],
        &["-s", "-tf", "a.tar"],
        &["-s", "-tf", "a.tar", "--exclude=b", "b", "a"],
        &["-s", "-tf", "a.tar", "--no-recursion", "d", "c"],
        &["-s", "-tf", "a.tar", "--wildcards", "[abd]", "c"],
        &["-s", "-tf", "a.tar", "a", "[bd]"],
        &["-s", "-tf", "a.tar", "--no-wildcards", "a", "[bd]"],
        &["-s", "-tf", "a.tar", "--occurrence=2", "a", "b"],
        &[
            "-s",
            "-tf",
            "a.tar",
            "--occurrence=1",
            "--exclude=a",
            "a",
            "b",
        ],
        &["-s", "-tf", "a.tar", "--occurrence=3", "a", "b"],
        &["-s", "-tf", "a.tar", "--occurrence=1", "d", "c"],
        &["-s", "-tf", "a.tar", "-K", "b"],
        &["-s", "-tf", "a.tar", "-K", "b", "c", "a"],
        &["-s", "-tf", "a.tar", "-T", "empty"],
        &["-s", "-tf", "a.tar", "--occurrence", "-T", "empty"],
        &["-tf", "a.tar", "-T", "names", "-s"],
        &["-s", "-tf", "a.tar", "--null", "-T", "names-nul"],
        &["-s", "-tf", "a.tar", "-T", "mixed-list"],
        &["-s", "-tf", "a.tar", "-T", "filters", "b"],
        &["-s", "-tf", "a.tar", "-T", "names", "-T", "names"],
        &["-s", "-tf", "a.tar", "-T", "absent-list"],
        &["-s", "-tf", "a.tar", "-T", "spaces"],
        &[
            "-s",
            "-tf",
            "a.tar",
            "--verbatim-files-from",
            "-T",
            "verbatim",
        ],
        &["-s", "-tf", "-", "-T", "-"],
        &["-s", "-tf", "a.tar", "-T", "-", "-T", "-"],
        &["-s", "-cf", "unused.tar", "a"],
        &["-s", "--delete", "-f", "a.tar", "a"],
        &["-s", "-g", "snapshot", "-tf", "a.tar"],
    ] {
        same_tar_result(root, args);
    }
    for (defaults, args) in [
        ("-s", &["-tf", "a.tar", "c", "a", "d"][..]),
        ("-s", &["-g", "snapshot", "-tf", "a.tar", "c", "a", "d"]),
        ("-g snapshot", &["-s", "-tf", "a.tar", "c", "a", "d"]),
    ] {
        let run = |exe| {
            Command::new(exe)
                .args(args)
                .current_dir(root)
                .env("LC_ALL", "C")
                .env("TAR_OPTIONS", defaults)
                .output()
                .unwrap()
        };
        assert_same_tar_output(&run("tar"), &run(XCT), args);
    }
    fs::write(root.join("create-source"), "source").unwrap();
    let create = Command::new(XCT)
        .args(["-cf", "new.tar", "create-source"])
        .current_dir(root)
        .env("TAR_OPTIONS", "-s")
        .output()
        .unwrap();
    assert!(create.status.success(), "{create:?}");

    let indexed = ok(
        root,
        XCT,
        &[
            "-s",
            "-tf",
            "a.tar",
            "--index-file=index",
            "--null",
            "-T",
            "names-nul",
        ],
        None,
    );
    assert!(indexed.stdout.is_empty());
    assert_eq!(
        fs::read(root.join("index")).unwrap(),
        b"c\na\nd/sub\nd/\nd/sub\n"
    );

    for exe in ["tar", XCT] {
        for name in ["out1", "out2"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        ok(root, exe, &["-sxf", "a.tar", "-T", "dirs"], None);
        assert_eq!(fs::read(root.join("out1/b")).unwrap(), b"2\n");
        assert_eq!(fs::read(root.join("out2/a")).unwrap(), b"6\n");
        same_tar_result(
            root,
            &["-sdf", "a.tar", "-C", "out1", "b", "-C", "../out2", "a"],
        );
        for name in ["out1", "out2"] {
            fs::remove_dir_all(root.join(name)).unwrap();
        }
    }
}

#[test]
fn xct_same_order_reads_names_incrementally() {
    use std::io::BufRead;
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    ordered_archive(&root.join("a.tar"));
    let mut child = Command::new(XCT)
        .args(["-tf", "a.tar", "-T", "-", "-s"])
        .current_dir(root)
        .env_remove("TAR_OPTIONS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let (send, ready) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = io::BufReader::new(stdout).lines();
        send.send(lines.next().transpose()).unwrap();
        lines.collect::<io::Result<Vec<_>>>()
    });
    stdin.write_all(b"a\n").unwrap();
    let first = ready.recv_timeout(Duration::from_secs(10));
    // Keep the pipe open until a member has already been listed. Eager
    // reading would wait for EOF here and never list the first member.
    stdin.write_all(b"b\n").unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let rest = reader.join().unwrap().unwrap();
    assert_eq!(first.unwrap().unwrap().unwrap(), "a");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(rest, ["a", "b", "b"]);
}

#[test]
fn gnu_tar_absolute_names_preserve_paths_and_links() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::create_dir(root.join("extract")).unwrap();
    let file = source.join("data");
    let hard = source.join("hard");
    let link = source.join("link");
    fs::write(&file, b"absolute").unwrap();
    fs::hard_link(&file, &hard).unwrap();
    symlink(&file, &link).unwrap();
    let file_arg = file.to_str().unwrap();
    let hard_arg = hard.to_str().unwrap();
    let link_arg = link.to_str().unwrap();

    let differential = gnu_tar(root);
    for (writer, reader) in [(XCT, "tar"), ("tar", XCT), (XCT, XCT)] {
        if !differential && (writer == "tar" || reader == "tar") {
            continue;
        }
        let created = ok(
            root,
            writer,
            &["cPf", "absolute.tar", file_arg, hard_arg, link_arg],
            None,
        );
        assert!(created.stderr.is_empty());
        let listing = ok(root, reader, &["-tPf", "absolute.tar"], None);
        assert!(listing.stderr.is_empty());
        assert_eq!(
            listing.stdout,
            format!("{file_arg}\n{hard_arg}\n{link_arg}\n").as_bytes()
        );
        ok(
            root,
            reader,
            &["-dPf", "absolute.tar", "-C", "extract"],
            None,
        );

        for path in [&file, &hard, &link] {
            fs::remove_file(path).unwrap();
        }
        let report = cmd(root, XCT, &["-xf", "absolute.tar", "-C", "extract"], None);
        assert!(!report.status.success());
        assert!(!file.exists() && !hard.exists() && !link.exists());
        ok(
            root,
            reader,
            &["-xf", "absolute.tar", "-C", "extract", "--absolute-names"],
            None,
        );
        assert_eq!(fs::read(&file).unwrap(), b"absolute");
        assert_eq!(
            fs::metadata(&hard).unwrap().ino(),
            fs::metadata(&file).unwrap().ino()
        );
        assert_eq!(fs::read_link(&link).unwrap(), file);
        assert_eq!(fs::read_dir(root.join("extract")).unwrap().count(), 0);
    }

    let parent_args = ["-cPf", "parent.tar", "-C", "extract", "../source/data"];
    ok(root, XCT, &parent_args, None);
    assert_eq!(
        ok(root, XCT, &["-tPf", "parent.tar"], None).stdout,
        b"../source/data\n",
    );
    if differential {
        same_tar_result(root, &["-tPf", "parent.tar"]);
        same_tar_result(root, &["-tPf", "parent.tar", "--one-top-level=other"]);
        let cases: &[(&str, &[&str])] = &[
            (
                "--one-top-level=other",
                &["-tPf", "parent.tar", "--show-transformed-names"],
            ),
            (
                "-P",
                &[
                    "-tf",
                    "parent.tar",
                    "--one-top-level=other",
                    "--show-transformed-names",
                ],
            ),
        ];
        for &(env, args) in cases {
            let run = |exe| {
                let mut command = Command::new(exe);
                command
                    .args(args)
                    .current_dir(root)
                    .env("LC_ALL", "C")
                    .env("TAR_OPTIONS", env);
                run_command(command, None)
            };
            assert_same_tar_output(&run("tar"), &run(XCT), args);
        }
    }

    // A parent-relative member uses -C and backup works at its destination.
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"local").unwrap();
    ok(
        root,
        XCT,
        &["-xPf", "parent.tar", "-C", "extract", "--backup=simple"],
        None,
    );
    assert_eq!(fs::read(&file).unwrap(), b"absolute");
    assert_eq!(fs::read(source.join("data~")).unwrap(), b"local");

    // Selection is against the stored name and stripping is still applied.
    let strip = format!("--strip-components={}", file.components().count() - 2);
    ok(
        root,
        XCT,
        &["-xPf", "absolute.tar", "-C", "extract", &strip, file_arg],
        None,
    );
    assert_eq!(fs::read(root.join("extract/data")).unwrap(), b"absolute");
    ok(
        root,
        XCT,
        &[
            "-xPf",
            "absolute.tar",
            "-C",
            "extract",
            "--transform=s|^.*/data$|mapped|",
            file_arg,
        ],
        None,
    );
    assert_eq!(fs::read(root.join("extract/mapped")).unwrap(), b"absolute");

    // Only the opt-in follows a symlink parent outside the extraction root.
    symlink(&source, root.join("extract/portal")).unwrap();
    ok(
        root,
        XCT,
        &[
            "-cf",
            "portal.tar",
            "-C",
            "source",
            "--transform=s|^|portal/|",
            "data",
        ],
        None,
    );
    fs::remove_file(&file).unwrap();
    assert!(
        !cmd(root, XCT, &["-xf", "portal.tar", "-C", "extract"], None)
            .status
            .success()
    );
    assert!(!file.exists());
    ok(root, XCT, &["-xPf", "portal.tar", "-C", "extract"], None);
    assert_eq!(fs::read(&file).unwrap(), b"absolute");
}

#[test]
fn gnu_tar_absolute_names_in_long_headers_and_append() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let directory = "a".repeat(35);
    let leaf = "b".repeat(60);
    fs::create_dir(root.join(&directory)).unwrap();
    fs::write(root.join(&directory).join(&leaf), b"long").unwrap();
    let name = format!("{}/{directory}/../{directory}/{leaf}", root.display());
    assert!(name.len() > 100 && name.len() < 255);
    for format in ["gnu", "ustar", "posix"] {
        let format = format!("--format={format}");
        ok(root, XCT, &["-cPf", "long.tar", &format, &name], None);
        let listing = ok(root, XCT, &["-tPf", "long.tar"], None);
        assert_eq!(listing.stdout, format!("{name}\n").as_bytes());
        if gnu_tar(root) {
            same_tar_result(root, &["-tPf", "long.tar"]);
            ok(root, "tar", &["-cPf", "other.tar", &format, &name], None);
            same_tar_result(root, &["-tPf", "other.tar"]);
        }
    }

    fs::write(root.join("relative"), b"appended").unwrap();
    let absolute = root.join("relative");
    let absolute = absolute.to_str().unwrap();
    ok(root, XCT, &["-rPf", "long.tar", absolute], None);
    assert_eq!(
        ok(root, XCT, &["-tPf", "long.tar"], None).stdout,
        format!("{name}\n{absolute}\n").as_bytes()
    );
    if gnu_tar(root) {
        same_tar_result(root, &["-tPf", "long.tar"]);
    }
}

#[test]
fn gnu_tar_absolute_names_incremental_restore_moves_and_prunes() {
    let tmp = tempdir().unwrap();
    let differential = gnu_tar(tmp.path());
    for (writer, reader) in [(XCT, "tar"), ("tar", XCT), (XCT, XCT)] {
        if !differential && (writer == "tar" || reader == "tar") {
            continue;
        }
        let case = tempfile::tempdir_in(tmp.path()).unwrap();
        let root = case.path();
        let source = root.join("tree");
        let name = source.to_str().unwrap();
        fs::create_dir_all(source.join("old-dir")).unwrap();
        fs::write(
            source.join("old-dir/child"),
            b"preserved by directory rename",
        )
        .unwrap();
        fs::write(source.join("deleted"), b"no longer present").unwrap();
        for archive in ["full.tar", "delta.tar"] {
            if archive == "delta.tar" {
                fs::rename(source.join("old-dir"), source.join("new-dir")).unwrap();
                fs::remove_file(source.join("deleted")).unwrap();
            }
            ok(
                root,
                writer,
                &["-cPf", archive, "-g", "snapshot", name],
                None,
            );
        }
        fs::rename(&source, root.join("expected")).unwrap();
        ok(root, reader, &["-GPxf", "full.tar"], None);
        assert!(source.join("old-dir/child").is_file() && source.join("deleted").is_file());
        ok(root, reader, &["-GPxf", "delta.tar"], None);
        assert!(!source.join("old-dir").exists() && !source.join("deleted").exists());
        assert_eq!(
            fs::read(source.join("new-dir/child")).unwrap(),
            fs::read(root.join("expected/new-dir/child")).unwrap()
        );
    }
}

#[test]
fn gnu_tar_name_transform_expressions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar transform differential test");
        return;
    }
    fs::create_dir(root.join("dir")).unwrap();
    for name in ["A-AB-a-ab.txt", "alpha@Beta", "carrots", "carrotS", "plain"] {
        fs::write(root.join("dir").join(name), name).unwrap();
    }
    let raw = std::ffi::OsStr::from_bytes(b"native\xff");
    fs::write(root.join("dir").join(raw), b"raw name").unwrap();
    ok(
        root,
        "tar",
        &["-cf", "source.tar", "--sort=name", "dir"],
        None,
    );
    for expressions in [
        vec![r"--transform=s|^dir/|moved/|;s|a|x|gi2"],
        vec![r"--transform=s|^\(dir/\)\(.*\)$|\1\U\2\E|"],
        vec![r"--transform=s|^([^/]+)/([^@]+)@(.+)$|\1/\u\2-\l\3&|x"],
        vec![r"--transform=s@alpha\@Beta@literal\@name\&@;s|^[^/]*|other|"],
        vec![
            r"--transform=s|native|bytes|",
            r"--xform=s|bytes|literal\\tab\t|",
        ],
        vec![r"--transform=s|^|extra/|", "--strip-components=1"],
        vec!["--strip-components=2"],
        vec!["--one-top-level=container", r"--transform=s|^dir/|saved/|"],
    ] {
        let mut args = vec!["-tf", "source.tar", "--show-transformed-names"];
        args.extend(expressions);
        same_tar_result(root, &args);
    }
    for bad in [
        "--transform=x",
        "--transform=s|a|b",
        "--transform=s|a|b|z",
        "--transform=flags=q",
        "--transform=s|[|b|",
        r"--transform=s|a|\1|",
    ] {
        same_tar_result(root, &["-tf", "source.tar", bad]);
    }
    same_tar_result(root, &["-xOvf", "source.tar", "--strip-components=9"]);
}

#[test]
fn gnu_tar_strip_components_preserves_selection_and_reports_names() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let mut archive = tar::Builder::new(fs::File::create(root.join("paths")).unwrap());
    let mut add = |name: &str, kind: tar::EntryType, body: &[u8], target: Option<&str>| {
        let mut header = tar::Header::new_ustar();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
        header.set_size(body.len() as u64);
        if let Some(target) = target {
            header.set_link_name_literal(target).unwrap();
        }
        header.set_cksum();
        archive.append(&header, body).unwrap();
    };
    add("single", tar::EntryType::Regular, b"single", None);
    add("prefix/deep/file", tar::EntryType::Regular, b"file", None);
    add(
        "prefix/link",
        tar::EntryType::Link,
        b"",
        Some("prefix/deep/file"),
    );
    add(
        "prefix/sym",
        tar::EntryType::Symlink,
        b"",
        Some("deep/file"),
    );
    add(
        "prefix///repeated//item",
        tar::EntryType::Regular,
        b"extra slashes",
        None,
    );
    add("prefix/old-dir/", tar::EntryType::Regular, b"", None);
    add(
        "./prefix/other",
        tar::EntryType::Regular,
        b"leading dot",
        None,
    );
    add("prefix/orphan", tar::EntryType::Link, b"", Some("single"));
    add("prefix/next", tar::EntryType::Regular, b"next", None);
    archive.finish().unwrap();
    drop(archive);

    for (options, expected) in [
        (
            &["--strip-components=1", "prefix/deep/file"][..],
            b"file".as_slice(),
        ),
        (&["--strip-components=1", "deep/file"], b""),
        (
            &[
                "--strip-components=1",
                "--show-transformed-names",
                "prefix///repeated//item",
            ],
            b"extra slashes",
        ),
        (
            &[
                "--strip-components=2",
                "--show-transformed-names",
                "./prefix/other",
            ],
            b"leading dot",
        ),
        (&["--strip-components=1", "--occurrence", "single"], b""),
        (
            &["--strip-components=19", "--occurrence", "prefix/deep/file"],
            b"",
        ),
        (
            &["--strip-components=1", "--occurrence", "prefix/old-dir"],
            b"",
        ),
        (
            &[
                "--strip-components=2",
                "--transform=s|^prefix/|a/b/|",
                "prefix/deep/file",
            ],
            b"file",
        ),
        (
            &[
                "--strip-components=2",
                "--one-top-level=outer",
                "--show-transformed-names",
                "prefix/old-dir",
            ],
            b"",
        ),
    ] {
        let args: Vec<_> = ["-xOvRf", "paths"]
            .into_iter()
            .chain(options.iter().copied())
            .collect();
        let want = cmd(root, "tar", &args, None);
        let got = cmd(root, XCT, &args, None);
        assert_same_tar_output(&want, &got, &args);
        assert_eq!(got.stdout, expected, "{args:?}");
    }
    for strip in [
        "-1",
        "1x",
        "1 ",
        " 1",
        "+1",
        "0",
        "18446744073709551615",
        "18446744073709551616",
        "١",
    ] {
        same_tar_result(
            root,
            &[
                "-tOf",
                "paths",
                "--show-transformed-names",
                "--strip-components",
                strip,
            ],
        );
    }
    for action in ["-xOf", "-tf", "-df"] {
        for member in ["prefix/deep/file", "absent"] {
            same_tar_result(
                root,
                &[
                    action,
                    "paths",
                    "-C",
                    "not-here",
                    "--strip-components=19",
                    member,
                ],
            );
        }
    }
    for flags in [
        &["-df", "paths", "--strip-components=19", "single"][..],
        &[
            "-dvf",
            "paths",
            "--strip-components=1",
            "--show-transformed-names",
            "single",
            "prefix/deep/file",
            "prefix/sym",
        ],
    ] {
        same_tar_result(root, flags);
    }
    let mut reference = None;
    for (exe, dest) in [("tar", "ref"), (XCT, "out")] {
        fs::create_dir(root.join(dest)).unwrap();
        ok(
            root,
            exe,
            &[
                "-xf",
                "paths",
                "--strip-components=1",
                "-C",
                dest,
                "prefix/deep/file",
                "prefix/link",
                "prefix/sym",
            ],
            None,
        );
        assert_eq!(
            fs::read(root.join(dest).join("deep/file")).unwrap(),
            b"file"
        );
        let inode = |path| fs::metadata(root.join(dest).join(path)).unwrap().ino();
        assert_eq!(inode("deep/file"), inode("link"));
        assert_eq!(
            fs::read_link(root.join(dest).join("sym")).unwrap(),
            Path::new("deep/file")
        );
        ok(
            root,
            exe,
            &[
                "-xf",
                "paths",
                "--strip-components=1",
                "--one-top-level=outer",
                "-C",
                dest,
                "prefix///repeated//item",
                "prefix/old-dir",
            ],
            None,
        );
        assert_eq!(
            fs::read(root.join(dest).join("outer/repeated/item")).unwrap(),
            b"extra slashes"
        );
        assert!(root.join(dest).join("outer/old-dir").is_dir());
        let flags = [
            "-xvf",
            "paths",
            "--strip-components=1",
            "-C",
            dest,
            "prefix/orphan",
            "prefix/next",
        ];
        let result = cmd(root, exe, &flags, None);
        if let Some(want) = &reference {
            assert_same_tar_output(want, &result, &flags);
        } else {
            reference = Some(result);
        }
        assert!(!root.join(dest).join("orphan").exists());
        assert_eq!(fs::read(root.join(dest).join("next")).unwrap(), b"next");
    }
}

#[test]
fn gnu_tar_stdout_extracts_payloads_in_archive_order_without_creating_files() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let mut archive = tar::Builder::new(Vec::new());
    for (name, ty, body, target) in [
        ("tree/", b'5', b"".as_slice(), ""),
        ("tree/data", b'0', b"data".as_slice(), ""),
        ("tree/hard", b'1', b"".as_slice(), "tree/data"),
        ("tree/sym", b'2', b"".as_slice(), "tree/data"),
        ("tree/fifo", b'6', b"".as_slice(), ""),
        ("tree/device", b'3', b"".as_slice(), ""),
        ("tree/legacy/", b'0', b"".as_slice(), ""),
        ("tree/contiguous", b'7', b"contiguous".as_slice(), ""),
        ("tree/unknown", b'W', b"unknown".as_slice(), ""),
        ("/absolute/a", b'0', b"absolute".as_slice(), ""),
        ("../parent/b", b'0', b"parent".as_slice(), ""),
        ("tree/final", b'0', b"final".as_slice(), ""),
    ] {
        let mut header = tar::Header::new_ustar();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(tar::EntryType::new(ty));
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
        header.set_size(body.len() as u64);
        header.set_link_name_literal(target).unwrap();
        header.set_device_major(1).unwrap();
        header.set_device_minor(7).unwrap();
        header.set_cksum();
        archive.append(&header, body).unwrap();
    }
    let archive = archive.into_inner().unwrap();
    fs::write(root.join("seed"), &archive).unwrap();
    let mut zipped = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    zipped.write_all(&archive).unwrap();
    let zipped = zipped.finish().unwrap();
    for (options, stdout, status) in [
        (&["tree"][..], &b"datacontiguousunknownfinal"[..], 0),
        (
            &["--warning=no-unknown-cast", "tree"],
            b"datacontiguousunknownfinal",
            0,
        ),
        (
            &["--strip-components=1", "--show-transformed-names", "tree"],
            b"datacontiguousunknownfinal",
            0,
        ),
        (
            &["--occurrence=1", "tree/final", "tree/data", "tree/hard"],
            b"datafinal",
            0,
        ),
        (&["--to-command=echo ran > marker", "tree/data"], b"data", 0),
        (&[][..], b"datacontiguousunknownabsolutefinal", 2),
        (
            &["--strip-components=1"],
            b"datacontiguousunknownabsolutefinal",
            2,
        ),
        (
            &["--absolute-names"],
            b"datacontiguousunknownabsoluteparentfinal",
            0,
        ),
    ] {
        for (archive_arg, body, flag) in [
            ("seed", None, None),
            ("-", Some(archive.as_slice()), None),
            ("-", Some(zipped.as_slice()), Some("-z")),
        ] {
            let args: Vec<_> = flag
                .into_iter()
                .chain(["-xOvvf", archive_arg])
                .chain(options.iter().copied())
                .collect();
            let want = cmd(root, "tar", &args, body);
            let got = cmd(root, XCT, &args, body);
            assert_same_tar_output(&want, &got, &args);
            assert_eq!(got.status.code(), Some(status), "{args:?}");
            assert_eq!(got.stdout, stdout, "{args:?}");
        }
    }
    assert_eq!(fs::read_dir(root).unwrap().count(), 1, "-O created a file");
}

#[test]
fn gnu_tar_stdout_reports_unbuffered_write_failures_and_pipe_signals() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    fs::write(root.join("one"), b"1").unwrap();
    fs::write(root.join("two"), vec![b'2'; 70_000]).unwrap();
    ok(root, "tar", &["-cf", "seed", "one", "two"], None);
    let base = |exe| {
        let mut command = Command::new(exe);
        command
            .env("LC_ALL", "C")
            .env_remove("TAR_OPTIONS")
            .current_dir(root);
        command
    };
    if Path::new("/dev/full").exists() {
        for flags in [
            &["-xOf", "seed", "one"][..],
            &["-xOvf", "seed"],
            &["-xOf", "seed", "--to-command=echo ran > marker"],
        ] {
            let run = |exe| {
                base(exe)
                    .args(flags)
                    .stdout(
                        fs::OpenOptions::new()
                            .write(true)
                            .open("/dev/full")
                            .unwrap(),
                    )
                    .output()
                    .unwrap()
            };
            assert_same_tar_output(&run("tar"), &run(XCT), flags);
        }
    }
    for exe in ["tar", XCT] {
        let (closed, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let out = base(exe)
            .args(["-xOf", "seed"])
            .stdout(Stdio::from(OwnedFd::from(closed)))
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGPIPE), "{exe}: {out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
    }
    assert!(!root.join("marker").exists());
}

#[test]
fn gnu_tar_stdout_uses_sparse_seeks_only_for_redirected_regular_files() {
    use std::io::{Seek, SeekFrom};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    fs::write(root.join("before"), b"before").unwrap();
    fs::write(root.join("after"), b"after").unwrap();
    let mut logical = Vec::new();
    for (name, offset, size, data) in [
        ("first", 131072, 262144, b"data-one"),
        ("second", 262144, 524288, b"data-two"),
    ] {
        let mut file = fs::File::create(root.join(name)).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(data).unwrap();
        file.set_len(size).unwrap();
        if file.metadata().unwrap().blocks() * 512 >= size / 2 {
            return;
        }
        logical.push(fs::read(root.join(name)).unwrap());
    }
    for format in ["gnu", "pax"] {
        ok(
            root,
            "tar",
            &[
                "-cSf", "seed", "-H", format, "before", "first", "second", "after",
            ],
            None,
        );
        assert!(fs::metadata(root.join("seed")).unwrap().len() < 32768);
        let expected_pipe = [b"before".as_slice(), &logical[0], &logical[1], b"after"].concat();
        for exe in ["tar", XCT] {
            assert_eq!(ok(root, exe, &["-xOf", "seed"], None).stdout, expected_pipe);
        }
        let seekable = |exe, output: &str| {
            let result = Command::new(exe)
                .args(["-xOf", "seed"])
                .env("LC_ALL", "C")
                .env_remove("TAR_OPTIONS")
                .current_dir(root)
                .stdout(fs::File::create(root.join(output)).unwrap())
                .output()
                .unwrap();
            let metadata = fs::metadata(root.join(output)).unwrap();
            assert!(metadata.blocks() * 512 < metadata.len() / 2);
            (result, fs::read(root.join(output)).unwrap())
        };
        let (want, reference) = seekable("tar", "ref");
        let (got, extracted) = seekable(XCT, "out");
        assert_same_tar_output(&want, &got, &["-xOf", "seed"]);
        assert_eq!(extracted, reference, "{format}");
        assert_eq!(extracted.len(), logical[1].len() + 5);
        assert!(extracted.starts_with(b"before") && extracted.ends_with(b"after"));
    }
}

#[test]
fn gnu_tar_transformed_paths_and_link_targets() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar transform differential test");
        return;
    }
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/file"), b"contents").unwrap();
    fs::hard_link(root.join("src/file"), root.join("src/hard")).unwrap();
    symlink("file", root.join("src/sym")).unwrap();
    for (exe, archive) in [("tar", "gnu.tar"), (XCT, "xct.tar")] {
        ok(root, exe, &["-cf", archive, "--sort=name", "src"], None);
    }
    for show in [false, true] {
        let create = |exe, archive| {
            let mut args = vec![
                "-cvvf",
                archive,
                "--sort=name",
                "--transform=s|^src|stored|",
                "--transform=s|file$|ITEM|S",
                "src",
            ];
            if show {
                args.push("--show-stored-names");
            }
            ok(root, exe, &args, None).stdout
        };
        assert_eq!(create(XCT, "moved-xct.tar"), create("tar", "moved-gnu.tar"));
        assert_eq!(
            ok(root, "tar", &["-tvf", "moved-xct.tar"], None).stdout,
            ok(root, XCT, &["-tvf", "moved-gnu.tar"], None).stdout,
        );
    }
    for expression in [
        "--transform=s|^src|restored|;s|file$|ITEM|S",
        "--transform=flags=rh;s|^src|restored|;flags=s;s|file|TARGET|",
        "--transform=flags=s",
        "--transform=s|^src|restored|H",
        "--transform=s|^src|restored|R",
    ] {
        same_tar_result(root, &["-tvf", "gnu.tar", expression]);
        same_tar_result(
            root,
            &["-tvf", "gnu.tar", expression, "--show-transformed-names"],
        );
    }
    same_tar_result(
        root,
        &[
            "-tvf",
            "gnu.tar",
            "--transform=flags=s",
            "--xform=s|file|TARGET|",
            "--show-transformed-names",
        ],
    );
    let rename = "--transform=s|^src|restored|";
    for pattern in ["--exclude=src/file", "--exclude=restored/file"] {
        same_tar_result(
            root,
            &[
                "-tf",
                "gnu.tar",
                rename,
                pattern,
                "--show-transformed-names",
            ],
        );
    }
    same_tar_result(root, &["-tf", "gnu.tar", rename, "restored/file"]);
    let receiver = r#"--to-command=printf '%s:%s\n' "$TAR_FILENAME" "$TAR_REALNAME"; cat"#;
    same_tar_result(root, &["-xf", "gnu.tar", rename, receiver, "src/file"]);
    for (exe, archive, dest) in [("tar", "xct.tar", "out-gnu"), (XCT, "gnu.tar", "out-xct")] {
        fs::create_dir(root.join(dest)).unwrap();
        let got = ok(
            root,
            exe,
            &[
                "-xvf",
                archive,
                rename,
                "--show-transformed-names",
                "-C",
                dest,
            ],
            None,
        );
        assert_eq!(
            got.stdout,
            b"restored/\nrestored/file\nrestored/hard\nrestored/sym\n"
        );
        let restored = root.join(dest).join("restored");
        assert_eq!(fs::read(restored.join("sym")).unwrap(), b"contents");
        assert_eq!(
            fs::metadata(restored.join("file")).unwrap().ino(),
            fs::metadata(restored.join("hard")).unwrap().ino(),
        );
        ok(root, exe, &["-df", archive, rename, "-C", dest], None);
    }
    ok(root, XCT, &["-rf", "xct.tar", rename, "src/file"], None);
    assert_eq!(
        ok(root, "tar", &["-tf", "xct.tar", "restored/file"], None).stdout,
        b"restored/file\n",
    );
    for (exe, archive) in [("tar", "update-gnu.tar"), (XCT, "update-xct.tar")] {
        fs::copy(root.join("moved-gnu.tar"), root.join(archive)).unwrap();
        let unique = "--transform=s|^stored/ITEM$|src/file|";
        ok(root, exe, &["-uf", archive, unique, "src/file"], None);
        assert_eq!(
            ok(root, "tar", &["-tf", archive, "stored/ITEM"], None).stdout,
            b"stored/ITEM\n",
        );
        assert!(
            !ok(root, "tar", &["-tf", archive], None)
                .stdout
                .ends_with(b"src/file\n")
        );
        ok(
            root,
            exe,
            &["--delete", "-f", archive, unique, "stored/ITEM"],
            None,
        );
        assert!(
            !ok(root, "tar", &["-tf", archive], None)
                .stdout
                .windows(b"stored/ITEM\n".len())
                .any(|name| name == b"stored/ITEM\n")
        );
    }
    let long = "a".repeat(120);
    let long_expression = format!("--transform=s|^src|{long}|");
    for style in ["--format=gnu", "--format=pax"] {
        ok(
            root,
            XCT,
            &[
                "-cf",
                "long.tar",
                style,
                "--sort=name",
                &long_expression,
                "src",
            ],
            None,
        );
        assert_eq!(
            ok(
                root,
                "tar",
                &["-xOf", "long.tar", &format!("{long}/file")],
                None
            )
            .stdout,
            b"contents"
        );
        let listing = ok(root, "tar", &["-tvf", "long.tar"], None).stdout;
        assert!(String::from_utf8_lossy(&listing).contains(&format!(" link to {long}/")));
    }
}

#[test]
fn xct_transforms_keep_files_and_symlinks_inside_the_extraction_root() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("marker"), b"source").unwrap();
    fs::write(root.join("outside"), b"unchanged").unwrap();
    symlink("marker", root.join("link")).unwrap();
    ok(root, XCT, &["-cf", "source.tar", "marker", "link"], None);
    fs::create_dir(root.join("result")).unwrap();
    ok(
        root,
        XCT,
        &[
            "-xf",
            "source.tar",
            "-C",
            "result",
            "--transform=s|^marker$|../outside|S",
            "marker",
        ],
        None,
    );
    assert_eq!(fs::read(root.join("outside")).unwrap(), b"unchanged");
    assert_eq!(fs::read(root.join("result/outside")).unwrap(), b"source");
    let rejected = cmd(
        root,
        XCT,
        &[
            "-xf",
            "source.tar",
            "-C",
            "result",
            "--transform=flags=s;s|^|../|",
            "link",
        ],
        None,
    );
    assert_eq!(rejected.status.code(), Some(2));
    assert!(fs::symlink_metadata(root.join("result/link")).is_err());
}

#[test]
fn gnu_tar_listing_and_extract_match_for_ordinary_members() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("gnu-out")).unwrap();
    fs::create_dir(root.join("xct-out")).unwrap();
    fs::write(root.join("src/a"), b"apples").unwrap();
    fs::write(root.join("src/café"), b"pears").unwrap();
    symlink("a", root.join("src/sym")).unwrap();
    let from_gnu = ok(root, "tar", &["cvf", "gnu.tar", "src"], None);
    let from_xct = ok(root, XCT, &["cvf", "xct.tar", "src"], None);
    assert_eq!(from_gnu.stdout, from_xct.stdout);
    assert_eq!(fs::metadata(root.join("xct.tar")).unwrap().len(), 10240);
    for archive in ["gnu.tar", "xct.tar"] {
        for flags in ["tf", "tvf"] {
            let expected = ok(root, "tar", &[flags, archive], None);
            let actual = ok(root, XCT, &[flags, archive], None);
            assert_eq!(actual.stdout, expected.stdout);
        }
    }
    ok(root, "tar", &["xf", "xct.tar", "-C", "gnu-out"], None);
    ok(root, XCT, &["xf", "gnu.tar", "-C", "xct-out"], None);
    assert_eq!(
        fs::read(root.join("gnu-out/src/a")).unwrap(),
        fs::read(root.join("xct-out/src/a")).unwrap()
    );
    assert_eq!(
        fs::read_link(root.join("gnu-out/src/sym")).unwrap(),
        fs::read_link(root.join("xct-out/src/sym")).unwrap()
    );
}

#[test]
fn gnu_tar_positional_options_filtering_and_comparison() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::create_dir(root.join("one")).unwrap();
    fs::create_dir(root.join("two")).unwrap();
    fs::write(root.join("one/a"), b"abc").unwrap();
    fs::set_permissions(root.join("one/a"), fs::Permissions::from_mode(0o644)).unwrap();
    xc_core::times::set_file_mtime(
        root.join("one/a"),
        filetime::FileTime::from_unix_time(100, 0),
    )
    .unwrap();
    fs::write(root.join("one/b"), b"exclude").unwrap();
    let weird = std::ffi::OsStr::from_bytes(b"two/-literal\nname");
    fs::write(root.join(weird), b"def").unwrap();
    fs::write(root.join("names"), b"-literal\nname\0").unwrap();
    let flag_sets = ["tar", XCT];
    for (exe, archive) in flag_sets.into_iter().zip(["gnu.tar.gz", "xct.tar.gz"]) {
        ok(
            root,
            exe,
            &[
                "--create",
                "--auto-compress",
                "--exclude=b",
                "-f",
                archive,
                "-C",
                "one",
                "a",
                "b",
                "-C",
                "../two",
                "--null",
                "-T",
                "names",
            ],
            None,
        );
    }
    let expected = ok(root, "tar", &["-tf", "gnu.tar.gz"], None);
    let actual = ok(root, XCT, &["-tf", "xct.tar.gz"], None);
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stdout, b"a\n-literal\\nname\n");
    let expected = cmd(root, "tar", &["-df", "gnu.tar.gz", "-C", "one", "a"], None);
    let actual = cmd(root, XCT, &["-df", "xct.tar.gz", "-C", "one", "a"], None);
    assert_eq!(actual.status.code(), expected.status.code());
    fs::write(root.join("one/a"), b"changed size").unwrap();
    fs::set_permissions(root.join("one/a"), fs::Permissions::from_mode(0o700)).unwrap();
    xc_core::times::set_file_mtime(
        root.join("one/a"),
        filetime::FileTime::from_unix_time(400, 0),
    )
    .unwrap();
    let expected = cmd(root, "tar", &["-df", "gnu.tar.gz", "-C", "one", "a"], None);
    let actual = cmd(root, XCT, &["-df", "xct.tar.gz", "-C", "one", "a"], None);
    assert_eq!(actual.status.code(), Some(1));
    assert_eq!(
        actual.stdout,
        b"a: Mode differs\na: Mod time differs\na: Size differs\n"
    );
    assert_eq!(actual.stdout, expected.stdout);
    let output = cmd(root, XCT, &["-tf", "xct.tar.gz", "does-not-exist"], None);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn gnu_tar_create_scopes_exclusions_to_following_operands() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for tree in ["left", "right"] {
        fs::create_dir(root.join(tree)).unwrap();
        for name in ["drop", "keep", "cache-tag", "backup~", ".ignore"] {
            fs::write(
                root.join(tree).join(name),
                if name == ".ignore" { "drop\n" } else { name },
            )
            .unwrap();
        }
    }
    fs::write(root.join("deny"), "drop\n").unwrap();
    fs::write(root.join("selection"), "left\n--exclude=drop\nright\n").unwrap();
    for (args, absent) in [
        (&["left", "--exclude=drop", "right"][..], "right/drop"),
        (&["left", "-X", "deny", "right"], "right/drop"),
        (&["left", "--exclude-ignore=.ignore", "right"], "right/drop"),
        (&["left", "--exclude-tag-all=cache-tag", "right"], "right/"),
        (&["left", "--exclude-backups", "right"], "right/backup~"),
        (&["-T", "selection"], "right/drop"),
    ] {
        let run = |exe, archive| {
            let options: Vec<_> = ["-cvf", archive, "--sort=name"]
                .into_iter()
                .chain(args.iter().copied())
                .collect();
            cmd(root, exe, &options, None)
        };
        let want = run("tar", "reference");
        let got = run(XCT, "ours");
        assert_same_tar_output(&want, &got, args);
        let names = String::from_utf8(got.stdout.clone()).unwrap();
        assert!(names.lines().any(|name| name == "left/drop"));
        assert!(names.lines().any(|name| name == "left/backup~"));
        assert!(!names.lines().any(|name| name == absent), "{names}");
        assert_eq!(ok(root, "tar", &["-tf", "ours"], None).stdout, want.stdout);
    }
    let prompt = [
        "-cwvf",
        "ours",
        "--sort=name",
        "left/drop",
        "--exclude=drop",
        "right/drop",
    ];
    let want = cmd(root, "tar", &prompt, Some(b"y\n"));
    let got = cmd(root, XCT, &prompt, Some(b"y\n"));
    assert_same_tar_output(&want, &got, &prompt);
    assert_eq!(got.stdout, b"add 'left/drop'?left/drop\n");
    assert_eq!(
        ok(root, "tar", &["-tf", "ours"], None).stdout,
        b"left/drop\n"
    );
}

#[test]
fn gnu_tar_reports_unused_file_selection_options_on_create_and_update() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    fs::create_dir(root.join("directory")).unwrap();
    fs::write(root.join("a"), b"archived").unwrap();
    fs::write(root.join("deny"), "a\n").unwrap();
    fs::write(root.join("embedded"), "a\n--no-recursion\n--exclude=a\n").unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    for flags in [
        &[
            "a",
            "--no-recursion",
            "--recursion",
            "--null",
            "--no-null",
            "--verbatim-files-from",
        ][..],
        &["a", "--exclude=a", "-X", "deny", "-C", "directory"],
        &["a", "--no-recursion", "-T", "empty"],
        &["-T", "embedded"],
        &["--no-recursion", "-T", "empty", "-C", "directory"],
        &["a", "-C", "not-here"],
        &["a", "-C", "deny"],
    ] {
        let args: Vec<_> = ["-cvf", "out"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect();
        same_tar_result(root, &args);
        let want: &[u8] = if flags.first() == Some(&"--no-recursion") {
            b""
        } else {
            b"a\n"
        };
        assert_eq!(ok(root, "tar", &["-tf", "out"], None).stdout, want);
    }
    same_tar_result(root, &["-cvf", "out", "--no-recursion"]);
    same_tar_result(root, &["-cGvf", "out", "directory", "-C", "not-here"]);
    same_tar_result(
        root,
        &["-cGvf", "out", "directory", "-C", "not-here", "-T", "empty"],
    );
    ok(root, "tar", &["-cf", "seed", "a"], None);
    for flags in [
        &["-uvf", "out", "a", "--exclude=a", "--no-recursion"][..],
        &["-uvf", "out", "--no-recursion"],
        &["-uvf", "out", "a", "-C", "not-here"],
        &["-rvf", "out", "a", "--exclude=a", "--no-recursion"],
        &["-tf", "out", "a", "--no-recursion"],
    ] {
        fs::copy(root.join("seed"), root.join("out")).unwrap();
        let want = cmd(root, "tar", flags, None);
        fs::copy(root.join("seed"), root.join("out")).unwrap();
        let got = cmd(root, XCT, flags, None);
        assert_same_tar_output(&want, &got, flags);
        assert_eq!(ok(root, "tar", &["-tf", "out"], None).stdout, b"a\n");
    }
}

#[test]
fn gnu_tar_mutation_uses_final_recursion_and_updates_archived_directories() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for path in ["source/a/sub", "source/b/deep"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    for name in [
        "a/saved",
        "a/sub/seen",
        "b/deep/leaf",
        "item-alpha",
        "item-beta",
    ] {
        let path = root.join("source").join(name);
        fs::write(&path, b"seed").unwrap();
        set_file_mtime(path, FileTime::from_unix_time(100, 0)).unwrap();
    }
    for style in ["gnu", "pax"] {
        ok(
            root,
            "tar",
            &[
                "-cf",
                "seed",
                "-H",
                style,
                "-C",
                "source",
                "--no-recursion",
                "a",
                "a/saved",
                "item-alpha",
                "item-beta",
            ],
            None,
        );
        for name in ["a/saved", "a/sub/new", "item-beta"] {
            let path = root.join("source").join(name);
            fs::write(&path, name).unwrap();
            set_file_mtime(path, FileTime::from_unix_time(200, 0)).unwrap();
        }
        for &(op, flags, stdout) in &[
            (
                "-rvf",
                &["--no-recursion", "a", "--recursion", "b"][..],
                &b"a/\na/saved\na/sub/\na/sub/new\na/sub/seen\nb/\nb/deep/\nb/deep/leaf\n"[..],
            ),
            ("-rvf", &["a", "--no-recursion", "b"], b"a/\nb/\n"),
            (
                "-uvf",
                &["a", "b", "--no-recursion"],
                b"b/\na/saved\na/sub/\n",
            ),
            (
                "-uvf",
                &["--no-recursion", "a", "--recursion", "b"],
                b"b/\nb/deep/\nb/deep/leaf\na/saved\na/sub/\na/sub/new\na/sub/seen\n",
            ),
            (
                "-uvf",
                &["a", "--exclude=saved", "b"],
                b"b/\nb/deep/\nb/deep/leaf\na/sub/\na/sub/new\na/sub/seen\n",
            ),
            ("-uvf", &["--wildcards", "item-*"], b"item-beta\n"),
            ("-uvf", &["--wildcards", "item-b*"], b"item-beta\n"),
            ("-uvf", &["--wildcards", "missing-*"], b""),
            ("-rvf", &["--wildcards", "item-*"], b""),
        ] {
            let run = |exe, archive| {
                fs::copy(root.join("seed"), root.join(archive)).unwrap();
                let args: Vec<_> = [op, archive, "--sort=name", "-C", "source"]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .collect();
                cmd(root, exe, &args, None)
            };
            let want = run("tar", "reference");
            let got = run(XCT, "ours");
            assert_same_tar_output(&want, &got, flags);
            assert_eq!(got.stdout, stdout, "{op} {flags:?}");
            let names = ok(root, "tar", &["-tf", "reference"], None).stdout;
            assert_eq!(ok(root, "tar", &["-tf", "ours"], None).stdout, names);
            assert_eq!(ok(root, XCT, &["-tf", "ours"], None).stdout, names);
        }
        for name in ["a/saved", "item-beta"] {
            let path = root.join("source").join(name);
            fs::write(&path, b"seed").unwrap();
            set_file_mtime(path, FileTime::from_unix_time(100, 0)).unwrap();
        }
    }
}

#[test]
fn gnu_tar_incremental_recursion_remembers_children_not_stored_in_the_archive() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for name in ["one", "two"] {
        fs::create_dir_all(root.join(name).join("sub/deep")).unwrap();
        fs::write(root.join(name).join("top"), b"top").unwrap();
        fs::write(root.join(name).join("sub/deep/leaf"), name).unwrap();
    }
    let run = |exe, flags: &[&str], archive, snapshot| {
        let args: Vec<_> = ["-cvf", archive, "-g", snapshot, "--sort=name"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect();
        cmd(root, exe, &args, None)
    };
    let flags = ["one", "--no-recursion", "two"];
    let want = run("tar", &flags, "full-ref", "ref.snar");
    let got = run(XCT, &flags, "full-xct", "xct.snar");
    assert_same_tar_output(&want, &got, &flags);
    assert_eq!(got.stdout, b"one/\ntwo/\none/top\ntwo/top\n");
    for snapshot in ["ref.snar", "xct.snar"] {
        let snapshot = fs::read(root.join(snapshot)).unwrap();
        assert!(snapshot.windows(10).any(|bytes| bytes == b"one/sub\0\0\0"));
        assert!(snapshot.windows(10).any(|bytes| bytes == b"two/sub\0\0\0"));
        assert!(!snapshot.windows(12).any(|bytes| bytes == b"one/sub/deep"));
    }
    let flags = ["--no-recursion", "one", "--recursion", "two"];
    let want = run("tar", &flags, "delta-ref", "xct.snar");
    let got = run(XCT, &flags, "delta-xct", "ref.snar");
    assert_same_tar_output(&want, &got, &flags);
    assert_eq!(got.stdout, b"one/\none/sub/\none/sub/deep/\ntwo/\ntwo/sub/\ntwo/sub/deep/\none/sub/deep/leaf\ntwo/sub/deep/leaf\n");
    for (extractor, full, delta, dir) in [
        ("tar", "full-ref", "delta-xct", "restore-gnu"),
        (XCT, "full-xct", "delta-ref", "restore-xct"),
    ] {
        fs::create_dir(root.join(dir)).unwrap();
        for archive in [full, delta] {
            ok(root, extractor, &["-xGf", archive, "-C", dir], None);
        }
        for name in ["one", "two"] {
            assert_eq!(
                fs::read(root.join(dir).join(name).join("sub/deep/leaf")).unwrap(),
                name.as_bytes()
            );
            assert_eq!(
                fs::read(root.join(dir).join(name).join("top")).unwrap(),
                b"top"
            );
        }
    }
}

#[test]
fn gnu_tar_file_lists_preserve_names_and_change_modes_in_order() {
    use std::ffi::OsStr;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for name in [
        &b"a"[..],
        b"b",
        b"-dash",
        b" space ",
        b"\t",
        b"line\r",
        b"two\nlines",
        b"literal\\n",
        b"literal\n",
        b"\xff",
    ] {
        fs::write(root.join(OsStr::from_bytes(name)), name).unwrap();
    }
    fs::create_dir_all(root.join("tree/sub")).unwrap();
    fs::write(root.join("tree/sub/leaf"), b"leaf").unwrap();
    ok(
        root,
        "tar",
        &[
            "-cf",
            "seed",
            "a",
            "b",
            "--add-file=-dash",
            " space ",
            "\t",
            "line\r",
            "two\nlines",
            "literal\n",
            "--no-unquote",
            "literal\\n",
        ],
        None,
    );
    // A native non-UTF-8 filename is easiest to add as a list record.
    fs::write(root.join("native"), b"\xff\0").unwrap();
    ok(
        root,
        "tar",
        &["-rf", "seed", "--null", "-T", "native", "tree"],
        None,
    );
    fs::write(root.join("spaces"), b" space \n\t\nline\r\n\xff").unwrap();
    fs::write(root.join("mixed"), b"a\nb\0--add-file=-dash\0 space \0").unwrap();
    fs::write(root.join("nul"), b"-dash\0two\nlines\0").unwrap();
    fs::write(root.join("nul-directive"), b"a\0--add-file=b\0").unwrap();
    fs::write(
        root.join("outer"),
        b"--null\n--add-file=b\n-T nul\n--no-null\n-T spaces\n",
    )
    .unwrap();
    fs::write(
        root.join("escapes"),
        b"  \\055\\055add-file=a\nliteral\\n\n--no-unquote\nliteral\\n",
    )
    .unwrap();
    fs::write(
        root.join("bad-directive"),
        b"\na\n--not-a-file-option\n-C\nb\n--\n",
    )
    .unwrap();
    let long_record = [vec![b' '; 17500].as_slice(), b"--add-file=a\n"].concat();
    fs::write(root.join("long"), long_record).unwrap();
    fs::write(
        root.join("walking"),
        b"--no-recursion\ntree\n--recursion\ntree/sub\n",
    )
    .unwrap();
    fs::write(root.join("relative"), b"--d=tree\nsub/leaf\n").unwrap();
    let cases: &[(&[&str], &[u8])] = &[
        (&["-T", "spaces"], b" space \n\\t\nline\\r\n\\377\n"),
        (&["-T", "mixed"], b"a\nb\n-dash\n space \n"),
        (
            &["--null", "-T", "nul", "--no-null", "-T", "spaces"],
            b"-dash\ntwo\\nlines\n space \n\\t\nline\\r\n\\377\n",
        ),
        (
            &["--null", "--no-verbatim-files-from", "-T", "nul-directive"],
            b"a\nb\n",
        ),
        (
            &["--verbatim-files-from", "--no-null", "-T", "mixed"],
            b"a\nb\n-dash\n space \n",
        ),
        (
            &[
                "--verbatim-files-from",
                "-T",
                "nul",
                "--no-verbatim-files-from",
                "-T",
                "escapes",
            ],
            b"-dash\ntwo\\nlines\na\nliteral\\n\nliteral\\\\n\n",
        ),
        (
            &["-T", "outer"],
            b"b\n-dash\ntwo\\nlines\n space \n\\t\nline\\r\n\\377\n",
        ),
        (&["-T", "escapes"], b"a\nliteral\\n\nliteral\\\\n\n"),
        (&["-T", "bad-directive"], b"a\nb\n"),
        (&["-T", "long"], b"a\n"),
        (&["-T", "walking"], b"tree/\ntree/sub/\ntree/sub/leaf\n"),
        (&["-T", "relative"], b"sub/leaf\n"),
    ];
    for &(flags, written) in cases {
        let create = |archive| {
            ["-cvf", archive, "--sort=name"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>()
        };
        let want = cmd(root, "tar", &create("ref"), None);
        let got = cmd(root, XCT, &create("out"), None);
        assert_same_tar_output(&want, &got, flags);
        assert_eq!(got.stdout, written, "{flags:?}");
        for reader in ["tar", XCT] {
            assert_eq!(
                ok(root, reader, &["-tf", "out"], None).stdout,
                written,
                "{flags:?}"
            );
        }
        if flags != ["-T", "relative"] {
            for action in ["-tf", "-stf", "-xOf", "-sxOf"] {
                let read: Vec<_> = [action, "seed"]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .collect();
                same_tar_result(root, &read);
            }
        }
    }
    let flags = ["-cvf", "out", "-T", "-", "--warning=no-filename-with-nuls"];
    let input = Some(b"a\nb\0--add-file=-dash\0".as_slice());
    let want = cmd(root, "tar", &flags, input);
    let got = cmd(root, XCT, &flags, input);
    assert_same_tar_output(&want, &got, &flags);
    assert_eq!(got.stdout, b"a\nb\n-dash\n");
    assert!(got.stderr.is_empty());
    for args in [
        &["-tf", "-", "-T", "-"][..],
        &["-T", "-", "-xf", "-"],
        &["-df", "-", "-T", "-"],
        &["--test-label", "--file=-", "-T", "-"],
    ] {
        same_tar_result(root, args);
        // Neither process needs the producer to close stdin to find
        // this conflict. In particular, eager -T must not read the pipe.
        let mut child = Command::new(XCT)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(root)
            .spawn()
            .unwrap();
        let keep_open = child.stdin.take().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("xct read the conflicting stdin pipe for {args:?}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(2));
        drop(keep_open);
    }
}

#[test]
fn gnu_tar_format_headers_interoperate() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar format test");
        return;
    }
    let long = "n".repeat(120);
    fs::write(root.join(&long), b"long name").unwrap();
    fs::write(root.join("short"), b"short name").unwrap();
    for variant in ["gnu", "ustar", "posix", "v7"] {
        let (name, payload) = if matches!(variant, "gnu" | "posix") {
            (long.as_str(), b"long name".as_slice())
        } else {
            ("short", b"short name".as_slice())
        };
        for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
            let archive = ok(root, writer, &["-cf", "-", "--format", variant, name], None);
            assert_eq!(
                ok(root, reader, &["-tf", "-"], Some(&archive.stdout)).stdout,
                format!("{name}\n").as_bytes()
            );
            assert_eq!(
                ok(root, reader, &["-xOf", "-", name], Some(&archive.stdout)).stdout,
                payload
            );
        }
    }
}

#[test]
fn gnu_tar_plain_archive_mutations_preserve_members_and_records() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar mutation test");
        return;
    }
    let long = "long".repeat(30);
    fs::write(root.join(&long), b"long-name member").unwrap();
    for name in ["a", "b", "c"] {
        fs::write(root.join(name), name).unwrap();
        xc_core::times::set_file_mtime(root.join(name), filetime::FileTime::from_unix_time(100, 0))
            .unwrap();
    }
    ok(root, "tar", &["-cf", "gnu.tar", "a", &long], None);
    ok(root, "tar", &["-cf", "appendix.tar", "c"], None);
    fs::copy(root.join("gnu.tar"), root.join("original.tar")).unwrap();
    ok(root, XCT, &["-rf", "gnu.tar", "b"], None);
    ok(root, XCT, &["--update", "-f", "gnu.tar", "a"], None);
    xc_core::times::set_file_mtime(root.join("a"), filetime::FileTime::from_unix_time(200, 0))
        .unwrap();
    ok(root, XCT, &["-uf", "gnu.tar", "a"], None);
    ok(root, XCT, &["-Af", "gnu.tar", "appendix.tar"], None);
    ok(root, XCT, &["--delete", "-f", "gnu.tar", "a"], None);
    let expected = format!("{long}\nb\nc\n");
    let listed = ok(root, "tar", &["-tf", "gnu.tar"], None);
    assert_eq!(listed.stdout, expected.as_bytes());
    let output = ok(root, "tar", &["-xOf", "gnu.tar", &long], None);
    assert_eq!(output.stdout, b"long-name member");
    let verify = ok(root, XCT, &["-cvWf", "v.tar", "b"], None);
    assert_eq!(verify.stdout, b"b\nVerify b\n");
    let compressed = ok(root, XC, &["create", "-", "--format", "tar.gz", "a"], None);
    fs::write(root.join("compressed"), &compressed.stdout).unwrap();
    assert!(
        !cmd(root, XCT, &["-rf", "compressed", "b"], None)
            .status
            .success()
    );
    assert_eq!(
        fs::read(root.join("compressed")).unwrap(),
        compressed.stdout
    );
}

#[test]
fn gnu_tar_delete_filter_matches_reference_records() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar delete filter differential test");
        return;
    }
    let long = "long-".repeat(35);
    for name in ["a", "b", "c", &long] {
        fs::write(root.join(name), name).unwrap();
    }
    symlink(&long, root.join("link")).unwrap();
    fs::write(root.join("list"), b"a\n").unwrap();
    let check = |incoming: &[u8], options: &[&str]| {
        let mut args = vec!["--delete", "-f", "-"];
        args.extend(options);
        let expected = cmd(root, "tar", &args, Some(incoming));
        let got = cmd(root, XCT, &args, Some(incoming));
        assert_eq!(got.status.code(), expected.status.code(), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&got.stderr),
            String::from_utf8_lossy(&expected.stderr).replace("tar: ", "xct: "),
            "{args:?}"
        );
        assert_eq!(got.stdout.len(), expected.stdout.len(), "{args:?}");
        assert!(
            got.stdout == expected.stdout,
            "stored records differ for {args:?}"
        );
        got
    };

    let plain = ok(root, "tar", &["-cf", "-", "a", "b", "a", "c"], None).stdout;
    let without = check(&plain, &["a"]);
    assert_eq!(
        ok(root, "tar", &["-tf", "-"], Some(&without.stdout)).stdout,
        b"b\nc\n"
    );
    assert!(check(&plain, &[]).stdout.is_empty());
    assert!(check(&plain, &["absent"]).stdout.is_empty());
    for options in [
        &["--occurrence=2", "a"][..],
        &["--occurrence=3", "a"],
        &["a", "absent"],
        &["--exclude=b", "b"],
        &["--wildcards", "[ab]"],
        &["--ignore-zeros", "a"],
        &["--auto-compress", "a"],
        &["-v", "-R", "a"],
        &["-T", "list"],
        &["-b1", "a"],
        &["-b4", "absent"],
    ] {
        check(&plain, options);
    }
    let mut custom_padding = plain.clone();
    custom_padding[1537..2048].fill(0x3a);
    let kept = check(&custom_padding, &["a"]);
    assert_eq!(&kept.stdout[513..1024], &[0x3a; 511]);
    let joined = [plain.as_slice(), plain.as_slice()].concat();
    let kept = check(&joined, &["--ignore-zeros", "a"]);
    assert_eq!(
        ok(root, "tar", &["-tf", "-"], Some(&kept.stdout)).stdout,
        b"b\nc\nb\nc\n"
    );

    for format in ["gnu", "posix"] {
        let labelled = ok(
            root,
            "tar",
            &[
                "-cf", "-", "--format", format, "-V", "seed", "a", &long, "link", "b",
            ],
            None,
        )
        .stdout;
        check(&labelled, &[]);
        check(&labelled, &["absent"]);
        check(&labelled, &["-V", "wrong", "a"]);
        for options in [&["a"][..], &["-V", "seed", "a"], &["-b1", "a"]] {
            let kept = check(&labelled, options);
            let list = ok(root, "tar", &["-tf", "-"], Some(&kept.stdout));
            assert!(
                list.stdout
                    .ends_with(format!("{long}\nlink\nb\n").as_bytes())
            );
        }
        check(&labelled, &[&long, "link"]);
    }

    let sparse = fs::File::create(root.join("sparse")).unwrap();
    sparse.set_len(4 * 1024 * 1024).unwrap();
    {
        use std::os::unix::fs::FileExt;
        sparse.write_all_at(b"first", 128 * 1024).unwrap();
        sparse.write_all_at(b"last", 3 * 1024 * 1024).unwrap();
    }
    for (format, version) in [
        ("gnu", None),
        ("posix", Some("--sparse-version=0.0")),
        ("posix", Some("--sparse-version=0.1")),
        ("posix", Some("--sparse-version=1.0")),
    ] {
        let mut args = vec!["-cf", "-", "--format", format, "--sparse"];
        args.extend(version);
        args.extend(["a", "sparse", "b"]);
        let archived = ok(root, "tar", &args, None).stdout;
        let kept = if format == "gnu" {
            check(&archived, &["a", "b"])
        } else {
            // The GNU 1.35 delete filter can crash on a PAX sparse map.
            // Use its independent list and extract paths as the oracle.
            ok(
                root,
                XCT,
                &["--delete", "-f", "-", "a", "b"],
                Some(&archived),
            )
        };
        let list = ok(root, "tar", &["-tf", "-"], Some(&kept.stdout));
        assert_eq!(list.stdout, b"sparse\n");
        let data = ok(root, "tar", &["-xOf", "-", "sparse"], Some(&kept.stdout));
        assert_eq!(data.stdout.len(), 4 * 1024 * 1024);
        assert_eq!(&data.stdout[128 * 1024..128 * 1024 + 5], b"first");
        assert_eq!(&data.stdout[3 * 1024 * 1024..3 * 1024 * 1024 + 4], b"last");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn xct_delete_filter_streams_before_input_closes() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let payload = vec![0x4a; 128 * 1024];
    fs::write(root.join("keep"), &payload).unwrap();
    fs::write(root.join("remove"), b"not kept").unwrap();
    let archive = ok(root, XCT, &["-cf", "-", "-b4", "keep", "remove"], None).stdout;
    let mut child = Command::new(XCT)
        .current_dir(root)
        .env_remove("TAR_OPTIONS")
        .args(["--delete", "-f", "-", "-b4", "remove"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.as_mut().unwrap();
    let started = 4 * 1024;
    stdin.write_all(&archive[..started]).unwrap();
    let mut poll = libc::pollfd {
        fd: stdout.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll points to one initialized descriptor record.
    assert_eq!(
        unsafe { libc::poll(&mut poll, 1, 5000) },
        1,
        "filter did not emit a record while input was open"
    );
    let mut complete = vec![0; 2048];
    stdout.read_exact(&mut complete).unwrap();
    assert_eq!(complete, archive[..2048]);
    let tail = std::thread::scope(|scope| {
        let trailing = &archive[started..];
        let send = scope.spawn(move || stdin.write_all(trailing));
        let output = child.wait_with_output().unwrap();
        send.join().unwrap().unwrap();
        output
    });
    assert!(
        tail.status.success(),
        "{}",
        String::from_utf8_lossy(&tail.stderr)
    );
    complete.extend(tail.stdout);
    assert_eq!(
        ok(root, XCT, &["-tf", "-"], Some(&complete)).stdout,
        b"keep\n"
    );
    assert_eq!(
        ok(root, XCT, &["-xOf", "-"], Some(&complete)).stdout,
        payload
    );

    let short = cmd(
        root,
        XCT,
        &["--delete", "-f", "-", "keep"],
        Some(&archive[..4096]),
    );
    assert_eq!(short.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&short.stderr).contains("truncated tar member"));
    let gz = ok(root, XCT, &["-czf", "-", "keep"], None).stdout;
    let compressed = cmd(root, XCT, &["--delete", "-f", "-", "keep"], Some(&gz));
    assert_eq!(compressed.status.code(), Some(2));
    assert!(compressed.stdout.is_empty());
    let explicit = cmd(root, XCT, &["--delete", "-zf", "-", "keep"], Some(&gz));
    assert_eq!(explicit.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&explicit.stderr).contains("Cannot update compressed archives")
    );
}

#[test]
fn xc_does_not_require_rar_installed_to_report_a_useful_error() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("a"), b"payload").unwrap();
    let output = Command::new(XC)
        .args(["create", "out.rar", "a"])
        .current_dir(root)
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("install rar"));
    assert!(!root.join("out.rar").exists());
}

#[test]
fn gnu_tar_135_catalog_covers_help_and_reports_pending_options() {
    use std::collections::HashMap;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let matrix = include_str!("../../../docs/xct-options.tsv");
    let mut options = HashMap::new();
    let mut pending = Vec::new();
    for row in matrix.lines().skip(1) {
        let fields: Vec<_> = row.split('\t').collect();
        assert_eq!(fields.len(), 8, "{row}");
        assert!(
            matches!(fields[3], "none" | "optional" | "required"),
            "{row}"
        );
        assert!(
            matches!(fields[4], "pending" | "preview" | "fixture"),
            "{row}"
        );
        assert!(
            matches!(fields[5], "XCT-2" | "XCT-3" | "XCT-4" | "XCT-5"),
            "{row}"
        );
        assert!(!fields[6].is_empty() && !fields[7].is_empty(), "{row}");
        let spellings = fields[1]
            .split(',')
            .filter(|item| *item != "-")
            .map(|name| format!("--{name}"))
            .chain((fields[2] != "-").then(|| format!("-{}", fields[2])));
        for spelling in spellings {
            assert!(
                options.insert(spelling.clone(), fields[3]).is_none(),
                "{spelling}"
            );
            if fields[4] == "pending" {
                pending.push((spelling, fields[3], fields[5]));
            }
        }
    }
    if gnu_tar(root)
        && cmd(root, "tar", &["--version"], None)
            .stdout
            .starts_with(b"tar (GNU tar) 1.35\n")
    {
        let help = ok(root, "tar", &["--help"], None);
        for line in String::from_utf8(help.stdout).unwrap().lines() {
            if (!line.starts_with("  -") && !line.starts_with("      --"))
                || line.trim_start().starts_with("-[0-7][lmh]")
            {
                continue;
            }
            let mut tokens = Vec::new();
            for token in line.split_ascii_whitespace() {
                tokens.push(token);
                if !token.ends_with(',') {
                    break;
                }
            }
            let arity = if tokens.iter().any(|token| token.contains("[=")) {
                "optional"
            } else if tokens.iter().any(|token| token.contains('=')) {
                "required"
            } else {
                "none"
            };
            for spelling in tokens.into_iter().map(|token| {
                token
                    .trim_end_matches(',')
                    .split(['[', '='])
                    .next()
                    .unwrap()
            }) {
                assert_eq!(
                    options.remove(spelling),
                    Some(arity),
                    "GNU 1.35 help option {spelling}"
                );
            }
        }
        // The only supported reference spellings not printed in --help are
        // the ten legacy drive selectors defined directly by GNU tar.
        let mut hidden = options.into_iter().collect::<Vec<_>>();
        hidden.sort_unstable();
        assert_eq!(
            hidden,
            (0..=9)
                .map(|number| (format!("-{number}"), "none"))
                .collect::<Vec<_>>()
        );
    } else {
        eprintln!("skipping comparison with GNU tar 1.35 --help");
    }
    for (spelling, arity, owner) in pending {
        let args = if arity == "required" {
            vec![spelling.as_str(), "placeholder"]
        } else {
            vec![spelling.as_str()]
        };
        let report = cmd(root, XCT, &args, None);
        let message = String::from_utf8_lossy(&report.stderr);
        assert_eq!(report.status.code(), Some(2), "{spelling}: {message}");
        assert!(
            message.contains("recognized but not implemented") && message.contains(owner),
            "{spelling}: {message}"
        );
    }
}

#[test]
fn gnu_tar_tar_stream_formats() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::create_dir_all(root.join("dir")).unwrap();
    fs::write(root.join("dir/file"), b"tar stream interoperability").unwrap();
    for (format, flag) in [
        ("tar", None),
        ("tar.gz", Some("-z")),
        ("tar.bz2", Some("-j")),
        ("tar.xz", Some("-J")),
        ("tar.zst", Some("--zstd")),
    ] {
        if format == "tar.zst" && !present("zstd") {
            eprintln!("skipping zstd tar interoperability");
            continue;
        }
        let filename = format!("archive.{format}");
        let named = ok(root, XC, &["create", &filename, "dir"], None);
        assert!(named.stdout.is_empty());
        let listed = ok(root, "tar", &["tf", &filename], None);
        assert_eq!(listed.stdout, b"dir/\ndir/file\n");
        assert_eq!(
            ok(root, "tar", &["-xOf", &filename, "dir/file"], None).stdout,
            b"tar stream interoperability"
        );
        for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
            let create = ["-cf", "-"]
                .into_iter()
                .chain(flag)
                .chain(["dir"])
                .collect::<Vec<_>>();
            let bytes = ok(root, writer, &create, None);
            let list = ["-tf", "-"].into_iter().chain(flag).collect::<Vec<_>>();
            assert_eq!(
                ok(root, reader, &list, Some(&bytes.stdout)).stdout,
                b"dir/\ndir/file\n"
            );
            let extract = ["-xOf", "-"]
                .into_iter()
                .chain(flag)
                .chain(["dir/file"])
                .collect::<Vec<_>>();
            assert_eq!(
                ok(root, reader, &extract, Some(&bytes.stdout)).stdout,
                b"tar stream interoperability"
            );
            if writer == "tar" {
                assert_eq!(
                    ok(root, XC, &["list", "-"], Some(&bytes.stdout)).stdout,
                    b"dir/\ndir/file\n"
                );
                fs::write(root.join("reference"), &bytes.stdout).unwrap();
                let dest = format!("reference-{format}");
                ok(root, XC, &["extract", "reference", "-C", &dest], None);
                assert_eq!(
                    fs::read(root.join(dest).join("dir/file")).unwrap(),
                    b"tar stream interoperability"
                );
            }
        }
    }
}

#[test]
fn gnu_tar_auto_compress_matches_suffixes_and_option_precedence() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar automatic compression comparison");
        return;
    }
    let data = b"automatic compression follows the archive name\n";
    fs::write(root.join("member"), data).unwrap();
    let cases: &[(&str, &str, &[u8], &[&str])] = &[
        ("archive.taz", "gzip", b"\x1f\x8b", &["-a"]),
        ("archive.tgz", "gzip", b"\x1f\x8b", &["--auto-compress"]),
        (".gz", "gzip", b"\x1f\x8b", &["-a"]),
        ("archive.tz2", "bzip2", b"BZh", &["-a"]),
        ("archive.tbz", "bzip2", b"BZh", &["-a"]),
        ("archive.tbz2", "bzip2", b"BZh", &["-a"]),
        ("archive.txz", "xz", b"\xfd7zXZ\0", &["-a"]),
        ("archive.tzst", "zstd", b"\x28\xb5\x2f\xfd", &["-a"]),
        ("archive.tlz", "lzma", b"\x5d\0\0", &["-a"]),
        ("archive.Z", "compress", b"\x1f\x9d", &["-a"]),
        ("archive.taZ", "compress", b"\x1f\x9d", &["-a"]),
        ("archive.lz", "lzip", b"LZIP", &["-a"]),
        ("archive.lzo", "lzop", b"\x89LZO", &["-a"]),
        ("archive.GZ", "", b"member\0", &["-a"]),
        ("archive.tar.zstd", "", b"member\0", &["-a"]),
        ("archive.unknown", "gzip", b"\x1f\x8b", &["-a", "-z"]),
        ("archive.tar", "gzip", b"\x1f\x8b", &["-a", "-z"]),
        ("archive.tar", "gzip", b"\x1f\x8b", &["-z", "-I", "gzip"]),
        ("archive.tar", "gzip", b"\x1f\x8b", &["-I", "gzip", "-z"]),
        ("archive.xz", "xz", b"\xfd7zXZ\0", &["-z", "-a"]),
        ("archive.xz", "xz", b"\xfd7zXZ\0", &["-a", "-z"]),
        ("archive.gz", "", b"member\0", &["-a", "--no-auto-compress"]),
        (
            "archive.xz",
            "gzip",
            b"\x1f\x8b",
            &["-a", "--no-auto-compress", "-z"],
        ),
        (
            "archive.gz",
            "gzip",
            b"\x1f\x8b",
            &["--no-auto-compress", "-a"],
        ),
    ];
    for &(name, helper, signature, flags) in cases {
        if !helper.is_empty() && !present(helper) {
            eprintln!("skipping automatic compression for {name}: {helper} not installed");
            continue;
        }
        for (producer, consumer) in [("tar", XCT), (XCT, "tar")] {
            let args = ["-cf", name]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["member"])
                .collect::<Vec<_>>();
            ok(root, producer, &args, None);
            let bytes = fs::read(root.join(name)).unwrap();
            // Some GNU builds configure the .lzma/.tlz writer to use xz.
            assert!(
                bytes.starts_with(signature)
                    || helper == "lzma" && producer == "tar" && bytes.starts_with(b"\xfd7zXZ\0"),
                "{producer} {args:?}: {:x?}",
                &bytes[..bytes.len().min(8)]
            );
            assert_eq!(ok(root, consumer, &["-xOf", name], None).stdout, data);
        }
    }
    for producer in ["tar", XCT] {
        let out = ok(root, producer, &["-caf", "-", "member"], None);
        assert!(out.stdout.starts_with(b"member\0"));
        let opts = ["-cf", "-", "-a", "-z", "member"];
        if present("gzip") {
            let out = ok(root, producer, &opts, None);
            assert!(out.stdout.starts_with(b"\x1f\x8b"));
        }
        if present("gzip") && present("xz") {
            for (flags, signature) in [
                (&[][..], &b"\xfd7zXZ\0"[..]),
                (&["--no-auto-compress"][..], &b"\x1f\x8b"[..]),
            ] {
                let result = Command::new(producer)
                    .current_dir(root)
                    .env("LC_ALL", "C")
                    .env("TAPE", "default.xz")
                    .env("TAR_OPTIONS", "-z -a")
                    .arg("-c")
                    .args(flags)
                    .arg("member")
                    .output()
                    .unwrap();
                assert!(result.status.success(), "{producer} {flags:?}: {result:?}");
                assert!(
                    fs::read(root.join("default.xz"))
                        .unwrap()
                        .starts_with(signature)
                );
            }
        }
    }
    for args in [
        &["-cajzf", "archive.xz", "member"][..],
        &["-cazf", "archive.gz", "-I", "gzip -1", "member"],
        &["-czWaf", "archive.xz", "member"],
        &["-cMiazf", "archive.xz", "member"],
    ] {
        same_tar_result(root, args);
    }
}

#[test]
fn gnu_tar_auto_compress_finishes_the_first_volume_before_writing_plain_continuations() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) || !present("gzip") {
        eprintln!("skipping GNU tar compressed first-volume comparison");
        return;
    }
    let data: Vec<_> = std::iter::successors(Some(117_u32), |n| {
        Some(n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223))
    })
    .take(21_000)
    .map(|n| (n >> 24) as u8)
    .collect();
    let tail = b"stored after the member spanning volumes\n";
    fs::write(root.join("large"), &data).unwrap();
    fs::write(root.join("tail"), tail).unwrap();
    let server = remote_test_transport(root);

    for (writer, reader, run) in [("tar", XCT, "gnu"), (XCT, "tar", "rust")] {
        for style in ["gnu", "pax"] {
            for remote in [false, true] {
                let transport = if remote {
                    let Some(rmt) = &server else { continue };
                    vec!["--rsh-command=./transport", "--rmt-command", rmt]
                } else {
                    Vec::new()
                };
                let prefix = format!("{run}-{style}-{remote}");
                let volumes: Vec<_> = (1..=8).map(|i| format!("{prefix}-{i}.tgz")).collect();
                let first = if remote {
                    format!("archiver@localhost:{}", volumes[0])
                } else {
                    volumes[0].clone()
                };
                let number = format!("{prefix}.number");
                let mut args = vec!["-caM", "-b4", "-L12b", "-H", style, "-V", "label"];
                args.extend(transport.iter().copied());
                args.extend(["--volno-file", &number, "-f", &first]);
                for name in &volumes[1..] {
                    args.extend(["-f", name]);
                }
                args.extend(["large", "tail"]);
                ok(root, writer, &args, None);

                let first_raw = fs::read(root.join(&volumes[0])).unwrap();
                assert!(first_raw.starts_with(b"\x1f\x8b"), "{writer} {args:?}");
                if remote {
                    assert_eq!(first_raw.len() % 2048, 0);
                }
                let decoded = ok(root, "gzip", &["-dc"], Some(&first_raw)).stdout;
                assert_eq!(decoded.len(), 6144, "{writer} -L counts tar bytes");
                let flat_first = format!("{prefix}-decoded.tar");
                fs::write(root.join(&flat_first), decoded).unwrap();

                let present: Vec<_> = volumes[1..]
                    .iter()
                    .take_while(|name| root.join(name).exists())
                    .collect();
                assert!(present.len() > 1, "{writer}: expected continuations");
                let saved_number = fs::read_to_string(root.join(&number)).unwrap();
                assert_eq!(
                    saved_number.trim().parse::<usize>().unwrap(),
                    present.len() + 1
                );
                let mut extract = vec!["-xOM", "-b4", "-f", &flat_first];
                for name in present {
                    let raw = fs::read(root.join(name)).unwrap();
                    assert!(
                        !raw.starts_with(b"\x1f\x8b"),
                        "{writer} recompressed {name}"
                    );
                    assert_eq!(raw.len() % 2048, 0);
                    extract.extend(["-f", name]);
                }
                extract.extend(["large", "tail"]);
                let restored = ok(root, reader, &extract, None).stdout;
                assert_eq!(restored.len(), data.len() + tail.len());
                assert!(restored.starts_with(&data) && restored.ends_with(tail));
            }
        }
    }

    // If all data fits, the compressor sees an ordinary complete archive,
    // and the second named destination must never be opened.
    for writer in ["tar", XCT] {
        ok(
            root,
            writer,
            &["-caM", "-f", "small.taz", "-f", "unused.tar", "tail"],
            None,
        );
        assert!(!root.join("unused.tar").exists());
        assert_eq!(ok(root, "tar", &["-xOf", "small.taz"], None).stdout, tail);
    }
}

#[test]
fn xct_finishes_the_first_volume_filter_before_opening_the_next_volume() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("source"), vec![b'a'; 21_000]).unwrap();
    fs::write(
        root.join("lzip"),
        b"#!/bin/sh\ncat >/dev/null\nprintf 'first-volume compressor failed\\n' >&2\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(root.join("lzip"), fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(root.to_owned()).chain(std::env::split_paths(&path)))
            .unwrap();
    let result = Command::new(XCT)
        .current_dir(root)
        .env("PATH", path)
        .env_remove("TAR_OPTIONS")
        .args([
            "-caM",
            "-b4",
            "-L12b",
            "-f",
            "first.lz",
            "-f",
            "next.tar",
            "--remove-files",
            "source",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("first-volume compressor failed"));
    assert!(!root.join("next.tar").exists());
    assert_eq!(fs::read(root.join("source")).unwrap(), vec![b'a'; 21_000]);
}

#[test]
fn gnu_tar_auto_compress_verify_reports_unavailable_readback() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) || !present("gzip") {
        eprintln!("skipping GNU tar suffix-compressed verification comparison");
        return;
    }
    let data = b"verify compression when the suffix chooses the codec\n";
    fs::write(root.join("source"), data).unwrap();
    same_tar_result(root, &["-cvaWf", "inferred.taz", "source"]);
    let first = ok(root, "tar", &["-xOf", "inferred.taz"], None);
    assert_eq!(first.stdout, data);
    same_tar_result(root, &["-cvaWf", "plain.tar", "source"]);
    same_tar_result(
        root,
        &["-cvaWf", "plain.gz", "--no-auto-compress", "source"],
    );

    if let Some(server) = remote_test_transport(root) {
        let args = [
            "--rsh-command=./transport",
            "--rmt-command",
            &server,
            "-cvaWf",
            "archiver@localhost:remote.taz",
            "source",
        ];
        same_tar_result(root, &args);
        let remote = ok(root, "tar", &["-xOf", "remote.taz"], None);
        assert_eq!(remote.stdout, data);
    }

    let kept = ok(
        root,
        XCT,
        &["-caWf", "retained.taz", "--remove-files", "source"],
        None,
    );
    assert_eq!(
        kept.stderr,
        b"xct: retained.taz: Warning: Cannot seek: Illegal seek\n"
    );
    assert_eq!(fs::read(root.join("source")).unwrap(), data);
    assert_eq!(
        ok(root, "tar", &["-xOf", "retained.taz"], None).stdout,
        data
    );
}

#[test]
fn gnu_tar_auto_compress_does_not_select_a_filter_for_edits() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar compression selection during archive edits");
        return;
    }
    fs::write(root.join("original"), b"first\n").unwrap();
    fs::write(root.join("extra"), b"second\n").unwrap();
    ok(root, "tar", &["-cf", "source.tar", "extra"], None);
    let original = ok(root, "tar", &["-cf", "-", "original"], None).stdout;
    for (edit, operand, listing) in [
        ("-r", "extra", &b"original\nextra\n"[..]),
        ("-u", "extra", &b"original\nextra\n"[..]),
        ("-A", "source.tar", &b"original\nextra\n"[..]),
        ("--delete", "original", &b""[..]),
    ] {
        for exe in ["tar", XCT] {
            fs::write(root.join("archive.gz"), &original).unwrap();
            ok(root, exe, &[edit, "-a", "-f", "archive.gz", operand], None);
            let edited = fs::read(root.join("archive.gz")).unwrap();
            assert_eq!(
                ok(root, "tar", &["-tf", "-"], Some(&edited)).stdout,
                listing
            );
        }
    }
    for exe in ["tar", XCT] {
        let filtered = ok(
            root,
            exe,
            &["--delete", "-af", "-", "original"],
            Some(&original),
        );
        assert!(
            ok(root, "tar", &["-tf", "-"], Some(&filtered.stdout))
                .stdout
                .is_empty()
        );
    }
    fs::write(root.join("archive.gz"), &original).unwrap();
    for args in [
        &["-razf", "archive.gz", "extra"][..],
        &["-uazf", "archive.gz", "extra"],
        &["-Aazf", "archive.gz", "source.tar"],
        &["--delete", "-azf", "archive.gz", "original"],
    ] {
        same_tar_result(root, args);
        assert_eq!(fs::read(root.join("archive.gz")).unwrap(), original);
    }
}

#[test]
fn gnu_tar_named_reads_prefer_headers_then_magic_then_suffix() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar named compression detection comparison");
        return;
    }
    let data: Vec<_> = std::iter::successors(Some(17_u32), |n| {
        Some(n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223))
    })
    .take(8192)
    .map(|n| (n >> 24) as u8)
    .collect();
    fs::write(root.join("LZIP-member"), &data).unwrap();
    let plain = ok(root, "tar", &["-cf", "-", "LZIP-member"], None).stdout;
    fs::write(root.join("plain.gz"), &plain).unwrap();
    if present("gzip") {
        let compressed = ok(root, "gzip", &["-c"], Some(&plain)).stdout;
        fs::write(root.join("disagree.bz2"), compressed).unwrap();
    }
    if present("xz") {
        let unusual = ok(
            root,
            "xz",
            &["--format=lzma", "--lzma1=dict=1MiB,lc=2", "-c"],
            Some(&plain),
        )
        .stdout;
        // The uncommon LC value changes the LZMA property byte, so this
        // archive is recognized by its suffix, not its usual magic bytes.
        assert_eq!(unusual[0], 0x5c);
        fs::write(root.join("fallback.lzma"), unusual).unwrap();
    }
    let server = remote_test_transport(root);
    for archive in ["plain.gz", "disagree.bz2", "fallback.lzma"] {
        if !root.join(archive).is_file() {
            continue;
        }
        let remote = format!("archiver@localhost:{archive}");
        for named in std::iter::once(vec!["-xOf", archive]).chain(server.as_deref().map(|rmt| {
            vec![
                "--rsh-command=./transport",
                "--rmt-command",
                rmt,
                "-xOf",
                &remote,
            ]
        })) {
            for flags in [&[][..], &["-a"][..], &["--no-auto-compress"][..]] {
                let args = named
                    .iter()
                    .copied()
                    .chain(flags.iter().copied())
                    .collect::<Vec<_>>();
                for exe in ["tar", XCT] {
                    assert_eq!(ok(root, exe, &args, None).stdout, data);
                }
            }
        }
    }
}

#[test]
fn gnu_tar_empty_and_large_members_interoperate() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar empty and large archive interoperability");
        return;
    }
    for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
        let empty = ok(root, writer, &["-cf", "-", "-T", "/dev/null"], None);
        assert!(
            ok(root, reader, &["-tf", "-"], Some(&empty.stdout))
                .stdout
                .is_empty()
        );
        ok(root, reader, &["-xf", "-"], Some(&empty.stdout));
        if writer == "tar" {
            assert!(
                ok(root, XC, &["list", "-"], Some(&empty.stdout))
                    .stdout
                    .is_empty()
            );
            ok(
                root,
                XC,
                &["extract", "-", "-C", "empty"],
                Some(&empty.stdout),
            );
            if root.join("empty").exists() {
                assert_eq!(fs::read_dir(root.join("empty")).unwrap().count(), 0);
            }
        }
    }

    // Span thousands of records with data that changes at both byte and block level.
    let source = root.join("large");
    let mut file = fs::File::create(&source).unwrap();
    for block in 0..4096_u32 {
        let mut data = [0; 4096];
        for (offset, word) in data.chunks_exact_mut(4).enumerate() {
            word.copy_from_slice(&(block.rotate_left(12) ^ (offset as u32)).to_le_bytes());
        }
        file.write_all(&data).unwrap();
    }
    drop(file);
    fs::write(root.join("blank"), []).unwrap();
    for (writer, reader) in [("tar", XC), (XC, "tar")] {
        let (create, extract) = if writer == XC {
            ("create", "-xf")
        } else {
            ("-cf", "extract")
        };
        ok(root, writer, &[create, "large.tar", "large", "blank"], None);
        let dest = root.join("restored");
        if reader == "tar" {
            fs::create_dir(&dest).unwrap();
        }
        ok(
            root,
            reader,
            &[extract, "large.tar", "-C", "restored"],
            None,
        );
        let same = cmd(root, "cmp", &["large", "restored/large"], None);
        assert!(same.status.success());
        assert_eq!(fs::metadata(dest.join("blank")).unwrap().len(), 0);
        fs::remove_dir_all(dest).unwrap();
        fs::remove_file(root.join("large.tar")).unwrap();
    }
}

#[test]
fn xc_ends_quietly_by_sigpipe_when_stdout_closes() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("tree")).unwrap();
    for i in 0..64 {
        fs::write(root.join(format!("tree/file-{i:02}")), vec![b'x'; 4096]).unwrap();
    }
    for archive in ["tree.tar", "tree.zip"] {
        ok(root, XC, &["create", archive, "tree"], None);
    }
    ok(root, XC, &["compress", "tree/file-00", "file.zst"], None);
    for args in [
        &["list", "tree.tar"][..],
        &["list", "tree.zip"],
        &["create", "-", "--format=tar.zst", "tree"],
        &["create", "-", "--format=zip", "tree"],
        &["create", "-", "--format=7z", "tree"],
        &["decompress", "file.zst", "-"],
        &["compress", "tree/file-00", "-", "--format=xz"],
    ] {
        // Every write meets a reader that has already gone, as with `| head`.
        let (closed, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let out = Command::new(XC)
            .args(["--progress=never"])
            .args(args)
            .current_dir(root)
            .stdout(Stdio::from(OwnedFd::from(closed)))
            .output()
            .unwrap();
        assert_eq!(
            out.status.signal(),
            Some(libc::SIGPIPE),
            "{args:?}: {out:?}"
        );
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
    }
    // Other failures still explain themselves.
    let missing = cmd(root, XC, &["list", "missing.tar"], None);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("missing.tar"));
}

#[test]
fn xc_cli_detects_content_and_explains_stream_requirements() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("file"), b"archive content").unwrap();
    let help = ok(root, XC, &["--help"], None);
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("xc create backup.tar.zst") && help.contains("| xc list -"));
    ok(
        root,
        XC,
        &[
            "create",
            "no-extension",
            "--format=zip",
            "--level=0",
            "file",
        ],
        None,
    );
    assert_eq!(
        ok(root, XC, &["list", "no-extension"], None).stdout,
        b"file\n"
    );
    let archive = fs::read(root.join("no-extension")).unwrap();
    let error = cmd(root, XC, &["list", "-"], Some(&archive));
    assert_eq!(error.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&error.stderr).contains("needs an archive file"));
    ok(
        root,
        XC,
        &["create", "misleading.zip", "--format=tar.gz", "file"],
        None,
    );
    assert!(
        fs::read(root.join("misleading.zip"))
            .unwrap()
            .starts_with(&[0x1f, 0x8b])
    );
    let error = cmd(root, XC, &["create", "unknown", "file"], None);
    assert_eq!(error.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&error.stderr).contains("specify --format"));
}

#[test]
fn xc_detects_fragmented_signatures_on_named_pipes() {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let fifo = root.join("fifo");
    let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: The path is a terminated string in a private temporary directory.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    fs::write(root.join("member"), b"short pipe chunks").unwrap();

    for (format, success) in [("tar.gz", true), ("zip", false)] {
        let archive = ok(
            root,
            XC,
            &["create", "-", "--format", format, "member"],
            None,
        )
        .stdout;
        // An O_RDWR handle lets the test open the FIFO without racing the
        // client. Wait for the first byte to be read before sending the rest.
        let mut writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let mut child = Command::new(XC)
            .args(["list", "fifo"])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writer.write_all(&archive[..1]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut pending = 0;
            // SAFETY: FIONREAD writes a C int into the supplied storage.
            let status = unsafe { libc::ioctl(writer.as_raw_fd(), libc::FIONREAD, &mut pending) };
            if status == 0 && pending == 0 {
                break;
            }
            if status != 0 || Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("archive reader did not consume its first byte ({format})");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        writer.write_all(&archive[1..]).unwrap();
        drop(writer);
        let received = child.wait_with_output().unwrap();
        assert_eq!(received.status.success(), success);
        if success {
            assert_eq!(received.stdout, b"member\n");
        } else {
            assert!(String::from_utf8_lossy(&received.stderr).contains("needs a seekable file"));
        }
    }
}

#[test]
fn gnu_tar_named_pipe_compression_round_trips_record_padded_archives() {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar named pipe comparison");
        return;
    }
    let data: Vec<_> = std::iter::successors(Some(617_u32), |n| {
        Some(n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223))
    })
    .take(3001)
    .map(|n| (n >> 24) as u8)
    .collect();
    fs::write(root.join("file"), &data).unwrap();
    make_fifo(root, "archive");
    symlink("archive", root.join("archive.tgz")).unwrap();
    let open = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(root.join("archive"))
            .unwrap()
    };
    let read_archive = |program, args: &[&str], raw: &[u8]| {
        let mut fifo = open();
        let mut child = fifo_child(root, program, args);
        fifo.write_all(raw).unwrap();
        wait_for_fifo_consumption(&fifo, &mut child);
        drop(fifo);
        fifo_output(child)
    };
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("gzip", &["-z"], &["-z"]),
        ("bzip2", &["-j"], &["-j"]),
        ("xz", &["-J"], &["-J"]),
        ("zstd", &["--zstd"], &["--zstd"]),
        ("lzma", &["--lzma"], &["--lzma"]),
        ("lzip", &["--lzip"], &["--lzip"]),
        ("gzip", &["-I", "gzip -1"], &["-z"]),
        ("gzip", &["-a", "--backup=simple"], &["-z"]),
    ];
    for &(helper, write_flags, read_flags) in cases {
        if !present(helper) {
            eprintln!("skipping named pipe test for {helper}: helper not installed");
            continue;
        }
        for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
            let args = ["-cf", "archive.tgz", "-b4"]
                .into_iter()
                .chain(write_flags.iter().copied())
                .chain(["file"])
                .collect::<Vec<_>>();
            let mut fifo = open();
            let mut child = fifo_child(root, writer, &args);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut raw = Vec::new();
            let mut buffer = [0; 8192];
            loop {
                match fifo.read(&mut buffer) {
                    Ok(n) => raw.extend_from_slice(&buffer[..n]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if child.try_wait().unwrap().is_some() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(error) => panic!("reading archive FIFO: {error}"),
                }
                if std::time::Instant::now() >= deadline {
                    stop_fifo_child(&mut child);
                    panic!("{writer} did not finish {args:?}");
                }
            }
            let produced = fifo_output(child);
            drop(fifo);
            assert!(produced.status.success(), "{writer} {args:?}: {produced:?}");
            assert!(!raw.is_empty(), "{writer} failed to write into the FIFO");
            if writer == "tar" || helper != "lzma" {
                assert_eq!(raw.len() % 2048, 0, "{writer} {args:?}");
            }
            assert!(root.join("archive.tgz").is_symlink());
            assert!(!root.join("archive.tgz~").exists());

            let args = ["-xOf", "archive", "-b4"]
                .into_iter()
                .chain(read_flags.iter().copied())
                .collect::<Vec<_>>();
            let extracted = read_archive(reader, &args, &raw);
            assert!(
                extracted.status.success(),
                "{reader} {args:?}: {extracted:?}"
            );
            assert_eq!(extracted.stdout, data);

            if writer == "tar" && matches!(helper, "gzip" | "lzma" | "lzip") {
                let mut fifo = open();
                let mut child = fifo_child(root, XCT, &["-xOf", "archive", "-b4"]);
                fifo.write_all(&raw[..1]).unwrap();
                wait_for_fifo_consumption(&fifo, &mut child);
                fifo.write_all(&raw[1..]).unwrap();
                drop(fifo);
                let extracted = fifo_output(child);
                assert!(
                    extracted.status.success(),
                    "fragmented {helper}: {extracted:?}"
                );
                assert_eq!(extracted.stdout, data);
            }
            if writer == "tar" && helper == "gzip" {
                fs::write(root.join("padded.tgz"), &raw).unwrap();
                assert_eq!(ok(root, XCT, &["-xOf", "padded.tgz"], None).stdout, data);
                assert_eq!(ok(root, XCT, &["-xOzf", "-"], Some(&raw)).stdout, data);
                if write_flags == ["-z"] {
                    let mut damaged = raw;
                    let last = damaged.last_mut().unwrap();
                    assert_eq!(*last, 0);
                    *last = 7;
                    let rejected = read_archive(XCT, &["-xOzf", "archive"], &damaged);
                    assert_eq!(rejected.status.code(), Some(2));
                    assert!(
                        String::from_utf8_lossy(&rejected.stderr)
                            .contains("invalid compressed archive record padding")
                    );
                }
            }
        }
    }
}

#[test]
fn xct_finishes_fifo_label_checks_and_skips_unseekable_verification() {
    use std::io::Read;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("file"),
        b"kept until verification is actually done",
    )
    .unwrap();
    make_fifo(root, "archive");
    let mut fifo = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(root.join("archive"))
        .unwrap();
    let bytes = ok(root, XCT, &["-cf", "-", "-V", "demo", "file"], None).stdout;
    fs::write(
        root.join("decode"),
        b"#!/bin/sh\ndd iflag=fullblock bs=512 count=1 status=none\nexec cat\n",
    )
    .unwrap();
    fs::set_permissions(root.join("decode"), fs::Permissions::from_mode(0o700)).unwrap();
    let child = fifo_child(
        root,
        XCT,
        &["--test-label", "-f", "archive", "-I", "./decode", "demo"],
    );
    fifo.write_all(&bytes[..512]).unwrap();
    let label = fifo_output(child); // The producer can still write but the label reader must return.
    assert!(label.status.success(), "{label:?}");
    assert!(label.stdout.is_empty() && label.stderr.is_empty());

    let child = fifo_child(
        root,
        XCT,
        &["-cWf", "archive", "-b4", "--remove-files", "file"],
    );
    let output = fifo_output(child); // The short archive fits in the pipe buffer.
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        output.stderr,
        b"xct: archive: Warning: Cannot seek: Illegal seek\n"
    );
    assert!(root.join("file").exists());
    let mut raw = vec![0; 2048];
    fifo.read_exact(&mut raw).unwrap();
    assert_eq!(ok(root, XCT, &["-tf", "-"], Some(&raw)).stdout, b"file\n");
}

fn make_fifo(root: &Path, name: &str) {
    let path = root.join(name);
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the path is terminated and inside the private fixture directory.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn fifo_child(root: &Path, exe: &str, args: &[&str]) -> std::process::Child {
    use std::os::unix::process::CommandExt;

    Command::new(exe)
        .process_group(0)
        .current_dir(root)
        .env("LC_ALL", "C")
        .env_remove("TAR_OPTIONS")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn stop_fifo_child(child: &mut std::process::Child) {
    // SAFETY: fifo_child created a private process group for this fixture.
    unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    let _ = child.wait();
}

fn fifo_output(mut child: std::process::Child) -> Output {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            stop_fifo_child(&mut child);
            panic!("archive process did not complete on the named pipe");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    child.wait_with_output().unwrap()
}

fn wait_for_fifo_consumption(pipe: &fs::File, child: &mut std::process::Child) {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let timeout = Instant::now() + Duration::from_secs(5);
    loop {
        let mut pending: libc::c_int = 0;
        // SAFETY: FIONREAD writes one C int to this live pointer.
        let status = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut pending) };
        assert_eq!(status, 0);
        if pending == 0 {
            return;
        }
        if Instant::now() >= timeout {
            if child.try_wait().unwrap().is_none() {
                stop_fifo_child(child);
            }
            panic!("archive data wasn't consumed from the FIFO");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn gnu_tar_zero_record_handling() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::write(root.join("one"), b"a").unwrap();
    fs::write(root.join("two"), b"b").unwrap();
    let one = ok(root, "tar", &["-cf", "-", "one"], None);
    let two = ok(root, "tar", &["-cf", "-", "two"], None);
    let both = [one.stdout, two.stdout].concat();
    for options in [&["-Btf", "-"][..], &["-Bitf", "-"][..]] {
        let expected = ok(root, "tar", options, Some(&both));
        let actual = ok(root, XCT, options, Some(&both));
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.stderr, expected.stderr);
    }
}

#[test]
fn gnu_tar_archive_read_failures() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::write(root.join("present"), b"valid").unwrap();
    for ignore in [false, true] {
        let args = ["-cf", "-"]
            .into_iter()
            .chain(ignore.then_some("--ignore-failed-read"))
            .chain(["missing", "present"])
            .collect::<Vec<_>>();
        let expected = cmd(root, "tar", &args, None);
        let actual = cmd(root, XCT, &args, None);
        let expected_stderr = String::from_utf8_lossy(&expected.stderr)
            .lines()
            .map(|line| line.replacen("tar: ", "xct: ", 1))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(
            String::from_utf8_lossy(&actual.stderr).trim_end(),
            expected_stderr
        );
        assert_eq!(
            ok(root, "tar", &["-tf", "-"], Some(&actual.stdout)).stdout,
            b"present\n"
        );
    }
}

#[test]
fn gnu_tar_continues_after_unreadable_files_and_subdirectories() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar unreadable source comparison");
        return;
    }
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping unreadable sources when run as root");
        return;
    }
    let blocked = "unreadable-".to_owned() + &"n".repeat(110);
    fs::write(root.join(&blocked), b"cannot read").unwrap();
    fs::set_permissions(root.join(&blocked), fs::Permissions::from_mode(0o000)).unwrap();
    fs::create_dir_all(root.join("tree/locked")).unwrap();
    fs::set_permissions(root.join("tree/locked"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(root.join("tree/readable"), b"still archived").unwrap();
    fs::write(root.join("last"), b"another operand").unwrap();
    for format in ["gnu", "posix"] {
        for (flags, status) in [
            (&[][..], 2),
            (&["--warning=no-failed-read"], 2),
            (&["--ignore-failed-read"], 0),
            (&["--ignore-failed-read", "--warning=no-failed-read"], 0),
        ] {
            let args = ["-cf", "-", "--format", format, "--atime-preserve=system"]
                .into_iter()
                .chain(flags.iter().copied())
                .chain([blocked.as_str(), "tree", "last"])
                .collect::<Vec<_>>();
            let reference = cmd(root, "tar", &args, None);
            let actual = cmd(root, XCT, &args, None);
            assert_eq!(reference.status.code(), Some(status), "{args:?}");
            assert_eq!(actual.status.code(), Some(status), "{args:?}");
            let mut expected_errors = String::from_utf8_lossy(&reference.stderr)
                .lines()
                .map(|line| line.replacen("tar: ", "xct: ", 1))
                .collect::<Vec<_>>();
            expected_errors.sort_unstable();
            let actual_errors = String::from_utf8_lossy(&actual.stderr);
            let mut actual_errors = actual_errors.lines().collect::<Vec<_>>();
            actual_errors.sort_unstable();
            assert_eq!(actual_errors, expected_errors, "{args:?}");
            for archive in [reference.stdout, actual.stdout] {
                assert_eq!(
                    ok(root, "tar", &["-tf", "-"], Some(&archive)).stdout,
                    b"tree/\ntree/readable\nlast\n"
                );
                assert_eq!(
                    ok(root, "tar", &["-xOf", "-", "last"], Some(&archive)).stdout,
                    b"another operand"
                );
            }
        }
    }

    fs::write(root.join("base"), b"earlier archive member").unwrap();
    for operation in ["-rf", "-uf"] {
        for (exe, archive) in [("tar", "reference.tar"), (XCT, "xct.tar")] {
            ok(root, "tar", &["-cf", archive, "base"], None);
            let run = cmd(root, exe, &[operation, archive, &blocked, "last"], None);
            assert_eq!(
                run.status.code(),
                Some(2),
                "{operation} {exe}: {:?}",
                run.stderr
            );
            assert_eq!(
                ok(root, "tar", &["-tf", archive], None).stdout,
                b"base\nlast\n"
            );
        }
    }
    fs::write(root.join("keep.tar"), b"previous destination").unwrap();
    let strict = cmd(
        root,
        XC,
        &["create", "keep.tar", "--overwrite", &blocked, "last"],
        None,
    );
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(
        fs::read(root.join("keep.tar")).unwrap(),
        b"previous destination"
    );
    fs::set_permissions(root.join("tree/locked"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn gnu_tar_finishes_later_members_after_a_source_shrinks_or_changes() {
    use std::io::{Read, Seek, SeekFrom};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar source change comparison");
        return;
    }
    for (same_size, sparse_style) in [
        (false, None),
        (true, None),
        (false, Some("gnu")),
        (false, Some("posix")),
    ] {
        let declared = if sparse_style.is_some() {
            4 * 1024 * 1024
        } else {
            1024 * 1024
        };
        let suppress = if same_size {
            "--warning=no-file-changed"
        } else {
            "--warning=no-file-shrank"
        };
        let message = if same_size {
            "file changed as we read it"
        } else {
            "padding with zeros"
        };
        for (i, (flags, status, warn)) in [
            (&[][..], 1, true),
            (&[suppress], 1, false),
            (
                &["--ignore-failed-read", "--warning=no-failed-read"],
                0,
                true,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            for (tag, exe) in [("reference", "tar"), ("xct", XCT)] {
                let work = root.join(format!(
                    "{tag}-{i}-{same_size}-{}",
                    sparse_style.unwrap_or("plain")
                ));
                fs::create_dir(&work).unwrap();
                let input = work.join("input");
                let mut file = fs::File::create(&input).unwrap();
                file.write_all(b"prefix").unwrap();
                file.set_len(declared).unwrap();
                if sparse_style.is_some() {
                    file.write_all(&vec![b'u'; 256 * 1024]).unwrap();
                    file.seek(SeekFrom::End(-4096)).unwrap();
                    file.write_all(&[b'z'; 4096]).unwrap();
                }
                xc_core::times::set_file_mtime(&input, filetime::FileTime::from_unix_time(100, 0))
                    .unwrap();
                fs::write(work.join("last"), b"subsequent data").unwrap();
                let mut command = Command::new(exe);
                command.args(["-cf", "-", "--remove-files"]);
                if let Some(style) = sparse_style {
                    command.args(["--sparse", "--format", style]);
                }
                let mut child = command
                    .args(flags)
                    .args(["input", "last"])
                    .current_dir(&work)
                    .env("LC_ALL", "C")
                    .env_remove("TAR_OPTIONS")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut output = child.stdout.take().unwrap();
                let mut prefix = vec![0; if sparse_style.is_some() { 2560 } else { 1024 }];
                // The header and initial data must be written before truncation.
                // The pipe cannot hold the whole payload, so the reader is live.
                output.read_exact(&mut prefix).unwrap();
                if same_size {
                    file.seek(SeekFrom::End(-4)).unwrap();
                    file.write_all(b"edit").unwrap();
                } else {
                    file.set_len(if sparse_style.is_some() { 4096 } else { 512 })
                        .unwrap();
                }
                output.read_to_end(&mut prefix).unwrap();
                let result = child.wait_with_output().unwrap();
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert_eq!(
                    result.status.code(),
                    Some(status),
                    "{exe} {flags:?}: {stderr}"
                );
                assert_eq!(stderr.contains(message), warn, "{exe}: {stderr}");
                assert_eq!(
                    ok(root, "tar", &["-tf", "-"], Some(&prefix)).stdout,
                    b"input\nlast\n"
                );
                let payload = ok(root, "tar", &["-xOf", "-", "input"], Some(&prefix)).stdout;
                assert_eq!(payload.len() as u64, declared);
                assert_eq!(&payload[..6], b"prefix");
                let tail_len = if same_size { 4 } else { 0 };
                let tail = payload.len() - tail_len;
                if let Some(style) = sparse_style {
                    if style == "gnu" {
                        assert_eq!(prefix[156], b'S');
                    } else {
                        assert!(
                            prefix[..1024]
                                .windows(b"GNU.sparse.realsize=".len())
                                .any(|value| value == b"GNU.sparse.realsize=")
                        );
                    }
                    assert!(payload[6..512].iter().all(|&byte| byte == b'u'));
                    assert!(payload[512 * 1024..].iter().all(|&byte| byte == 0));
                } else {
                    assert!(payload[6..tail].iter().all(|&byte| byte == 0));
                }
                if same_size {
                    assert_eq!(&payload[tail..], b"edit");
                }
                assert_eq!(
                    ok(root, "tar", &["-xOf", "-", "last"], Some(&prefix)).stdout,
                    b"subsequent data"
                );
                assert!(
                    input.exists(),
                    "a source that changed while being read must not be removed"
                );
                assert!(
                    !work.join("last").exists(),
                    "completed member may be removed"
                );
            }
        }
    }
}

#[test]
fn gnu_tar_verbose_listing_keeps_widened_columns_and_full_timestamps() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar verbose listing comparison");
        return;
    }
    let mut archive = tar::Builder::new(fs::File::create(root.join("columns.tar")).unwrap());
    for (name, user, group, mtime) in [
        ("initial", "u", "g", "10"),
        (
            "fraction",
            "an-owner-name-wide-enough-to-grow-the-column",
            "long-group",
            "10.123456789",
        ),
        ("after", "u", "g", "10"),
        ("negative", "u", "g", "-0.125"),
        ("long-year", "u", "g", "10000000000000.2"),
        ("large-epoch", "u", "g", "700000000000000000.6"),
        ("negative-epoch", "u", "g", "-700000000000000000.123456"),
        ("last", "u", "g", "-1.5"),
    ] {
        archive
            .append_pax_extensions([
                ("uname", user.as_bytes()),
                ("gname", group.as_bytes()),
                ("mtime", mtime.as_bytes()),
                ("SCHILY.xattr.user.example", b"stored attribute"),
            ])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_uid(3);
        header.set_gid(5);
        header.set_mtime(0);
        archive.append_data(&mut header, name, &b"x"[..]).unwrap();
    }
    archive.finish().unwrap();
    let run = |exe, args: &[&str]| {
        run_command(
            {
                let mut command = Command::new(exe);
                command
                    .current_dir(root)
                    .env("LC_ALL", "C")
                    .env("TZ", "UTC+5")
                    .env_remove("TAR_OPTIONS")
                    .args(args);
                command
            },
            None,
        )
    };
    for flags in [
        &[][..],
        &["--full-time"][..],
        &["--full-time", "--utc"][..],
        &["--full-time", "--numeric-owner"][..],
        &["--full-time", "--exclude=fraction"][..],
        &["--full-time", "--index-file=report"][..],
        &["--full-time", "--xattrs", "-v"][..],
        &["--full-time", "--xattrs", "-vv", "--utc"][..],
    ] {
        let args = ["-tvf", "columns.tar"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect::<Vec<_>>();
        let expected = run("tar", &args);
        let index = flags
            .iter()
            .any(|flag| flag.starts_with("--index-file"))
            .then(|| fs::read(root.join("report")).unwrap());
        let actual = run(XCT, &args);
        assert!(expected.status.success());
        assert_same_tar_output(&expected, &actual, &args);
        if let Some(index) = index {
            assert!(actual.stdout.is_empty());
            assert_eq!(fs::read(root.join("report")).unwrap(), index);
        }
    }
    same_tar_result(root, &["-tf", "columns.tar", "--full-time"]);
    same_tar_result(root, &["--list", "-tf", "columns.tar", "--full-time"]);
}

#[test]
fn gnu_tar_utc_sets_detailed_output_except_for_label_checks() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar UTC verbosity comparison");
        return;
    }
    for (name, seconds, nanos) in [("a", 1, 0), ("b", 60, 1), ("c", 120, 0)] {
        fs::write(root.join(name), name).unwrap();
        xc_core::times::set_file_mtime(
            root.join(name),
            filetime::FileTime::from_unix_time(seconds, nanos),
        )
        .unwrap();
    }
    for flags in [
        &["-cf", "verbose.tar", "--utc", "--full-time"][..],
        &["-cWf", "verbose.tar", "--utc", "--full-time"][..],
        &["-cvvf", "verbose.tar", "--full-time"][..],
    ] {
        let args = flags
            .iter()
            .copied()
            .chain(["--format=pax", "a", "b", "c"])
            .collect::<Vec<_>>();
        same_tar_result(root, &args);
    }
    for args in [
        &["-tf", "verbose.tar", "--utc", "--full-time"][..],
        &["-df", "verbose.tar", "--utc", "--full-time"][..],
        &["-xOf", "verbose.tar", "--utc", "--full-time"][..],
    ] {
        same_tar_result(root, args);
    }
    ok(root, "tar", &["-cf", "label.tar", "-V", "demo", "a"], None);
    for args in [
        &["--test-label", "--utc", "-f", "label.tar"][..],
        &["--test-label", "--utc", "-f", "label.tar", "demo"][..],
        &["--test-label", "--utc", "-f", "label.tar", "wrong"][..],
    ] {
        same_tar_result(root, args);
    }
}

#[test]
fn gnu_tar_environment_and_name_options() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::create_dir(root.join("has space")).unwrap();
    fs::write(root.join("has space/line\nend"), b"decoded").unwrap();
    fs::write(root.join(r"has space/line\nend"), b"literal").unwrap();
    fs::write(root.join("has space/dash"), b"data").unwrap();
    for exe in ["tar", XCT] {
        let capture = Command::new(exe)
            .current_dir(root)
            .env("LC_ALL", "C")
            .env("TAR_OPTIONS", "-z -C \"has space\"")
            .args([
                "cjf",
                "-",
                "--add-file",
                r"line\nend",
                "--no-unquote",
                r"line\nend",
            ])
            .output()
            .unwrap();
        assert!(
            capture.status.success(),
            "{exe}: {}",
            String::from_utf8_lossy(&capture.stderr)
        );
        assert!(capture.stdout.starts_with(b"BZh"));
        let list = ok(root, "tar", &["-jtf", "-"], Some(&capture.stdout));
        assert_eq!(list.stdout, b"line\\nend\nline\\\\nend\n");
        let files = ok(root, "tar", &["-jxOf", "-"], Some(&capture.stdout));
        assert_eq!(files.stdout, b"decodedliteral");
        let stderr = Command::new(exe)
            .current_dir(root)
            .env("LC_ALL", "C")
            .env("TAR_OPTIONS", "operand")
            .arg("-t")
            .output()
            .unwrap();
        assert_eq!(stderr.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&stderr.stderr).contains("non-option arguments in TAR_OPTIONS")
        );
    }
    fs::write(root.join("a"), b"file contents").unwrap();
    xc_core::times::set_file_mtime(root.join("a"), filetime::FileTime::from_unix_time(12345, 0))
        .unwrap();
    let posix = ok(root, XCT, &["-cf", "posix.tar", "--posix", "a"], None);
    assert!(posix.stderr.is_empty());
    let old = ok(root, XCT, &["-cf", "v7.tar", "--portability", "a"], None);
    assert!(old.stderr.is_empty());
    assert_eq!(
        &fs::read(root.join("posix.tar")).unwrap()[257..263],
        b"ustar\0"
    );
    assert_eq!(
        &fs::read(root.join("v7.tar")).unwrap()[257..263],
        b"\0\0\0\0\0\0"
    );
    let format_time = |exe| {
        Command::new(exe)
            .current_dir(root)
            .env("LC_ALL", "C")
            .env_remove("TAR_OPTIONS")
            .env("TZ", "UTC+5")
            .args(["-tf", "posix.tar", "--utc"])
            .output()
            .unwrap()
            .stdout
    };
    assert_eq!(format_time(XCT), format_time("tar"));
}

#[test]
fn gnu_tar_non_utf8_members_and_abbreviations() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    let name = std::ffi::OsStr::from_bytes(b"unix-\xff-name");
    fs::write(root.join(name), b"non-UTF-8 file").unwrap();
    fs::write(root.join("names"), [name.as_bytes(), b"\0"].concat()).unwrap();
    ok(
        root,
        XCT,
        &["--crea", "--file=archive.tar", "--null", "-Tnames"],
        None,
    );
    let expected = ok(root, "tar", &["-tfarchive.tar"], None);
    let actual = ok(root, XCT, &["-tfarchive.tar"], None);
    assert_eq!(actual.stdout, expected.stdout);
    for exe in ["tar", XCT] {
        let result = cmd(root, exe, &["--ex", "-f", "archive.tar"], None);
        assert_eq!(result.status.code(), Some(64));
        assert!(String::from_utf8_lossy(&result.stderr).contains("ambiguous"));
    }
}

#[test]
fn gnu_tar_quoting_styles_and_overrides_preserve_member_bytes() {
    use std::ffi::OsStr;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar filename quoting comparison");
        return;
    }
    let mut archive = tar::Builder::new(fs::File::create(root.join("names.tar")).unwrap());
    let append =
        |archive: &mut tar::Builder<fs::File>, name: &[u8], kind: tar::EntryType, target: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            header.set_mode(if kind.is_dir() { 0o755 } else { 0o644 });
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_path(Path::new(OsStr::from_bytes(name))).unwrap();
            if !target.is_empty() {
                header
                    .set_link_name(Path::new(OsStr::from_bytes(target)))
                    .unwrap();
            }
            header.set_cksum();
            archive.append(&header, io::empty()).unwrap();
        };
    for name in [
        b"simple".as_slice(),
        b"a:b",
        b"it's easy",
        b"it's $special",
        b"quote'and\\slash",
        b"x\\y",
        b"x\\y",
        b"question'?mark",
        b"has space",
        b"x\"y",
        b"\\backslash",
        b"\tfirst",
        b"\t'\ta",
        b"\t'ends in ansi\t",
        b"quote'\x01",
        b"\t'ends in ansi\t",
        b"quote'\x01",
        b"last\t",
        b"line\n\r\t\x07\x08\x0b\x0c\x1b\x7fend",
        b"abc\xff1",
        b"incomplete-\xe2\x80",
        b"~home",
        b"#comment",
        b"a~b",
        b"a#b",
        b"{",
        b"{x}",
        b"??=",
        b"log=1",
        b"x[y]",
        "café ‘or’".as_bytes(),
        "unprintable \u{0085}".as_bytes(),
    ] {
        append(&mut archive, name, tar::EntryType::Regular, b"");
    }
    append(&mut archive, b"a dir", tar::EntryType::Directory, b"");
    append(&mut archive, b"link:to", tar::EntryType::Symlink, b"a dir");
    append(&mut archive, b"hard link", tar::EntryType::Link, b"a:b");
    archive.finish().unwrap();

    let expected = |exe: &str, locale: &str, env: Option<&str>, args: &[&str]| {
        let mut command = Command::new(exe);
        command
            .current_dir(root)
            .env("LC_ALL", locale)
            .env("TZ", "UTC")
            .env_remove("TAR_OPTIONS")
            .args(args);
        if let Some(value) = env {
            command.env("TAR_OPTIONS", value);
        }
        command.output().unwrap()
    };
    for locale in ["C", "C.UTF-8"] {
        for style in [
            "literal",
            "shell",
            "shell-always",
            "shell-escape",
            "shell-escape-always",
            "c",
            "c-maybe",
            "escape",
            "locale",
            "clocale",
        ] {
            for (flag, extra) in [("-tf", false), ("-tvf", false), ("-tvf", true)] {
                let mut args = vec![flag, "names.tar", "--quoting-style", style];
                if extra {
                    args.extend([
                        "--quote-chars=a /",
                        "--quote-chars=:\"",
                        "--no-quote-chars=a\"",
                    ]);
                }
                let want = expected("tar", locale, None, &args);
                let got = expected(XCT, locale, None, &args);
                assert!(
                    want.status.success() && got.status.success(),
                    "{locale} {args:?}: expected {:?}, got {:?}",
                    String::from_utf8_lossy(&want.stderr),
                    String::from_utf8_lossy(&got.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&got.stdout),
                    String::from_utf8_lossy(&want.stdout),
                    "{locale} {args:?}"
                );
                assert_eq!(got.stdout, want.stdout, "{locale} {args:?}");
            }
        }
    }
    let defaults = Some("--quoting-style=shell --quote-chars=ab --quote-chars=:");
    let args = [
        "-tf",
        "names.tar",
        "--no-quote-chars=b:",
        "--quoting-style=escape",
    ];
    let want = expected("tar", "C", defaults, &args);
    let got = expected(XCT, "C", defaults, &args);
    assert!(want.status.success() && got.status.success());
    assert_eq!(got.stdout, want.stdout);
    same_tar_result(
        root,
        &[
            "-tf",
            "names.tar",
            "--quoting-style=c-maybe",
            "--quote-chars=\\",
        ],
    );
    same_tar_result(
        root,
        &[
            "-tf",
            "names.tar",
            "--quoting-style=c-maybe",
            "--quote-chars=\\",
        ],
    );
    for style in [
        "escape",
        "literal",
        "shell",
        "c",
        "clocale",
        "not-a-style",
        "help",
    ] {
        same_tar_result(
            root,
            &[
                "-tf",
                "names.tar",
                "--quoting-style",
                style,
                "not:found '\t",
            ],
        );
    }

    fs::write(root.join("a:b"), b"written").unwrap();
    for exe in ["tar", XCT] {
        let write = ok(root, exe, &["-cvf", "-", "--quoting-style=c", "a:b"], None);
        assert_eq!(write.stderr, b"\"a:b\"\n");
        assert_eq!(
            ok(root, XCT, &["-xOf", "-", "a:b"], Some(&write.stdout)).stdout,
            b"written"
        );
    }
    ok(root, "tar", &["-cf", "compare.tar", "a:b"], None);
    fs::write(root.join("a:b"), b"another").unwrap();
    for style in ["literal", "escape", "shell", "c"] {
        same_tar_result(root, &["-df", "compare.tar", "--quoting-style", style]);
    }
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/a\nname"), b"payload").unwrap();
    ok(
        root,
        "tar",
        &["-cf", "dump.tar", "-g", "snapshot", "tree"],
        None,
    );
    // The incremental dumpdir report itself is raw, even when the
    // surrounding verbose member records use a selected quoting style.
    same_tar_result(root, &["-Gtvvvf", "dump.tar", "--quoting-style=c"]);
}

#[test]
fn gnu_tar_legacy_o_uses_v7_on_create_and_preserves_local_owner_on_extract() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar -o differential fixture");
        return;
    }
    fs::write(root.join("member"), b"payload").unwrap();
    let local = fs::metadata(root.join("member")).unwrap();
    for exe in ["tar", XCT] {
        for args in [
            &["-cof", "-", "--format=posix", "member"][..],
            &["-cf", "-", "--format=posix", "-o", "member"],
            &["ocf", "-", "member"],
        ] {
            let out = ok(root, exe, args, None);
            assert_eq!(&out.stdout[257..265], b"\0\0\0\0\0\0\0\0");
            assert_eq!(
                ok(root, "tar", &["-xOf", "-", "member"], Some(&out.stdout)).stdout,
                b"payload"
            );
        }
    }
    ok(
        root,
        "tar",
        &[
            "-cf",
            "foreign.tar",
            "--owner=+4000123",
            "--group=+4000124",
            "member",
        ],
        None,
    );
    for (exe, destination) in [("tar", "ref-out"), (XCT, "xct-out")] {
        fs::create_dir(root.join(destination)).unwrap();
        ok(
            root,
            exe,
            &[
                "-xf",
                "foreign.tar",
                "-C",
                destination,
                "-o",
                "--same-owner",
            ],
            None,
        );
        let restored = fs::metadata(root.join(destination).join("member")).unwrap();
        assert_eq!((restored.uid(), restored.gid()), (local.uid(), local.gid()));
    }
    same_tar_result(root, &["-tof", "foreign.tar"]);
}

#[test]
fn gnu_tar_snapshot_field_ranges_exit_without_archive_io() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar snapshot range comparison");
        return;
    }
    for args in [
        &["--show-snapshot-field-ranges"][..],
        &[
            "-cf",
            "not-created",
            "--show-snapshot-field-ranges",
            "--unknown",
        ],
    ] {
        same_tar_result(root, args);
    }
    assert!(!root.join("not-created").exists());
}

#[test]
fn gnu_tar_occurrences_and_starting_member() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("a"), b"first").unwrap();
    fs::write(root.join("b"), b"middle").unwrap();
    fs::write(root.join("dir/file"), b"first").unwrap();
    ok(root, "tar", &["-cf", "a.tar", "a", "b", "dir"], None);
    fs::write(root.join("a"), b"second").unwrap();
    fs::write(root.join("dir/file"), b"second").unwrap();
    ok(root, "tar", &["-rf", "a.tar", "a", "dir", "b"], None);
    for args in [
        &["-tf", "a.tar", "--occurrence", "a"][..],
        &["-xOf", "a.tar", "--occurrence=2", "a"][..],
        &["-tf", "a.tar", "--occurrence=2", "dir"][..],
        &["-tf", "a.tar", "--occurrence=3", "dir", "missing"][..],
        &["-tf", "a.tar", "-K", "b", "a"][..],
        &["-tf", "a.tar", "-K", "dir", "--exclude=dir"][..],
        &["-tf", "a.tar", "-K", "missing"][..],
        &["-tf", "a.tar", "dir", "dir/file"][..],
        &["-tf", "a.tar", "--wildcards", "--occurrence=2", "*"][..],
    ] {
        let want = cmd(root, "tar", args, None);
        let got = cmd(root, XCT, args, None);
        let want_stderr = String::from_utf8_lossy(&want.stderr)
            .lines()
            .map(|line| line.replacen("tar: ", "xct: ", 1))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(want.status.code(), got.status.code(), "{args:?}");
        assert_eq!(want.stdout, got.stdout, "{args:?}");
        assert_eq!(
            want_stderr,
            String::from_utf8_lossy(&got.stderr).trim_end(),
            "{args:?}"
        );
    }
    fs::copy(root.join("a.tar"), root.join("to-delete.tar")).unwrap();
    for (tool, archive) in [("tar", "a.tar"), (XCT, "to-delete.tar")] {
        ok(
            root,
            tool,
            &["--delete", "-f", archive, "--occurrence=1", "a"],
            None,
        );
        assert_eq!(
            ok(root, "tar", &["-xOf", archive, "a"], None).stdout,
            b"second"
        );
    }
    let result = cmd(root, XCT, &["-tf", "a.tar", "--occurrence"], None);
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("without a file list"));
}

#[test]
fn gnu_tar_legacy_device_selectors_match_stock_diagnostics() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let custom_xct =
        String::from_utf8_lossy(&ok(root, XCT, &["--help"], None).stdout).contains("-[0-7][lmh]");
    let reference = gnu_tar(root);
    let custom_tar = reference
        && String::from_utf8_lossy(&ok(root, "tar", &["--help"], None).stdout)
            .contains("-[0-7][lmh]");
    for digit in 0..=9 {
        if digit < 8 && custom_xct {
            continue;
        }
        let expected = if digit < 8 {
            "Options '-[0-7][lmh]' not supported by *this* tar".to_owned()
        } else {
            format!("-{digit}: (PROGRAM ERROR) Option should have been recognized!?")
        };
        for spelling in [
            format!("-t{digit}l"),
            format!("t{digit}"),
            format!("-{digit}"),
        ] {
            let args = [spelling.as_str()];
            let output = cmd(root, XCT, &args, None);
            assert_eq!(output.status.code(), Some(64), "{args:?} {output:?}");
            assert!(output.stdout.is_empty());
            assert_eq!(
                String::from_utf8(output.stderr).unwrap(),
                format!(
                    "xct: {expected}\nTry 'xct --help' or 'xct --usage' for more information.\n"
                )
            );
            if reference && (digit >= 8 || !custom_tar) {
                same_tar_result(root, &args);
            }
        }
    }
    if !custom_xct {
        let invoke = |exe| {
            let mut command = Command::new(exe);
            command
                .arg("-t")
                .current_dir(root)
                .env("LC_ALL", "C")
                .env("TAR_OPTIONS", "-0l")
                .env("TAPE", "do-not-open");
            run_command(command, None)
        };
        let result = invoke(XCT);
        assert_eq!(result.status.code(), Some(64));
        if reference && !custom_tar {
            assert_same_tar_output(&invoke("tar"), &result, &["TAR_OPTIONS=-0l", "-t"]);
        }
    }
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn gnu_tar_parser_diagnostics() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar differential test");
        return;
    }
    for args in [
        &["--not-a-tar-option"][..],
        &["-q"][..],
        &["q"][..],
        &["-f"][..],
        &["f"][..],
        &["--file"][..],
        &["--list=x"][..],
    ] {
        let expected = cmd(root, "tar", args, None);
        let actual = cmd(root, XCT, args, None);
        let stderr = String::from_utf8_lossy(&expected.stderr)
            .replace("tar: ", "xct: ")
            .replace("'tar --", "'xct --");
        assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        assert_eq!(String::from_utf8_lossy(&actual.stderr), stderr, "{args:?}");
    }
}

#[test]
fn gnu_tar_selinux_pax_contexts_and_option_order() {
    const CONTEXT: &[u8] = b"system_u:object_r:tmp_t:s0";
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("plain"), b"plain").unwrap();
    let mut archive = tar::Builder::new(fs::File::create(root.join("context.tar")).unwrap());
    for (name, acl) in [("context", false), ("access", true)] {
        let mut fields = vec![
            ("RHT.security.selinux", CONTEXT),
            ("SCHILY.xattr.user.example", b"abc".as_slice()),
        ];
        if acl {
            fields.push(("SCHILY.acl.access", b"user::rw-,group::r--,other::r--"));
        }
        archive.append_pax_extensions(fields).unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        archive.append_data(&mut header, name, io::empty()).unwrap();
    }
    archive.finish().unwrap();

    let listing = ["-tvvvf", "context.tar", "--selinux", "--xattrs", "--acls"];
    let report = ok(root, XCT, &listing, None);
    assert!(report.stderr.is_empty());
    let details = String::from_utf8(report.stdout).unwrap();
    let lines: Vec<_> = details.lines().collect();
    assert!(lines[0].starts_with("-rw-r--r--."));
    assert_eq!(lines[1], "  s: system_u:object_r:tmp_t:s0");
    assert_eq!(lines[2], "  x: 3 user.example");
    assert!(lines[3].starts_with("-rw-r--r--+"));
    assert_eq!(lines[4], lines[1]);
    assert_eq!(lines[5], "  a: user::rw-,group::r--,other::r--");
    let off = ["-tvvvf", "context.tar", "--selinux", "--no-selinux"];
    assert!(
        !String::from_utf8(ok(root, XCT, &off, None).stdout)
            .unwrap()
            .contains("  s:")
    );

    let bad_order = ["-cf", "out.tar", "--selinux", "--format=gnu", "plain"];
    let failure = cmd(root, XCT, &bad_order, None);
    assert_eq!(failure.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&failure.stderr)
            .contains("--selinux can be used only on POSIX archives")
    );
    assert!(!root.join("out.tar").exists());
    let good_order = [
        "-cf",
        "out.tar",
        "--format=gnu",
        "--selinux",
        "--no-selinux",
        "plain",
    ];
    ok(root, XCT, &good_order, None);
    let bytes = fs::read(root.join("out.tar")).unwrap();
    assert_eq!(
        bytes[156], b'x',
        "--selinux still selects PAX before --no-selinux disables contexts"
    );

    if gnu_tar(root) {
        same_tar_result(root, &listing);
        same_tar_result(root, &off);
        same_tar_result(root, &bad_order);
        same_tar_result(
            root,
            &["-rf", "out.tar", "--selinux", "--format=gnu", "plain"],
        );
        same_tar_result(
            root,
            &[
                "--delete",
                "-f",
                "out.tar",
                "--selinux",
                "--format=gnu",
                "plain",
            ],
        );
    }
}

#[test]
fn xct_selinux_relabel_warnings_do_not_discard_members() {
    const INVALID: &[u8] = b"xc-fixture-is-not-a-valid-selinux-context";
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut archive = tar::Builder::new(fs::File::create(root.join("restore.tar")).unwrap());
    for (name, kind, data) in [
        ("tree/", tar::EntryType::Directory, b"".as_slice()),
        ("tree/file", tar::EntryType::Regular, b"contents".as_slice()),
        ("tree/link", tar::EntryType::Symlink, b"".as_slice()),
    ] {
        archive
            .append_pax_extensions([("RHT.security.selinux", INVALID)])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(if kind.is_dir() { 0o755 } else { 0o644 });
        header.set_size(data.len() as u64);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        if kind.is_symlink() {
            header.set_link_name_literal("file").unwrap();
        }
        archive.append_data(&mut header, name, data).unwrap();
    }
    archive.finish().unwrap();

    let payloads = |directory: &str| {
        let tree = root.join(directory).join("tree");
        assert_eq!(fs::read(tree.join("file")).unwrap(), b"contents");
        assert_eq!(fs::read_link(tree.join("link")).unwrap(), Path::new("file"));
    };
    for (directory, options) in [
        ("warn", "--warning=xattr-write"),
        ("quiet", "--warning=no-xattr-write"),
        ("disabled", "--no-selinux"),
    ] {
        fs::create_dir(root.join(directory)).unwrap();
        let output = ok(
            root,
            XCT,
            &["-xf", "restore.tar", "-C", directory, "--selinux", options],
            None,
        );
        payloads(directory);
        if directory == "warn" {
            let warnings = String::from_utf8(output.stderr).unwrap();
            for (call, path) in [
                ("setfileconat", "tree/file"),
                ("lsetfileconat", "tree/link"),
                ("setfileconat", "tree"),
            ] {
                assert!(
                    warnings.contains(&format!(
                        "xct: {call}: Cannot set SELinux context for file '{path}': "
                    )),
                    "{warnings}"
                );
            }
            if gnu_tar(root) {
                fs::create_dir(root.join("reference")).unwrap();
                let reference = ok(
                    root,
                    "tar",
                    &[
                        "-xf",
                        "restore.tar",
                        "-C",
                        "reference",
                        "--selinux",
                        options,
                    ],
                    None,
                );
                payloads("reference");
                let reference = String::from_utf8(reference.stderr).unwrap();
                if !reference.contains("SELinux support is not available") {
                    assert_eq!(warnings, reference.replace("tar: ", "xct: "));
                }
            }
        } else {
            assert!(output.stderr.is_empty(), "{output:?}");
        }
    }
}

#[test]
fn gnu_tar_selinux_roundtrip_on_labeled_filesystem() {
    const ATTR: &str = "security.selinux";
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/file"), b"contents").unwrap();
    symlink("file", root.join("tree/link")).unwrap();
    let context = |path: &Path| {
        xattr::get(path, ATTR)
            .ok()
            .flatten()
            .map(|value| value.strip_suffix(b"\0").unwrap_or(&value).to_vec())
    };
    let entries = ["tree", "tree/file", "tree/link"];
    let Some(original) = context(&root.join("tree/file")) else {
        eprintln!("skipping live SELinux round trip: the temporary filesystem has no file context");
        return;
    };
    let label = [
        "system_u:object_r:tmp_t:s0",
        "system_u:object_r:user_tmp_t:s0",
        "system_u:object_r:var_tmp_t:s0",
    ]
    .into_iter()
    .map(str::as_bytes)
    .filter(|candidate| *candidate != original)
    .find(|candidate| {
        let attr = [*candidate, b"\0"].concat();
        entries.iter().all(|name| {
            let path = root.join(name);
            xattr::set(&path, ATTR, &attr).is_ok() && context(&path).as_deref() == Some(*candidate)
        })
    });
    let Some(label) = label else {
        eprintln!(
            "skipping live SELinux round trip: this process cannot set an alternate file context"
        );
        return;
    };

    let archive = "rust-context.tar";
    let written = ok(root, XCT, &["--selinux", "-cf", archive, "tree"], None);
    assert!(written.stderr.is_empty(), "{written:?}");
    let listed = ok(root, XCT, &["--selinux", "-tvvvf", archive], None);
    let detail = format!("  s: {}", String::from_utf8_lossy(label));
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter(|line| *line == detail)
            .count(),
        3
    );
    let disabled = "without-context.tar";
    ok(
        root,
        XCT,
        &["--selinux", "--no-selinux", "-cf", disabled, "tree"],
        None,
    );
    let listed = ok(root, XCT, &["--selinux", "-tvvvf", disabled], None);
    assert!(!String::from_utf8_lossy(&listed.stdout).contains("  s:"));

    fs::create_dir(root.join("no-relabel")).unwrap();
    ok(
        root,
        XCT,
        &[
            "--selinux",
            "--no-selinux",
            "-xf",
            archive,
            "-C",
            "no-relabel",
        ],
        None,
    );
    assert_ne!(
        context(&root.join("no-relabel/tree/file")).as_deref(),
        Some(label)
    );

    let restore = |reader, input, directory| {
        fs::create_dir(root.join(directory)).unwrap();
        let restored = ok(
            root,
            reader,
            &["--selinux", "-xf", input, "-C", directory],
            None,
        );
        assert!(restored.stderr.is_empty(), "{restored:?}");
        for path in entries {
            assert_eq!(
                context(&root.join(directory).join(path)).as_deref(),
                Some(label),
                "{path}"
            );
        }
        assert_eq!(
            fs::read(root.join(directory).join("tree/file")).unwrap(),
            b"contents"
        );
        assert_eq!(
            fs::read_link(root.join(directory).join("tree/link")).unwrap(),
            Path::new("file")
        );
    };
    restore(XCT, archive, "rust-to-rust");
    if gnu_tar(root) {
        let reference = "gnu-context.tar";
        let written = ok(root, "tar", &["--selinux", "-cf", reference, "tree"], None);
        if String::from_utf8_lossy(&written.stderr).contains("SELinux support is not available") {
            eprintln!(
                "skipping live GNU tar exchange: the local GNU tar was built without libselinux"
            );
            return;
        }
        assert!(written.stderr.is_empty(), "{written:?}");
        restore("tar", archive, "rust-to-gnu");
        restore(XCT, reference, "gnu-to-rust");
        eprintln!("verified SELinux labels in both directions with GNU tar");
    }
}

#[test]
fn gnu_tar_linux_xattrs_and_acls() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar attribute differential test");
        return;
    }
    fs::create_dir_all(root.join("tree/inner")).unwrap();
    let input = root.join("tree/inner/payload");
    fs::write(&input, b"member data").unwrap();
    let binary = b"\0binary\nattribute\xff\n";
    if let Err(error) = xattr::set(&input, "user.keep", binary) {
        if error.kind() == std::io::ErrorKind::Unsupported {
            eprintln!("skipping xattr tests on a filesystem without xattrs");
            return;
        }
        panic!("setting test xattr: {error}");
    }
    xattr::set(&input, "user.discard", b"must be filtered").unwrap();
    let acl = |mode| {
        let mut data = 2u32.to_le_bytes().to_vec();
        for (tag, perms, id) in [
            (1u16, mode, u32::MAX),
            (2, 4, 65534),
            (4, 4, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            data.extend(tag.to_le_bytes());
            data.extend(u16::to_le_bytes(perms));
            data.extend(id.to_le_bytes());
        }
        data
    };
    let file_acl = acl(6);
    let dir_acl = acl(7);
    let named_acl = match xattr::set(&input, "system.posix_acl_access", &file_acl) {
        Ok(()) => {
            xattr::set(
                root.join("tree/inner"),
                "system.posix_acl_default",
                &dir_acl,
            )
            .unwrap();
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
            eprintln!("skipping ACL checks on a filesystem without POSIX ACLs");
            false
        }
        Err(error) => panic!("setting test ACL: {error}"),
    };
    for (writer, reader, archive, destination) in [
        (XCT, "tar", "xct.tar", "gnu-extract"),
        ("tar", XCT, "gnu.tar", "xct-extract"),
    ] {
        let mut flags = vec!["--xattrs-include=user.*", "--xattrs-exclude=user.discard"];
        if named_acl {
            flags.push("--acls");
        }
        let create = ["-cf", archive, "--numeric-owner"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain(["tree"])
            .collect::<Vec<_>>();
        ok(root, writer, &create, None);
        let list = ["-tvvf", archive, "--xattrs"]
            .into_iter()
            .chain(named_acl.then_some("--acls"))
            .collect::<Vec<_>>();
        assert_eq!(
            ok(root, XCT, &list, None).stdout,
            ok(root, "tar", &list, None).stdout
        );
        fs::create_dir(root.join(destination)).unwrap();
        let extract = ["-xf", archive, "-C", destination, "--xattrs"]
            .into_iter()
            .chain(named_acl.then_some("--acls"))
            .collect::<Vec<_>>();
        ok(root, reader, &extract, None);
        let output = root.join(destination).join("tree/inner/payload");
        assert_eq!(fs::read(&output).unwrap(), b"member data");
        assert_eq!(
            xattr::get(&output, "user.keep").unwrap().as_deref(),
            Some(&binary[..])
        );
        assert_eq!(xattr::get(&output, "user.discard").unwrap(), None);
        if named_acl {
            assert_eq!(
                xattr::get(&output, "system.posix_acl_access")
                    .unwrap()
                    .unwrap(),
                file_acl
            );
            assert_eq!(
                xattr::get(output.parent().unwrap(), "system.posix_acl_default")
                    .unwrap()
                    .unwrap(),
                dir_acl
            );
        }
        fs::write(root.join("pax-appended"), b"later record").unwrap();
        ok(root, XCT, &["-rf", archive, "pax-appended"], None);
        let listed = ok(root, "tar", &list, None);
        assert!(String::from_utf8_lossy(&listed.stdout).contains("pax-appended"));
        assert!(String::from_utf8_lossy(&listed.stdout).contains("user.keep"));
    }
    fs::create_dir(root.join("without-attributes")).unwrap();
    ok(
        root,
        XCT,
        &[
            "-xf",
            "gnu.tar",
            "-C",
            "without-attributes",
            "--xattrs",
            "--no-xattrs",
            "--acls",
            "--no-acls",
        ],
        None,
    );
    let output = root.join("without-attributes/tree/inner/payload");
    assert_eq!(xattr::get(&output, "user.keep").unwrap(), None);
    if named_acl {
        assert_eq!(
            xattr::get(&output, "system.posix_acl_access").unwrap(),
            None
        );
    }
    for flag in ["--xattrs", "--acls"] {
        let args = ["-cf", "unsupported", flag, "--format=gnu", "tree"];
        let reference = cmd(root, "tar", &args, None);
        let actual = cmd(root, XCT, &args, None);
        assert_eq!(actual.status.code(), reference.status.code());
        assert!(String::from_utf8_lossy(&actual.stderr).contains("only on POSIX archives"));
    }
}

#[test]
fn gnu_tar_symbolic_modes_apply_umask_and_directory_rules() {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar symbolic modes differential test");
        return;
    }
    fs::write(root.join("plain"), b"plain").unwrap();
    fs::write(root.join("program"), b"executable").unwrap();
    fs::hard_link(root.join("program"), root.join("hard")).unwrap();
    symlink("plain", root.join("link")).unwrap();
    fs::create_dir(root.join("dir")).unwrap();
    for (name, mode) in [("plain", 0o644), ("program", 0o751), ("dir", 0o6770)] {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    let create = |exe, expression, mask| {
        let mut cmd = Command::new(exe);
        cmd.current_dir(root)
            .env("LC_ALL", "C")
            .env_remove("TAR_OPTIONS")
            .args(["-cf", "-", "--mtime=@0", "--mode", expression])
            .args(["plain", "program", "hard", "link", "dir"]);
        // SAFETY: the pre-exec hook only sets the child process's umask.
        let output = unsafe {
            cmd.pre_exec(move || {
                libc::umask(mask);
                Ok(())
            })
        }
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{exe} {expression}: {:?}",
            output.stderr
        );
        output.stdout
    };
    for umask in [0, 0o027, 0o077] {
        for expression in [
            "u=rw,go=r",
            "a+rX,u+w,g-w",
            "g=u,o=g",
            "a-x+X,u+X",
            "+rwX",
            "=rw",
            "-wx",
            "u+x-w+x,go=u",
            "u-s,g-s,o+t",
            "u=t,g=t,o=t",
            "u=rwX,g=u,o=",
            "a=,u+r",
            "0755",
            "00755",
            "+01000",
            "-02000",
            "=0770",
            "a+-",
        ] {
            let gnu = create("tar", expression, umask);
            let local = create(XCT, expression, umask);
            let reference = ok(root, "tar", &["-tvf", "-"], Some(&gnu)).stdout;
            let actual = ok(root, "tar", &["-tvf", "-"], Some(&local)).stdout;
            assert_eq!(
                String::from_utf8_lossy(&actual),
                String::from_utf8_lossy(&reference),
                "{expression} under umask {umask:03o}",
            );
            assert_eq!(ok(root, XCT, &["-tvf", "-"], Some(&gnu)).stdout, reference);
        }
    }
    for expression in [
        "", "u", "u=078", "u=uu", "a+x,", "08", "+08", "a+777", "10000",
    ] {
        same_tar_result(root, &["-cf", "invalid.tar", "--mode", expression, "plain"]);
    }
    assert_eq!(
        fs::metadata(root.join("plain")).unwrap().mode() & 0o7777,
        0o644
    );
    assert_eq!(
        fs::metadata(root.join("program")).unwrap().mode() & 0o7777,
        0o751
    );
}

fn account_name(root: &Path, database: &str, id: u32) -> String {
    let entry = ok(root, "getent", &[database, &id.to_string()], None).stdout;
    String::from_utf8(entry)
        .unwrap()
        .split_once(':')
        .unwrap()
        .0
        .to_owned()
}

#[test]
fn gnu_tar_owner_and_group_maps_remap_headers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar owner map differential test");
        return;
    }
    fs::write(root.join("file"), b"test").unwrap();
    xc_core::times::set_file_mtime(root.join("file"), filetime::FileTime::from_unix_time(0, 0))
        .unwrap();
    let source = fs::metadata(root.join("file")).unwrap();
    let uid = source.uid();
    let gid = source.gid();
    let username = account_name(root, "passwd", uid);
    let groupname = account_name(root, "group", gid);
    for (users, groups) in [
        (
            format!(
                "  # owner mapping\n+{uid}\t\"Mapped Owner:1234\" # inline\n+{uid} unused:44\n"
            ),
            format!("\n+{gid} \"Example Group's Name:5678\"\n"),
        ),
        (format!("+{} Fallback-ignored:2\n", uid ^ 1), String::new()),
        (
            format!("\"{username}\" +0\n"),
            format!("\"{groupname}\" root\n"),
        ),
        (
            format!("+{uid} {}:4000000\n", "long-username-".repeat(4)),
            format!("+{gid} café-group:4000001\n"),
        ),
        (
            format!("+{uid} :0\n"),
            format!("+{gid} group\\ name:4321\n"),
        ),
    ] {
        fs::write(root.join("owners"), users).unwrap();
        fs::write(root.join("groups"), groups).unwrap();
        for format in ["gnu", "posix"] {
            for write_numeric in [false, true] {
                let mut flags = vec![
                    "-cvvf",
                    "-",
                    "--format",
                    format,
                    "--owner-map",
                    "owners",
                    "--group-map",
                    "groups",
                    "--owner=Fallback Owner:50",
                    "--group=Fallback Group:51",
                    "--mode=u=rw,go=r",
                    "file",
                ];
                if write_numeric {
                    flags.push("--numeric-owner");
                }
                let gnu = ok(root, "tar", &flags, None);
                let local = ok(root, XCT, &flags, None);
                assert_eq!(
                    local.stderr, gnu.stderr,
                    "{format} {write_numeric} {flags:?}"
                );
                for read_numeric in [false, true] {
                    let mut flags = vec!["-tvf", "-"];
                    if read_numeric {
                        flags.push("--numeric-owner");
                    }
                    let listing = ok(root, "tar", &flags, Some(&gnu.stdout)).stdout;
                    for (exe, data) in [
                        (XCT, &local.stdout),
                        ("tar", &local.stdout),
                        (XCT, &gnu.stdout),
                    ] {
                        assert_eq!(
                            String::from_utf8_lossy(&ok(root, exe, &flags, Some(data)).stdout),
                            String::from_utf8_lossy(&listing),
                            "{exe} {format} {write_numeric} {read_numeric}",
                        );
                    }
                }
            }
        }
    }
    fs::write(root.join("owners"), format!("+{uid} First:111\n")).unwrap();
    fs::write(root.join("more"), format!("+{uid} Later:222\n")).unwrap();
    let map_args = [
        "-cvvf",
        "-",
        "--owner-map=owners",
        "--owner-map=more",
        "--owner=Override:333",
        "file",
    ];
    assert_eq!(
        ok(root, XCT, &map_args, None).stderr,
        ok(root, "tar", &map_args, None).stderr
    );
    for exe in ["tar", XCT] {
        let archive = if exe == XCT {
            "append-xct.tar"
        } else {
            "append-gnu.tar"
        };
        ok(
            root,
            exe,
            &["-cf", archive, "--owner=initial:999", "file"],
            None,
        );
        ok(
            root,
            exe,
            &[
                "-rf",
                archive,
                "--owner-map=owners",
                "--group-map=groups",
                "--mode=a+rw",
                "file",
            ],
            None,
        );
    }
    assert_eq!(
        ok(root, "tar", &["-tvf", "append-xct.tar"], None).stdout,
        ok(root, "tar", &["-tvf", "append-gnu.tar"], None).stdout,
    );
    let gnu = ok(
        root,
        "tar",
        &["-cf", "-", "--owner=unknown-fixture-name-123", "file"],
        None,
    );
    let local = ok(
        root,
        XCT,
        &["-cf", "-", "--owner=unknown-fixture-name-123", "file"],
        None,
    );
    for flags in [&["-tvf", "-"][..], &["-tvf", "-", "--numeric-owner"][..]] {
        assert_eq!(
            ok(root, "tar", flags, Some(&gnu.stdout)).stdout,
            ok(root, "tar", flags, Some(&local.stdout)).stdout
        );
    }
}

#[test]
fn gnu_tar_account_map_diagnostics_and_ownership_comparison() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar account map differential test");
        return;
    }
    fs::write(root.join("file"), b"file").unwrap();
    set_file_mtime(root.join("file"), FileTime::from_unix_time(100, 0)).unwrap();
    let source = fs::metadata(root.join("file")).unwrap();
    let uid = source.uid();
    let gid = source.gid();
    fs::write(
        root.join("errors"),
        format!("# examples\nmissing-account-fixture +0\n+{uid} bad:4294967296\n+{uid} trailing:2 third-field\n+{uid} malformed:X\n"),
    ).unwrap();
    fs::write(root.join("broken-quote"), format!("+{uid} \"unfinished\n")).unwrap();
    for invalid in [
        "--owner-map=absent",
        "--owner-map=errors",
        "--group-map=errors",
        "--owner-map=broken-quote",
    ] {
        same_tar_result(root, &["-cf", "archive", invalid, "file"]);
        assert!(!root.join("archive").exists());
    }
    fs::write(root.join("owners"), format!("+{uid} mapped:4000123\n")).unwrap();
    fs::write(root.join("groups"), format!("+{gid} mapped:4000124\n")).unwrap();
    for format in ["ustar", "v7"] {
        same_tar_result(
            root,
            &[
                "-cf",
                "archive",
                "--format",
                format,
                "--owner-map=owners",
                "--group-map=groups",
                "file",
            ],
        );
        assert!(ok(root, "tar", &["-tf", "archive"], None).stdout.is_empty());
        same_tar_result(
            root,
            &[
                "-cf",
                "archive",
                "--format",
                format,
                "--group-map=groups",
                "file",
            ],
        );
        assert!(ok(root, "tar", &["-tf", "archive"], None).stdout.is_empty());
    }
    for format in ["gnu", "posix"] {
        ok(
            root,
            XCT,
            &[
                "-cf",
                "archive",
                "--format",
                format,
                "--owner-map=owners",
                "--group-map=groups",
                "file",
            ],
            None,
        );
        let args = ["-df", "archive", "--numeric-owner"];
        same_tar_result(root, &args);
        assert_eq!(
            cmd(root, XCT, &args, None).stdout,
            b"file: Uid differs\nfile: Gid differs\n"
        );
    }
    let user = account_name(root, "passwd", uid);
    let group = account_name(root, "group", gid);
    fs::write(root.join("owners"), format!("+{uid} \"{user}:7000\"\n")).unwrap();
    fs::write(root.join("groups"), format!("+{gid} \"{group}:7001\"\n")).unwrap();
    ok(
        root,
        XCT,
        &[
            "-cf",
            "archive",
            "--owner-map=owners",
            "--group-map=groups",
            "file",
        ],
        None,
    );
    same_tar_result(root, &["-df", "archive"]);
    if uid != 7000 && gid != 7001 {
        assert!(cmd(root, XCT, &["-df", "archive"], None).status.success());
    }
}

#[test]
fn gnu_tar_interactive_prompts_and_selected_members() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar interactive differential test");
        return;
    }
    fs::create_dir_all(root.join("tree/declined")).unwrap();
    fs::write(root.join("tree/a"), b"a").unwrap();
    fs::write(root.join("tree/declined/no-prompt"), b"no").unwrap();
    fs::write(root.join("tree/it's"), b"quote").unwrap();
    fs::write(root.join("tree/skip"), b"excluded").unwrap();
    fs::write(root.join("b"), b"b").unwrap();
    set_file_mtime(root.join("b"), FileTime::from_unix_time(100, 0)).unwrap();
    let compare = |args: &[&str], answers: &[u8]| {
        let expected = cmd(root, "tar", args, Some(answers));
        let actual = cmd(root, XCT, args, Some(answers));
        assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&actual.stderr),
            String::from_utf8_lossy(&expected.stderr).replace("tar: ", "xct: "),
            "{args:?}"
        );
        actual
    };
    assert_eq!(
        compare(
            &[
                "-cvwf", "created", "--sort=name", "--exclude=tree/skip",
                "tree", "missing", "b",
            ],
            b"yes\nYEP\nn\ny\nno\ny\n",
        ).stdout,
        b"add 'tree'?tree/\nadd 'tree/a'?tree/a\nadd 'tree/declined'?add 'tree/it\\'s'?tree/it's\nadd 'missing'?add 'b'?b\n"
    );
    assert_eq!(
        ok(root, "tar", &["-tf", "created"], None).stdout,
        b"tree/\ntree/a\ntree/it's\nb\n"
    );
    let source = "created";
    let selected = compare(
        &[
            "-xvOf",
            source,
            "--confirmation",
            "--strip-components=1",
            "--transform=s/a/A/",
        ],
        b"n\ny\n",
    );
    assert_eq!(selected.stdout, b"quote");
    assert!(String::from_utf8_lossy(&selected.stderr).starts_with("extract 'A'?"));
    compare(&["-cvwf", "empty", "missing", "b"], b"");
    assert!(ok(root, "tar", &["-tf", "empty"], None).stdout.is_empty());
    compare(&["-cvwf", "failed", "missing", "b"], b"y\ny\n");
    assert_eq!(ok(root, "tar", &["-tf", "failed"], None).stdout, b"b\n");
    compare(&["-cvWwf", "verified", "b"], b"y");
    compare(&["-twf", "verified"], b"no\n");
    compare(&["-dwf", "verified"], b"no\n");
    for format in ["gnu", "posix"] {
        ok(
            root,
            "tar",
            &["-cf", "labelled", "--format", format, "-V", "release", "b"],
            None,
        );
        compare(&["-xvwOf", "labelled"], b"n\ny\n");
    }

    for (exe, output) in [("tar", "gnu"), (XCT, "xct")] {
        set_file_mtime(root.join("b"), FileTime::from_unix_time(100, 0)).unwrap();
        fs::copy(root.join("created"), root.join(output)).unwrap();
        let appended = ok(
            root,
            exe,
            &["-rvwf", output, "tree/skip", "b"],
            Some(b"y\ny\nn\n"),
        );
        assert_eq!(
            appended.stdout,
            b"add 'tree/skip'?add 'tree/skip'?tree/skip\nadd 'b'?"
        );
        let unchanged = ok(root, exe, &["-uvwf", output, "b"], Some(b"y\ny\n"));
        assert!(unchanged.stdout.is_empty());
        set_file_mtime(root.join("b"), FileTime::from_unix_time(200, 0)).unwrap();
        let updated = ok(root, exe, &["-uvwf", output, "b"], Some(b"y\ny\n"));
        assert_eq!(updated.stdout, b"add 'b'?add 'b'?b\n");
        let concatenated = ok(root, exe, &["-Avwf", output, "verified"], Some(b"n\n"));
        assert_eq!(concatenated.stdout, b"add 'verified'?");
        let concatenated = ok(root, exe, &["-Avwf", output, "verified"], Some(b"y\n"));
        assert_eq!(concatenated.stdout, b"add 'verified'?");
        let deleted = ok(
            root,
            exe,
            &["--delete", "-wf", output, "tree/skip"],
            Some(b"n\n"),
        );
        assert!(deleted.stdout.is_empty());
        assert_eq!(
            ok(root, "tar", &["-tf", output], None).stdout,
            b"tree/\ntree/a\ntree/it's\nb\nb\nb\n"
        );

        let indexed = ok(
            root,
            exe,
            &["-xvOf", "verified", "--interactive", "--index-file=report"],
            Some(b"y\n"),
        );
        assert_eq!(indexed.stdout, b"b");
        assert!(indexed.stderr.is_empty());
        assert_eq!(fs::read(root.join("report")).unwrap(), b"extract 'b'?b\n");

        fs::write(root.join("remove"), b"r").unwrap();
        fs::write(root.join("keep"), b"k").unwrap();
        let bytes = ok(
            root,
            exe,
            &["-cvwzf", "-", "--remove-files", "keep", "remove"],
            Some(b"n\ny\n"),
        );
        assert_eq!(
            String::from_utf8_lossy(&bytes.stderr),
            "add 'keep'?add 'remove'?remove\n"
        );
        assert!(root.join("keep").exists());
        assert!(!root.join("remove").exists());
        assert_eq!(
            ok(root, "tar", &["-xzOf", "-"], Some(&bytes.stdout)).stdout,
            b"r"
        );
        let snapshot = format!("{output}.snapshot");
        let incremental = ok(
            root,
            exe,
            &[
                "-cvwf",
                output,
                "-g",
                &snapshot,
                "--sort=name",
                "--exclude=tree/skip",
                "tree",
            ],
            Some(b"n\ny\ny\ny\ny\n"),
        );
        assert_eq!(
            incremental.stdout,
            b"add 'tree'?add 'tree/declined'?tree/declined/\nadd 'tree/a'?tree/a\nadd 'tree/it\\'s'?tree/it's\nadd 'tree/declined/no-prompt'?tree/declined/no-prompt\n"
        );
        assert!(root.join(snapshot).exists());
    }
}

#[test]
fn gnu_tar_index_file_routes_reports_not_payload() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar index-file differential test");
        return;
    }
    fs::write(root.join("file"), b"archive payload\n").unwrap();
    xc_core::times::set_file_mtime(
        root.join("file"),
        filetime::FileTime::from_unix_time(101, 0),
    )
    .unwrap();
    ok(
        root,
        "tar",
        &["-cf", "archive", "-V", "marker", "file"],
        None,
    );
    let compare = |args: &[&str]| {
        let args = ["--index-file=report"]
            .into_iter()
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        let run = |tool: &str| {
            fs::write(root.join("report"), b"old reports are truncated").unwrap();
            let output = cmd(root, tool, &args, None);
            let report = fs::read(root.join("report")).unwrap();
            (output.status.code(), output.stdout, output.stderr, report)
        };
        let (expected_status, expected_out, expected_err, expected_report) = run("tar");
        let (status, stdout, stderr, report) = run(XCT);
        assert_eq!(status, expected_status, "{args:?}");
        assert_eq!(stdout, expected_out, "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&stderr),
            String::from_utf8_lossy(&expected_err).replace("tar: ", "xct: "),
            "{args:?}"
        );
        assert_eq!(report, expected_report, "{args:?}");
        (stdout, report)
    };
    assert_eq!(
        compare(&["-tRf", "archive"]),
        (
            vec![],
            b"block 0: marker\nblock 1: file\nblock 3: ** Block of NULs **\n".to_vec()
        )
    );
    assert_eq!(compare(&["-xvORf", "archive"]).0, b"archive payload\n");
    assert_eq!(
        compare(&["-xvf", "archive", "--to-command=cat"]).0,
        b"archive payload\n"
    );
    compare(&["-tvf", "archive", "missing"]);
    compare(&["--test-label", "-f", "archive"]);
    compare(&["--test-label", "-vf", "archive", "marker"]);
    compare(&[
        "-tvf",
        "archive",
        "--checkpoint=1",
        "--checkpoint-action=dot",
        "--checkpoint-action=echo=checkpoint",
    ]);
    compare(&["-cf", "silent", "file"]);
    compare(&["-cvWf", "checked", "file"]);
    fs::write(root.join("file"), b"different length").unwrap();
    let (stdout, report) = compare(&["-df", "archive"]);
    assert!(stdout.is_empty());
    assert!(String::from_utf8_lossy(&report).contains("file: Contents differ"));
    for exe in ["tar", XCT] {
        fs::copy(root.join("archive"), root.join("extended")).unwrap();
        let output = ok(
            root,
            exe,
            &["-rvf", "extended", "--index-file=report", "file"],
            None,
        );
        assert!(output.stdout.is_empty());
        assert_eq!(fs::read(root.join("report")).unwrap(), b"file\n");

        let output = ok(
            root,
            exe,
            &["-cvzf", "-", "--index-file=report", "file"],
            None,
        );
        assert!(output.stderr.is_empty());
        assert_eq!(fs::read(root.join("report")).unwrap(), b"file\n");
        assert_eq!(
            ok(root, "tar", &["-xzOf", "-"], Some(&output.stdout)).stdout,
            b"different length"
        );
    }
    same_tar_result(root, &["-tf", "archive", "--index-file=absent/report"]);
}

#[test]
fn xct_index_file_keeps_reports_separate_from_archive_and_input_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/file"), b"payload").unwrap();
    ok(root, XCT, &["-cf", "archive", "tree/file"], None);
    let archive = fs::read(root.join("archive")).unwrap();
    fs::hard_link(root.join("archive"), root.join("archive-alias")).unwrap();
    for index in ["archive", "./archive", "archive-alias"] {
        let output = cmd(root, XCT, &["-tf", "archive", "--index-file", index], None);
        assert_eq!(output.status.code(), Some(2), "{index}");
        assert_eq!(fs::read(root.join("archive")).unwrap(), archive);
    }
    let input = fs::File::open(root.join("archive")).unwrap();
    let output = Command::new(XCT)
        .current_dir(root)
        .env_remove("TAR_OPTIONS")
        .args(["-tf", "-", "--index-file=archive"])
        .stdin(Stdio::from(input))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::read(root.join("archive")).unwrap(), archive);
    let conflict = cmd(
        root,
        XCT,
        &["-cf", "archive", "--index-file=tree/file", "tree/file"],
        None,
    );
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(fs::read(root.join("tree/file")).unwrap(), b"payload");
    fs::write(root.join("names"), b"tree/file\n").unwrap();
    let conflict = cmd(
        root,
        XCT,
        &["-cf", "archive", "--index-file=names", "-T", "names"],
        None,
    );
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(fs::read(root.join("names")).unwrap(), b"tree/file\n");

    let gathered = ok(
        root,
        XCT,
        &[
            "-cvf",
            "archive",
            "--index-file=tree/index",
            "--sort=name",
            "tree",
        ],
        None,
    );
    assert!(gathered.stdout.is_empty());
    assert_eq!(
        fs::read(root.join("tree/index")).unwrap(),
        b"tree/\ntree/file\n"
    );
    assert_eq!(
        ok(root, XCT, &["-tf", "archive"], None).stdout,
        b"tree/\ntree/file\n"
    );
    ok(root, XCT, &["-tf", "archive", "--index-file=-"], None);
    assert_eq!(fs::read(root.join("-")).unwrap(), b"tree/\ntree/file\n");
    if Path::new("/dev/full").exists() {
        let broken = cmd(
            root,
            XCT,
            &["-tf", "archive", "--index-file=/dev/full"],
            None,
        );
        assert_eq!(broken.status.code(), Some(2));
    }
}

#[test]
fn gnu_tar_warning_selectors_and_status() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar warning controls differential test");
        return;
    }
    for token in ["bad-token", "file", "no-none", ""] {
        same_tar_result(root, &["-tf", "archive.tar", "--warning", token]);
    }
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/file"), b"data").unwrap();
    fs::write(root.join("tree/tag"), b"tag").unwrap();
    for warning in ["cachedir", "no-cachedir", "none"] {
        same_tar_result(
            root,
            &[
                "-cvf",
                "filtered.tar",
                "--exclude-tag=tag",
                "--warning",
                warning,
                "tree",
            ],
        );
    }
    for warning in ["ignore-archive", "no-ignore-archive"] {
        fs::write(root.join("tree/self.arc"), b"").unwrap();
        same_tar_result(
            root,
            &[
                "-cf",
                "tree/self.arc",
                "--warning",
                warning,
                "--sort=name",
                "tree",
            ],
        );
    }
    let _listener = std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap();
    for warning in ["file-ignored", "no-file-ignored"] {
        same_tar_result(
            root,
            &[
                "-cf",
                "sockets.tar",
                "--warning",
                warning,
                "socket",
                "tree/file",
            ],
        );
        assert_eq!(
            ok(root, XCT, &["-tf", "sockets.tar"], None).stdout,
            b"tree/file\n"
        );
    }

    fs::write(root.join("file"), b"original").unwrap();
    xc_core::times::set_file_mtime(
        root.join("file"),
        filetime::FileTime::from_unix_time(100, 0),
    )
    .unwrap();
    for warning in ["none", "file-unch", "no-file-unchanged"] {
        same_tar_result(
            root,
            &[
                "-cvf",
                "archive.tar",
                "--newer-mtime=@101",
                "--warning",
                warning,
                "file",
            ],
        );
    }
    fs::write(root.join("file-list"), b"file\0").unwrap();
    same_tar_result(root, &["-cf", "archive.tar", "-T", "file-list"]);
    same_tar_result(
        root,
        &[
            "-cf",
            "archive.tar",
            "-T",
            "file-list",
            "--warning=no-filename-with-nuls",
        ],
    );
    same_tar_result(
        root,
        &[
            "-cf",
            "archive.tar",
            "--warning=none",
            "--warning=filename-with-nuls",
            "-T",
            "file-list",
        ],
    );
    for flags in [
        &["--ignore-failed-read"][..],
        &["--ignore-failed-read", "--warning=no-failed-read"],
        &["--warning=none"],
        &["--warning=no-failed-read"],
    ] {
        let args = ["-cf", "failed.tar", "missing"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect::<Vec<_>>();
        same_tar_result(root, &args);
    }

    for flags in [
        &["--skip-old-files", "--warning=existing-file"][..],
        &["--skip-old-files", "--warning=none", "-v"],
        &["--skip-old-files", "-v", "--warning=no-verbose"],
        &[
            "--skip-old-files",
            "--warning=verbose",
            "--warning=no-existing-file",
        ],
        &["--keep-newer-files", "--warning=no-ignore-newer"],
        &[
            "--keep-newer-files",
            "--warning=none",
            "--warning=ignore-newer",
        ],
        &["--warning=none", "-k"],
    ] {
        let args = ["-xf", "archive.tar"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect::<Vec<_>>();
        same_tar_result(root, &args);
        assert_eq!(fs::read(root.join("file")).unwrap(), b"original");
    }
    let bytes = fs::read(root.join("archive.tar")).unwrap();
    fs::write(root.join("missing-zero.tar"), &bytes[..1024]).unwrap();
    fs::write(root.join("lone-zero.tar"), &bytes[..1536]).unwrap();
    for archive in ["missing-zero.tar", "lone-zero.tar"] {
        for flags in [
            &[][..],
            &["--warning=missing-zero-blocks"],
            &["--warning=none"],
            &["--warning=all", "--warning=no-alone-zero-block"],
            &["-iR", "--warning=all"],
            &["-R", "--warning=none"],
        ] {
            let args = ["-tf", archive]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            same_tar_result(root, &args);
        }
    }
}

#[test]
fn gnu_tar_warning_controls_for_pax_and_contiguous_records() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar PAX and contiguous warning differential test");
        return;
    }
    let mut writer = tar::Builder::new(fs::File::create(root.join("unusual.tar")).unwrap());
    writer
        .append_pax_extensions([
            ("fixture.unknown", &b"value"[..]),
            ("comment", &b"ignored"[..]),
        ])
        .unwrap();
    for name in ["first", "second"] {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).unwrap();
        header.set_mode(0o644);
        header.set_uid(unsafe { libc::geteuid() }.into());
        header.set_gid(unsafe { libc::getegid() }.into());
        header.set_mtime(100);
        header.set_entry_type(tar::EntryType::Continuous);
        header.set_size(4);
        header.set_cksum();
        writer.append(&header, &b"data"[..]).unwrap();
    }
    writer.finish().unwrap();
    same_tar_result(root, &["-tf", "unusual.tar"]);
    same_tar_result(
        root,
        &["-tf", "unusual.tar", "--pax-option=delete=fixture.*"],
    );
    same_tar_result(
        root,
        &["-tf", "unusual.tar", "--warning=no-unknown-keyword"],
    );
    same_tar_result(root, &["-xf", "unusual.tar"]);
    same_tar_result(
        root,
        &["-xf", "unusual.tar", "--warning=no-contiguous-cast"],
    );
    same_tar_result(root, &["-xf", "unusual.tar", "--warning=none"]);
    assert_eq!(fs::read(root.join("first")).unwrap(), b"data");
    assert_eq!(fs::read(root.join("second")).unwrap(), b"data");

    ok(
        root,
        "tar",
        &[
            "-cf",
            "old-time.tar",
            "--format=pax",
            "--mtime=@-100.25",
            "first",
        ],
        None,
    );
    same_tar_result(root, &["-xf", "old-time.tar"]);
    same_tar_result(root, &["-xf", "old-time.tar", "--warning=no-timestamp"]);
    same_tar_result(root, &["-xf", "old-time.tar", "--touch"]);
    let soon = filetime::FileTime::now().unix_seconds() + 3600;
    ok(
        root,
        "tar",
        &[
            "-cf",
            "future-time.tar",
            "--mtime",
            &format!("@{soon}"),
            "second",
        ],
        None,
    );
    for exe in ["tar", XCT] {
        let future = ok(root, exe, &["-xf", "future-time.tar"], None);
        let warning = String::from_utf8_lossy(&future.stderr);
        assert!(warning.contains("second: time stamp"), "{warning}");
        assert!(warning.ends_with(" s in the future\n"), "{warning}");
        let silent = ok(
            root,
            exe,
            &["-xf", "future-time.tar", "--warning=none"],
            None,
        );
        assert!(silent.stderr.is_empty());
    }
}

#[test]
fn gnu_tar_incremental_warning_classes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar incremental warnings differential test");
        return;
    }
    let mut reference = None;
    for (exe, name) in [("tar", "reference"), (XCT, "actual")] {
        let work = root.join(name);
        fs::create_dir_all(work.join("tree/old")).unwrap();
        let initial = ok(
            &work,
            exe,
            &[
                "-cf",
                "initial.tar",
                "--listed-incremental=snapshot",
                "--warning=none",
                "--warning=new-directory",
                "--sort=name",
                "tree",
            ],
            None,
        );
        fs::rename(work.join("tree/old"), work.join("tree/renamed")).unwrap();
        fs::create_dir(work.join("tree/created")).unwrap();
        let next = ok(
            &work,
            exe,
            &[
                "-cf",
                "new.tar",
                "--listed-incremental=snapshot",
                "--warning=none",
                "--warning=rename-directory",
                "--sort=name",
                "tree",
            ],
            None,
        );
        let messages = [initial.stderr, next.stderr]
            .map(|stderr| String::from_utf8(stderr).unwrap().replace("tar: ", "xct: "));
        if let Some(reference) = reference.take() {
            assert_eq!(messages, reference);
        } else {
            assert_eq!(
                messages,
                [
                    "xct: tree: Directory is new\nxct: tree/old: Directory is new\n",
                    "xct: tree/renamed: Directory has been renamed from 'tree/old'\n",
                ]
            );
            reference = Some(messages);
        }
    }
}

#[test]
fn gnu_tar_remove_files_after_storing_members() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar remove-files differential test");
        return;
    }
    let mut reference = None;
    for (exe, name) in [("tar", "reference"), (XCT, "actual")] {
        let work = root.join(name);
        fs::create_dir(&work).unwrap();
        fs::create_dir_all(work.join("input/nested")).unwrap();
        fs::write(work.join("input/data"), b"payload").unwrap();
        fs::hard_link(work.join("input/data"), work.join("input/nested/hard")).unwrap();
        symlink("data", work.join("input/symbolic")).unwrap();
        let raw = std::ffi::OsStr::from_bytes(b"native\xff");
        fs::write(work.join("input/nested").join(raw), b"native path").unwrap();
        let created = ok(
            &work,
            exe,
            &[
                "-cWvf",
                "saved.tar",
                "--sort=name",
                "--remove-files",
                "input",
            ],
            None,
        );
        assert!(!work.join("input").exists());
        if let Some(reference) = reference.take() {
            assert_eq!(created.stdout, reference);
        } else {
            reference = Some(created.stdout);
        }
        ok(&work, "tar", &["-xf", "saved.tar"], None);
        assert_eq!(fs::read(work.join("input/data")).unwrap(), b"payload");
        assert_eq!(
            fs::metadata(work.join("input/data")).unwrap().ino(),
            fs::metadata(work.join("input/nested/hard")).unwrap().ino()
        );
        assert_eq!(
            fs::read_link(work.join("input/symbolic")).unwrap(),
            Path::new("data")
        );
        assert_eq!(
            fs::read(work.join("input/nested").join(raw)).unwrap(),
            b"native path"
        );

        let kept = cmd(
            &work,
            exe,
            &[
                "-cf",
                "filtered.tar",
                "--remove-files",
                "--exclude=input/nested",
                "--exclude=input/symbolic",
                "input",
                "missing",
            ],
            None,
        );
        assert_eq!(kept.status.code(), Some(2), "{exe}");
        let diagnostics = String::from_utf8_lossy(&kept.stderr).replace("tar: ", "xct: ");
        assert_eq!(
            diagnostics,
            "xct: missing: Cannot stat: No such file or directory\n\
             xct: input: Cannot rmdir: Directory not empty\n\
             xct: Exiting with failure status due to previous errors\n"
        );
        assert!(!work.join("input/data").exists());
        assert!(work.join("input/nested/hard").exists());
        assert!(
            fs::symlink_metadata(work.join("input/symbolic"))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(
            ok(&work, "tar", &["-tf", "filtered.tar"], None).stdout,
            b"input/\ninput/data\n"
        );

        fs::write(work.join("entry"), b"original").unwrap();
        set_file_mtime(work.join("entry"), FileTime::from_unix_time(100, 0)).unwrap();
        ok(&work, exe, &["-cf", "update.tar", "entry"], None);
        ok(
            &work,
            exe,
            &["-uf", "update.tar", "--remove-files", "entry"],
            None,
        );
        assert!(work.join("entry").exists());
        fs::write(work.join("entry"), b"recent").unwrap();
        set_file_mtime(work.join("entry"), FileTime::from_unix_time(200, 0)).unwrap();
        ok(
            &work,
            exe,
            &["-uf", "update.tar", "--remove-files", "entry"],
            None,
        );
        assert!(!work.join("entry").exists());
        fs::write(work.join("another"), b"appended").unwrap();
        ok(
            &work,
            exe,
            &["-rf", "update.tar", "--remove-files", "another"],
            None,
        );
        assert!(!work.join("another").exists());
        assert_eq!(
            ok(&work, "tar", &["-tf", "update.tar"], None).stdout,
            b"entry\nentry\nanother\n"
        );

        symlink("input/nested/hard", work.join("followed")).unwrap();
        let pipe = ok(
            &work,
            exe,
            &["-chzf", "-", "--remove-files", "followed"],
            None,
        );
        assert!(!work.join("followed").exists());
        assert!(work.join("input/nested/hard").exists());
        assert_eq!(
            ok(&work, "tar", &["-xOzf", "-"], Some(&pipe.stdout)).stdout,
            b"payload"
        );
        fs::create_dir(work.join("cwd")).unwrap();
        fs::write(work.join("cwd/member"), b"data").unwrap();
        ok(
            &work,
            exe,
            &["-cf", "cwd.tar", "--remove-files", "-C", "cwd", "."],
            None,
        );
        assert!(!work.join("cwd").exists());
    }
}

#[test]
fn xct_remove_files_keeps_sources_if_output_fails_or_path_is_replaced() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("input")).unwrap();
    fs::write(root.join("input/data"), b"data").unwrap();
    for (archive, compressor) in [
        ("/dev/full", None),
        ("failed.tar", Some("cat >/dev/null; exit 7")),
        ("not-a-file", None),
    ] {
        if archive == "/dev/full" && !Path::new(archive).exists() {
            continue;
        }
        if archive == "not-a-file" {
            fs::create_dir(root.join(archive)).unwrap();
        }
        let mut args = vec!["-cf", archive, "--remove-files"];
        if let Some(compressor) = compressor {
            args.extend(["-I", compressor]);
        }
        args.push("input");
        assert_eq!(
            cmd(root, XCT, &args, None).status.code(),
            Some(2),
            "{args:?}"
        );
        assert_eq!(fs::read(root.join("input/data")).unwrap(), b"data");
    }
    let args = [
        "-cf",
        "saved.tar",
        "--remove-files",
        "-I",
        "cat; mv input/data original; printf replacement >input/data",
        "input/data",
    ];
    let replaced = cmd(root, XCT, &args, None);
    assert_eq!(replaced.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&replaced.stderr).contains("source changed after it was scanned")
    );
    assert_eq!(fs::read(root.join("input/data")).unwrap(), b"replacement");
    assert_eq!(fs::read(root.join("original")).unwrap(), b"data");
    assert_eq!(ok(root, XCT, &["-xOf", "saved.tar"], None).stdout, b"data");

    let output = fs::File::create(root.join("input/redirect.tar")).unwrap();
    let result = Command::new(XCT)
        .args(["-cf", "-", "--remove-files", "input"])
        .env_remove("TAR_OPTIONS")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("archive cannot contain itself"));
    assert!(!root.join("input/data").exists());
    assert_eq!(
        ok(root, XCT, &["-tf", "input/redirect.tar"], None).stdout,
        b"input/\ninput/data\n"
    );
}

#[test]
fn gnu_tar_date_inputs_and_pax_expansion() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar date input differential test");
        return;
    }
    fs::write(root.join("file"), b"contents").unwrap();
    fs::write(root.join("stamp"), b"reference").unwrap();
    set_file_mtime(root.join("stamp"), FileTime::from_unix_time(42, 789)).unwrap();
    fs::create_dir(root.join("gnu")).unwrap();
    fs::create_dir(root.join("xct")).unwrap();
    for stamp in [
        "2021-06-01 08:12:03.123456789 +05:30",
        "2021-06-01 08:12:03 UTC 2 days ago",
        r#"TZ="America/New_York" 2021-06-01 08:12:00"#,
        "1969-12-31 23:59:59.75 UTC",
        "@-0.0000000001",
        "1970-01-01 00:00:00",
        "./stamp",
    ] {
        let args = [
            "-cvf",
            "dated.tar",
            "--format=posix",
            "--mtime",
            stamp,
            "file",
        ];
        let gnu = ok(root, "tar", &args, None);
        ok(root, "tar", &["-xf", "dated.tar", "-C", "gnu"], None);
        let ours = ok(root, XCT, &args, None);
        ok(root, "tar", &["-xf", "dated.tar", "-C", "xct"], None);
        assert_eq!(gnu.stdout, ours.stdout, "{stamp}");
        assert_eq!(
            String::from_utf8_lossy(&gnu.stderr).replace("tar:", "xct:"),
            String::from_utf8_lossy(&ours.stderr),
            "{stamp}"
        );
        assert_eq!(
            xc_core::times::modified(&fs::metadata(root.join("gnu/file")).unwrap()),
            xc_core::times::modified(&fs::metadata(root.join("xct/file")).unwrap()),
            "{stamp}"
        );
    }
    same_tar_result(
        root,
        &[
            "-cvf",
            "dated.tar",
            "--mtime=@90",
            "--mtime=invalid-date",
            "file",
        ],
    );
    same_tar_result(root, &["-cf", "dated.tar", "--mtime=./missing", "file"]);
    same_tar_result(
        root,
        &[
            "-cvf",
            "dated.tar",
            "--mtime=@0",
            "--pax-option=mtime:={1970-01-02T00:00:00.123456Z},custom={./stamp}",
            "file",
        ],
    );
    ok(root, "tar", &["-xf", "dated.tar", "-C", "xct"], None);
    assert_eq!(
        xc_core::times::modified(&fs::metadata(root.join("xct/file")).unwrap()),
        FileTime::from_unix_time(86_400, 123_456_000)
    );
}

#[test]
fn gnu_tar_newer_filters_members_by_timestamp() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar newer filter differential test");
        return;
    }
    fs::create_dir(root.join("tree")).unwrap();
    for (path, seconds, nanos) in [
        ("tree/old", 25, 0),
        ("tree/equal", 100, 0),
        ("tree/fraction", 100, 400_000_000),
        ("tree/new", 200, 0),
        ("tree", 25, 0),
    ] {
        if path != "tree" {
            fs::write(root.join(path), path.as_bytes()).unwrap();
        }
        set_file_mtime(root.join(path), FileTime::from_unix_time(seconds, nanos)).unwrap();
    }
    for threshold in [
        "--newer=@100",
        "--after-date=@100",
        "--newer-mtime=1970-01-01T00:01:40Z",
        "--newer-mtime=./tree/fraction",
    ] {
        same_tar_result(
            root,
            &["-cvf", "selected.tar", "--sort=name", threshold, "tree"],
        );
    }
    same_tar_result(
        root,
        &["cvfN", "selected.tar", "@100", "--sort=name", "tree"],
    );
    for (flag, desired) in [
        ("--newer=@100", b"tree/old\n".as_slice()),
        ("--newer-mtime=@100", b"".as_slice()),
    ] {
        let args = ["-cvf", "selected.tar", flag, "tree/old"];
        same_tar_result(root, &args);
        assert_eq!(ok(root, XCT, &args, None).stdout, desired, "{flag}");
    }
    let archive = "all.tar";
    ok(
        root,
        "tar",
        &["-cf", archive, "--format=posix", "--sort=name", "tree"],
        None,
    );
    for args in [
        vec!["-tf", archive, "--newer-mtime=@100"],
        vec![
            "-tf",
            archive,
            "--newer-mtime=@100.1",
            "--show-omitted-dirs",
        ],
        vec!["-tf", archive, "--show-omitted-dirs", "--exclude=tree"],
        vec!["-tf", archive, "--newer=@101", "tree/old"],
        vec!["-xOf", archive, "--newer-mtime=@100.1", "tree"],
        vec!["-tf", archive, "--newer=@200", "--newer-mtime=@101"],
        vec![
            "-tf",
            archive,
            "--newer=@200",
            "--listed-incremental=snapshot",
        ],
    ] {
        same_tar_result(root, &args);
    }
    assert_eq!(
        ok(root, XCT, &["-tf", archive, "--newer-mtime=@100.1"], None).stdout,
        b"tree/new\n"
    );
    fs::write(root.join("tree/old"), b"changed").unwrap();
    same_tar_result(root, &["-df", archive, "--newer=@100"]);
    same_tar_result(root, &["-tvf", archive, "--full-time", "--newer=@100"]);
    same_tar_result(
        root,
        &[
            "-xf",
            archive,
            "--newer=@100",
            "tree/fraction",
            "--to-command=printf '%s\\n' \"$TAR_MTIME\"",
        ],
    );
    fs::create_dir(root.join("restore")).unwrap();
    ok(
        root,
        XCT,
        &["-xf", archive, "--newer=@100", "-C", "restore"],
        None,
    );
    assert_eq!(
        xc_core::times::modified(&fs::metadata(root.join("restore/tree/fraction")).unwrap()),
        FileTime::from_unix_time(100, 0)
    );
    for (tool, archive) in [("tar", "gnu.tar"), (XCT, "xct.tar")] {
        ok(root, tool, &["-cf", archive, "tree/equal"], None);
        ok(
            root,
            tool,
            &["-rf", archive, "--newer-mtime=@100", "tree/fraction"],
            None,
        );
        ok(
            root,
            tool,
            &["-uf", archive, "--newer-mtime=@10000", "tree/new"],
            None,
        );
        assert_eq!(
            ok(root, "tar", &["-tf", archive], None).stdout,
            b"tree/equal\ntree/fraction\n"
        );
    }
}

#[test]
fn gnu_tar_ownership_modes_and_timestamps() {
    use filetime::FileTime;
    use std::os::unix::fs::PermissionsExt;
    use xc_core::times::{set_file_mtime, set_symlink_file_times};
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar metadata differential test");
        return;
    }
    fs::write(root.join("script"), b"#!/bin/sh\n").unwrap();
    symlink("script", root.join("alias")).unwrap();
    fs::set_permissions(root.join("script"), fs::Permissions::from_mode(0o751)).unwrap();
    let stamp = FileTime::from_unix_time(160, 123_456_789);
    set_file_mtime(root.join("script"), stamp).unwrap();
    set_symlink_file_times(root.join("alias"), stamp, stamp).unwrap();
    let uid = fs::metadata(root.join("script")).unwrap().uid();
    let gid = fs::metadata(root.join("script")).unwrap().gid();
    for (writer, reader, archive, destination) in [
        (XCT, "tar", "xct.tar", "gnu-extract"),
        ("tar", XCT, "gnu.tar", "xct-extract"),
    ] {
        ok(
            root,
            writer,
            &["-cf", archive, "--format=posix", "script", "alias"],
            None,
        );
        fs::create_dir(root.join(destination)).unwrap();
        ok(
            root,
            reader,
            &["-xpf", archive, "-C", destination, "--same-owner"],
            None,
        );
        for path in ["script", "alias"] {
            let result = fs::symlink_metadata(root.join(destination).join(path)).unwrap();
            assert_eq!((result.uid(), result.gid()), (uid, gid));
            assert_eq!(xc_core::times::modified(&result), stamp);
            if path == "script" {
                assert_eq!(result.mode() & 0o777, 0o751);
            }
        }
    }
    fs::create_dir(root.join("touch")).unwrap();
    ok(
        root,
        XCT,
        &[
            "-xmf",
            "gnu.tar",
            "-C",
            "touch",
            "--no-same-owner",
            "--no-same-permissions",
        ],
        None,
    );
    assert!(xc_core::times::modified(&fs::metadata(root.join("touch/script")).unwrap()) > stamp);
    assert_ne!(
        fs::metadata(root.join("touch/script")).unwrap().mode() & 0o100,
        0
    );
    let exported = ok(
        root,
        XCT,
        &[
            "-cf",
            "-",
            "--format=posix",
            "--owner=fixture:50001",
            "--group=fixture-group:50002",
            "--numeric-owner",
            "--mtime=@-0.25",
            "--mode=4700",
            "script",
        ],
        None,
    );
    let gnu_listing = ok(root, "tar", &["-tvf", "-"], Some(&exported.stdout));
    let line = String::from_utf8(gnu_listing.stdout).unwrap();
    assert!(line.starts_with("-rws------ 50001/50002"), "{line}");
    assert!(line.contains("1970-01-01 00:00"), "{line}");
    fs::create_dir(root.join("negative")).unwrap();
    ok(
        root,
        "tar",
        &["-xf", "-", "-C", "negative", "--no-same-owner"],
        Some(&exported.stdout),
    );
    assert_eq!(
        xc_core::times::modified(&fs::metadata(root.join("negative/script")).unwrap()),
        FileTime::from_unix_time(-1, 750_000_000)
    );
    let opts = ["--full-time", "-tvf", "-"];
    let reference = ok(root, "tar", &opts, Some(&exported.stdout));
    let actual = ok(root, XCT, &opts, Some(&exported.stdout));
    assert_eq!(reference.stdout, actual.stdout);

    for (archive, mtime, expected) in [
        ("older", "@1.25", FileTime::from_unix_time(1, 250_000_000)),
        ("later", "@200.25", stamp),
    ] {
        ok(
            root,
            XCT,
            &[
                "-cf",
                archive,
                "--format=posix",
                "--clamp-mtime",
                "--mtime",
                mtime,
                "script",
            ],
            None,
        );
        let dest = format!("restore-{archive}");
        fs::create_dir(root.join(&dest)).unwrap();
        ok(root, "tar", &["-xf", archive, "-C", &dest], None);
        assert_eq!(
            xc_core::times::modified(&fs::metadata(root.join(dest).join("script")).unwrap()),
            expected
        );
    }

    // A packaged xc also preserves the executable bit without restoring special bits.
    ok(root, XC, &["extract", "gnu.tar", "-C", "xc-extract"], None);
    assert_ne!(
        fs::metadata(root.join("xc-extract/script")).unwrap().mode() & 0o100,
        0
    );
}

#[test]
fn gnu_tar_preserves_source_atime_on_create_append_compare_and_verify() {
    use filetime::FileTime;
    use xc_core::times::set_file_times;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar access-time differential test");
        return;
    }
    let accessed = FileTime::from_unix_time(100, 123_456_789);
    let modified = FileTime::from_unix_time(200, 987_654_321);
    for invalid in ["--atime-preserve=none", "--atime-preserve="] {
        same_tar_result(root, &[invalid, "-tf", "absent"]);
    }

    for (case, commands) in [
        ("create", &["-cf", "backup.tar", "tree"][..]),
        ("append", &["-rf", "backup.tar", "tree"]),
        ("compare", &["-df", "backup.tar"]),
        ("verify", &["-cWf", "backup.tar", "tree"]),
        (
            "repeated",
            &[
                "-cf",
                "backup.tar",
                "--hard-dereference",
                "tree/a",
                "tree/b",
                "tree/a",
            ],
        ),
        (
            "incremental",
            &["-cf", "backup.tar", "-g", "snapshot", "tree"],
        ),
        (
            "sparse",
            &["-cSWf", "backup.tar", "--hole-detection=raw", "tree"],
        ),
        ("remove", &["-cWf", "backup.tar", "--remove-files", "tree"]),
    ] {
        for (mode, options) in [
            ("ordinary", &[][..]),
            ("replace", &["--atime-preserve=s", "--atime-preserve"]),
            ("system", &["--atime-preserve=r", "--atime-preserve=s"]),
        ] {
            let mut states = Vec::new();
            for (tag, exe) in [("gnu", "tar"), ("xct", XCT)] {
                let dir = root.join(format!("{case}-{mode}-{tag}"));
                fs::create_dir_all(dir.join("tree")).unwrap();
                fs::write(dir.join("tree/a"), b"data").unwrap();
                if case == "sparse" {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(dir.join("tree/a"))
                        .unwrap()
                        .set_len(256 * 1024)
                        .unwrap();
                }
                fs::hard_link(dir.join("tree/a"), dir.join("tree/b")).unwrap();
                fs::write(dir.join("seed"), b"seed").unwrap();
                let entries = ["tree", "tree/a"];
                let initialize_times = || {
                    for name in entries {
                        set_file_times(dir.join(name), accessed, modified).unwrap();
                    }
                };
                initialize_times();
                if case == "append" || case == "compare" {
                    let member = if case == "append" { "seed" } else { "tree" };
                    ok(&dir, "tar", &["-cf", "backup.tar", member], None);
                    initialize_times();
                }
                let samples = entries.map(|name| fs::metadata(dir.join(name)).unwrap());
                let args = options.iter().chain(commands).copied().collect::<Vec<_>>();
                let run = cmd(&dir, exe, &args, None);
                assert!(
                    run.status.success(),
                    "{case} {mode} {exe}: {}",
                    String::from_utf8_lossy(&run.stderr)
                );
                let after = entries.map(|name| fs::metadata(dir.join(name)).ok());
                let states_for_tool = after
                    .into_iter()
                    .zip(samples)
                    .map(|(after, before)| {
                        after.map(|after| {
                            (
                                xc_core::times::accessed(&after)
                                    == xc_core::times::accessed(&before),
                                xc_core::times::modified(&after)
                                    == xc_core::times::modified(&before),
                                (after.ctime(), after.ctime_nsec())
                                    == (before.ctime(), before.ctime_nsec()),
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                states.push(states_for_tool);
                fs::create_dir(dir.join("restored")).unwrap();
                ok(&dir, XCT, &["-xf", "backup.tar", "-C", "restored"], None);
                assert!(
                    fs::read(dir.join("restored/tree/a"))
                        .unwrap()
                        .starts_with(b"data"),
                    "{case} {mode} {exe}"
                );
            }
            assert_eq!(states[0], states[1], "{case} {mode}");
            if case == "remove" {
                assert_eq!(states[1], [None, None]);
            } else if mode == "system" {
                assert_eq!(
                    states[1],
                    [Some((true, true, true)), Some((true, true, true))]
                );
            } else if mode == "replace" {
                assert_eq!(
                    states[1][1].map(|(atime, mtime, _)| (atime, mtime)),
                    Some((true, true))
                );
            }
        }
    }

    fs::create_dir(root.join("cache")).unwrap();
    for exe in ["tar", XCT] {
        let tag = root.join("cache/CACHEDIR.TAG");
        fs::write(&tag, b"Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        fs::write(root.join("cache/content"), b"data").unwrap();
        set_file_times(&tag, accessed, modified).unwrap();
        ok(
            root,
            exe,
            &[
                "-cf",
                "cached.tar",
                "--exclude-caches-all",
                "--atime-preserve=system",
                "cache",
            ],
            None,
        );
        assert_eq!(
            xc_core::times::accessed(&fs::metadata(&tag).unwrap()),
            accessed
        );
        assert!(
            ok(root, XCT, &["-tf", "cached.tar"], None)
                .stdout
                .is_empty(),
            "{exe} did not honor the cache tag"
        );
    }
}

#[test]
fn gnu_tar_sparse_extents_in_both_directions() {
    use std::io::{Seek, SeekFrom};
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar sparse differential test");
        return;
    }
    let input = root.join("sparse");
    let mut file = fs::File::create(&input).unwrap();
    // Enough disjoint extents to require old GNU extension headers, plus a trailing hole.
    for i in 0..27 {
        file.seek(SeekFrom::Start(32_768 * i + 33)).unwrap();
        file.write_all(i.to_string().as_bytes()).unwrap();
    }
    file.set_len(2_000_023).unwrap();
    drop(file);
    let source_meta = fs::metadata(&input).unwrap();
    if source_meta.blocks() * 512 >= source_meta.len() {
        eprintln!("skipping sparse assertions on a filesystem without sparse files");
        return;
    }
    let original = fs::read(&input).unwrap();
    for (name, format, version, detection) in [
        ("gnu", "gnu", None, "seek"),
        ("oldgnu-raw", "oldgnu", None, "raw"),
        ("pax00", "posix", Some("0.0"), "seek"),
        ("pax01", "posix", Some("0.1"), "seek"),
        ("pax10", "posix", Some("1.0"), "raw"),
    ] {
        for (writer, reader, tag) in [(XCT, "tar", "xct"), ("tar", XCT, "gnu")] {
            let archive = format!("{name}-{tag}.tar");
            let hole = format!("--hole-detection={detection}");
            let vflag = version.map(|version| format!("--sparse-version={version}"));
            let create = ["-cSf", archive.as_str(), "--format", format, &hole]
                .into_iter()
                .chain(vflag.as_deref())
                .chain(["sparse"])
                .collect::<Vec<_>>();
            ok(root, writer, &create, None);
            assert!(fs::metadata(root.join(&archive)).unwrap().len() < source_meta.len() / 2);
            assert_eq!(
                ok(root, reader, &["-tf", &archive], None).stdout,
                b"sparse\n"
            );
            let dest = format!("restored-{name}-{tag}");
            fs::create_dir(root.join(&dest)).unwrap();
            ok(root, reader, &["-xf", &archive, "-C", &dest], None);
            let output = root.join(&dest).join("sparse");
            assert_eq!(fs::read(&output).unwrap(), original);
            let restored = fs::metadata(&output).unwrap();
            assert!(
                restored.blocks() * 512 < restored.len() / 2,
                "holes were materialized: {name}-{tag}"
            );
            if tag == "gnu" {
                let dest = format!("xc-{name}");
                ok(root, XC, &["extract", &archive, "-C", &dest], None);
                let output = root.join(dest).join("sparse");
                assert_eq!(fs::read(&output).unwrap(), original);
                let meta = fs::metadata(output).unwrap();
                assert!(meta.blocks() * 512 < meta.len() / 2);
            }
            fs::write(root.join("after-sparse"), b"regular member").unwrap();
            ok(root, XCT, &["-rf", &archive, "after-sparse"], None);
            assert_eq!(
                ok(root, "tar", &["-xOf", &archive, "sparse"], None).stdout,
                original
            );
            ok(root, XCT, &["--delete", "-f", &archive, "sparse"], None);
            assert_eq!(
                ok(root, "tar", &["-tf", &archive], None).stdout,
                b"after-sparse\n"
            );
        }
    }
}

#[test]
fn gnu_tar_sparse_volumes_interoperate_in_all_formats() {
    use std::io::{Seek, SeekFrom};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let mut sparse = fs::File::create(root.join("sparse")).unwrap();
    for i in 0..60 {
        sparse.seek(SeekFrom::Start(i * 65_536 + 17)).unwrap();
        sparse
            .write_all(format!("extent-{i}\n").as_bytes())
            .unwrap();
    }
    sparse.set_len(8 * 1024 * 1024).unwrap();
    if sparse.metadata().unwrap().blocks() * 512 >= 4 * 1024 * 1024 {
        eprintln!("skipping multi-volume sparse check on a filesystem without holes");
        return;
    }
    drop(sparse);
    let expected = fs::read(root.join("sparse")).unwrap();
    fs::write(root.join("leading"), [b'v'; 1024]).unwrap();
    fs::write(root.join("tail"), b"member after sparse payload").unwrap();
    for (format, version) in [
        ("gnu", None),
        ("posix", Some("0.0")),
        ("posix", Some("0.1")),
        ("posix", Some("1.0")),
    ] {
        for (writer, reader, tag) in [("tar", XCT, "ref"), (XCT, "tar", "xct")] {
            let stem = format!("{format}-{}-{tag}", version.unwrap_or("old"));
            let names = (1..=32).map(|n| format!("{stem}-{n}")).collect::<Vec<_>>();
            let version = version.map(|version| format!("--sparse-version={version}"));
            let volumes = names.iter().flat_map(|name| ["-f", name.as_str()]);
            let mut create = vec!["-cSM", "-H", format, "-b4", "-L8", "--hole-detection=raw"];
            create.extend(version.as_deref());
            create.extend(volumes.clone());
            create.extend(["leading", "sparse", "tail"]);
            ok(root, writer, &create, None);
            assert!(root.join(&names[2]).exists(), "{stem} did not cross media");
            let stored: u64 = names
                .iter()
                .take_while(|name| root.join(name).exists())
                .map(|name| fs::metadata(root.join(name)).unwrap().len())
                .sum();
            assert!(
                stored < expected.len() as u64 / 8,
                "{stem} materialized holes"
            );
            let mut list = vec!["-tM", "-b4"];
            list.extend(volumes.clone());
            assert_eq!(
                ok(root, reader, &list, None).stdout,
                b"leading\nsparse\ntail\n"
            );
            fs::create_dir(root.join(&stem)).unwrap();
            let mut extract = vec!["-xM", "-b4", "-C", &stem];
            extract.extend(volumes.clone());
            ok(root, reader, &extract, None);
            let output = root.join(&stem).join("sparse");
            assert_eq!(fs::read(&output).unwrap(), expected, "{stem}");
            let stat = fs::metadata(output).unwrap();
            assert!(
                stat.blocks() * 512 < stat.len() / 8,
                "{stem} restored holes as data"
            );
            assert_eq!(
                fs::read(root.join(&stem).join("tail")).unwrap(),
                b"member after sparse payload"
            );

            let mut compare = vec!["-dM", "-b4"];
            compare.extend(volumes.clone());
            ok(root, XCT, &compare, None);
            let mut wrong = vec![
                "-xOM", "-b4", "-f", &names[0], "-f", &names[2], "-f", &names[1], "sparse",
            ];
            wrong.extend(names[3..].iter().flat_map(|name| ["-f", name.as_str()]));
            let result = cmd(root, XCT, &wrong, None);
            assert_eq!(result.status.code(), Some(2), "{stem}");
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("out of sequence"),
                "{stem}: {result:?}"
            );
        }
    }
}

#[test]
fn xct_sparse_map_rollover_preserves_gnu_interchange() {
    use std::io::{Seek, SeekFrom};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut file = fs::File::create(root.join("sparse")).unwrap();
    for i in 0..60 {
        file.seek(SeekFrom::Start(i * 65_536 + 2)).unwrap();
        file.write_all(b"map").unwrap();
    }
    file.set_len(8 * 1024 * 1024).unwrap();
    if file.metadata().unwrap().blocks() * 512 >= 4 * 1024 * 1024 {
        return;
    }
    drop(file);
    let expected = fs::read(root.join("sparse")).unwrap();
    for (format, leading, first_len) in [("gnu", 2048, 4096), ("posix", 512, 2048)] {
        fs::write(root.join("leading"), vec![b'v'; leading]).unwrap();
        let names = (1..=40)
            .map(|n| format!("{format}-{n}"))
            .collect::<Vec<_>>();
        let volumes = names.iter().flat_map(|name| ["-f", name.as_str()]);
        let mut create = vec!["-cSM", "-H", format, "-L4", "-b4", "--hole-detection=raw"];
        create.extend(volumes.clone());
        create.extend(["leading", "sparse"]);
        ok(root, XCT, &create, None);
        assert_eq!(
            fs::metadata(root.join(&names[0])).unwrap().len(),
            first_len,
            "{format}"
        );
        let second = fs::read(root.join(&names[1])).unwrap();
        if format == "gnu" {
            // The first volume ended in the old GNU extension map. The
            // next medium starts with a full-size, zero-offset marker.
            assert_eq!(second[156], b'M');
            let size = std::str::from_utf8(&second[124..135]).unwrap();
            assert_eq!(u64::from_str_radix(size, 8).unwrap(), expected.len() as u64);
            assert!(second[369..380].iter().all(|&byte| byte == b'0'));
        } else {
            // The second volume starts with the sparse header so GNU tar
            // never sees a transport prefix in the middle of its map.
            assert_eq!(second[156], b'x');
        }
        let mut read = vec!["-xOM", "-b4"];
        read.extend(volumes);
        read.push("sparse");
        assert_eq!(ok(root, XCT, &read, None).stdout, expected);
        if gnu_tar(root) {
            assert_eq!(ok(root, "tar", &read, None).stdout, expected);
        }
    }
}

#[test]
fn xct_sparse_volume_edits_continue_at_the_compact_payload() {
    use std::io::{Seek, SeekFrom};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut file = fs::File::create(root.join("sparse")).unwrap();
    for i in 0..9 {
        file.seek(SeekFrom::Start(i * 65_536)).unwrap();
        file.write_all(&[i as u8 + 1; 2048]).unwrap();
    }
    file.set_len(1024 * 1024).unwrap();
    if file.metadata().unwrap().blocks() * 512 >= 512 * 1024 {
        return;
    }
    drop(file);
    let expected = fs::read(root.join("sparse")).unwrap();
    fs::write(root.join("base"), b"existing archive").unwrap();
    let baseline = [
        "-b4", "-f", "part1", "-f", "part2", "-f", "part3", "-f", "part4", "-f", "part5", "-f",
        "part6",
    ];
    for format in ["gnu", "posix"] {
        for cat in [false, true] {
            ok(
                root,
                XCT,
                &["-cf", "part1", "-H", format, "-b4", "base"],
                None,
            );
            let mut edit = if cat {
                ok(
                    root,
                    XCT,
                    &[
                        "-cSf",
                        "extra.tar",
                        "-H",
                        format,
                        "-b4",
                        "--hole-detection=raw",
                        "sparse",
                    ],
                    None,
                );
                vec!["-AM", "-L8"]
            } else {
                vec!["-rSM", "-L8", "--hole-detection=raw"]
            };
            edit.extend(baseline);
            edit.push(if cat { "extra.tar" } else { "sparse" });
            ok(root, XCT, &edit, None);
            assert!(root.join("part2").exists());
            let mut restore = vec!["-xOM"];
            restore.extend(baseline);
            restore.push("sparse");
            assert_eq!(ok(root, XCT, &restore, None).stdout, expected);
            if gnu_tar(root) {
                assert_eq!(ok(root, "tar", &restore, None).stdout, expected);
            }
            for name in baseline.iter().filter(|name| name.starts_with("part")) {
                if root.join(name).exists() {
                    fs::remove_file(root.join(name)).unwrap();
                }
            }
        }
    }
}

#[test]
fn rejected_archive_paths_and_links_do_not_create_parents() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for (member, link, typ) in [
        ("../outside", None, tar::EntryType::Regular),
        ("sub/link", Some("../../outside"), tar::EntryType::Symlink),
        ("sub/link", Some("../outside"), tar::EntryType::Link),
    ] {
        let mut bytes = Vec::new();
        let mut builder = tar::Builder::new(&mut bytes);
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..member.len()].copy_from_slice(member.as_bytes());
        header.set_size(0);
        header.set_mode(0o644);
        header.set_entry_type(typ);
        if let Some(link) = link {
            header.set_link_name_literal(link).unwrap();
        }
        header.set_cksum();
        builder.append(&header, std::io::empty()).unwrap();
        builder.finish().unwrap();
        drop(builder);
        let result = cmd(root, XC, &["extract", "-", "-C", "dest"], Some(&bytes));
        assert!(!result.status.success());
        assert!(!root.join("outside").exists());
        assert!(!root.join("dest/sub").exists());
    }
}

#[test]
fn gnu_tar_external_compression_streams() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) || !present("gzip") {
        eprintln!("skipping GNU tar external compression differential test");
        return;
    }
    fs::write(root.join("payload"), b"external archive compression").unwrap();
    for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
        let streamed = ok(
            root,
            writer,
            &["-cf", "-", "-I", "gzip -1", "payload"],
            None,
        );
        assert!(streamed.stdout.starts_with(&[0x1f, 0x8b]));
        let restored = ok(
            root,
            reader,
            &["-xOf", "-", "--use-compress-program=gzip", "payload"],
            Some(&streamed.stdout),
        );
        assert_eq!(restored.stdout, b"external archive compression");
        ok(
            root,
            writer,
            &["-cf", "extensionless", "-I", "gzip -1", "payload"],
            None,
        );
        assert_eq!(
            ok(root, reader, &["-tf", "extensionless"], None).stdout,
            b"payload\n"
        );
    }

    use std::os::unix::fs::PermissionsExt;
    let helper = root.join("filter with spaces");
    fs::write(
        &helper,
        br#"#!/bin/sh
[ "$1" = "one argument" ] || exit 23
shift
[ "$#" -eq 0 ] || [ "$1" = "-d" ] || exit 24
cat
"#,
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    let command = format!("'{}' 'one argument'", helper.display());
    for exe in ["tar", XCT] {
        let archive = ok(root, exe, &["cIf", &command, "-", "payload"], None);
        assert_eq!(
            ok(
                root,
                exe,
                &["-t", "-I", &command, "-f", "-"],
                Some(&archive.stdout)
            )
            .stdout,
            b"payload\n"
        );
    }
    let shell_pipeline = ok(
        root,
        XCT,
        &["-cf", "-", "-I", "cat | gzip -1", "payload"],
        None,
    );
    assert_eq!(
        ok(root, "tar", &["-tzf", "-"], Some(&shell_pipeline.stdout)).stdout,
        b"payload\n"
    );
    let command = "sh -c 'cat >/dev/null; exit 9'";
    for exe in ["tar", XCT] {
        let rejected = cmd(root, exe, &["-cf", "-", "-I", command, "payload"], None);
        assert_eq!(rejected.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("Child returned status 9"));
        let rejected = cmd(
            root,
            exe,
            &["-tf", "-", "-I", command],
            Some(&shell_pipeline.stdout),
        );
        assert_eq!(rejected.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("Child returned status 9"));
    }
    if present("bsdtar") {
        ok(
            root,
            "bsdtar",
            &["-cZf", "lzw-without-extension", "payload"],
            None,
        );
        let reference = ok(root, "tar", &["-tf", "lzw-without-extension"], None);
        assert_eq!(
            ok(root, XCT, &["-tf", "lzw-without-extension"], None).stdout,
            reference.stdout
        );
        let lzw = fs::read(root.join("lzw-without-extension")).unwrap();
        let output = cmd(root, XCT, &["-tf", "-"], Some(&lzw));
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("Use -Z option"));
    } else {
        eprintln!("skipping LZW autodetection fixture (bsdtar not installed)");
    }
}

#[test]
fn gnu_tar_legacy_codecs_interoperate() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar legacy codec interoperability");
        return;
    }
    let payload = b"external archive compression";
    fs::write(root.join("payload"), payload).unwrap();
    for (helper, flag) in [
        ("compress", "-Z"),
        ("lzip", "--lzip"),
        ("lzma", "--lzma"),
        ("lzop", "--lzop"),
    ] {
        if !present(helper) {
            eprintln!("skipping {helper} tar interoperability ({helper} not installed)");
            continue;
        }
        if helper == "lzma" && present("xz") {
            // Some GNU tar packages configure xz rather than lzma for this
            // option. Exercise both wire formats regardless of the host tar.
            let tar = ok(root, "tar", &["-cf", "-", "payload"], None);
            for format in ["--format=lzma", "--format=xz"] {
                let bytes = ok(root, "xz", &[format, "-c"], Some(&tar.stdout)).stdout;
                assert_eq!(
                    ok(root, XCT, &[flag, "-xOf", "-", "payload"], Some(&bytes)).stdout,
                    payload
                );
            }
        }
        for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
            let bytes = ok(root, writer, &[flag, "-cf", "-", "payload"], None);
            assert_eq!(
                ok(root, reader, &[flag, "-tf", "-"], Some(&bytes.stdout)).stdout,
                b"payload\n"
            );
            assert_eq!(
                ok(
                    root,
                    reader,
                    &[flag, "-xOf", "-", "payload"],
                    Some(&bytes.stdout)
                )
                .stdout,
                payload
            );
            fs::write(root.join("legacy"), bytes.stdout).unwrap();
            assert_eq!(
                ok(root, reader, &["-xOf", "legacy", "payload"], None).stdout,
                payload
            );
        }
    }
}

#[test]
fn gnu_tar_to_command_member_streams() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar command extraction differential test");
        return;
    }
    fs::create_dir(root.join("d")).unwrap();
    fs::write(root.join("d/one"), b"one\0").unwrap();
    fs::write(root.join("d/two"), b"two").unwrap();
    ok(
        root,
        "tar",
        &["--format=posix", "-cf", "archive", "d/one", "d/two"],
        None,
    );
    let receiver = r#"--to-command=printf '%s:%s:%s:%s:%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_FILENAME" "$TAR_REALNAME" "$TAR_FILETYPE" "$TAR_SIZE" "$TAR_FORMAT" "$TAR_BLOCKING_FACTOR"; cat"#;
    let args = ["-xf", "archive", "--strip-components=1", receiver];
    let expected = ok(root, "tar", &args, None).stdout;
    assert_eq!(ok(root, XCT, &args, None).stdout, expected);
    for exe in ["tar", XCT] {
        let override_stdout = ok(
            root,
            exe,
            &["-xOf", "archive", "--to-command=echo unused", "d/one"],
            None,
        );
        assert_eq!(override_stdout.stdout, b"one\0");
        let handler = "--to-command=cat >/dev/null; exit 9";
        for flags in [
            vec![],
            vec!["--ignore-command-error"],
            vec!["--ignore-command-error", "--no-ignore-command-error"],
        ] {
            let args = ["-xf", "archive", handler]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            let output = cmd(root, exe, &args, None);
            let expected = if flags.len() == 1 { 0 } else { 2 };
            assert_eq!(output.status.code(), Some(expected));
            if expected != 0 {
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr)
                        .matches("Child returned status 9")
                        .count(),
                    2
                );
            }
        }
    }
}

#[test]
fn gnu_tar_block_numbers_match_for_create_read_append_and_verify() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar block-number differential test");
        return;
    }
    fs::write(root.join("first"), vec![30; 700]).unwrap();
    fs::write(root.join("second"), b"last payload").unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    let long = "A".repeat(125);
    let long_sym = "B".repeat(130);
    fs::write(root.join(&long), b"long filename").unwrap();
    symlink(&long, root.join(&long_sym)).unwrap();
    fs::hard_link(root.join(&long), root.join("hard")).unwrap();
    for format in ["gnu", "posix"] {
        let create = [
            "-cRv", "-b4", "-f", "base.tar", "--format", format, "-V", "Labeled", "first",
            "second", "empty", &long, &long_sym, "hard",
        ];
        same_tar_result(root, &create);
        for opts in [
            &["-tR", "-b4", "-f", "base.tar"][..],
            &["-tvR", "-b4", "-f", "base.tar", "second"],
            &["-tR", "-b4", "-f", "base.tar", "--occurrence", &long_sym],
            &["-tRi", "-b4", "-f", "base.tar", "empty"],
            &["-xOvR", "-b4", "-f", "base.tar", "first", &long],
            &["-dRv", "-b4", "-f", "base.tar", "second"],
            &["--test-label", "-R", "-f", "base.tar"][..],
            &["-tvR", "-b4", "-f", "base.tar", "-V", "Labeled", "missing"][..],
        ] {
            same_tar_result(root, opts);
        }
        let appendix = ["-rRv", "-b4", "-f", "append.tar", "second"];
        for (exe, suffix) in [("tar", "expected"), (XCT, "actual")] {
            fs::copy(root.join("base.tar"), root.join("append.tar")).unwrap();
            let result = ok(root, exe, &appendix, None);
            fs::write(root.join(suffix), result.stdout).unwrap();
        }
        assert_eq!(
            fs::read(root.join("actual")).unwrap(),
            fs::read(root.join("expected")).unwrap(),
        );
        same_tar_result(
            root,
            &[
                "-cRvW",
                "-b4",
                "-f",
                "verify.tar",
                "--format",
                format,
                "-V",
                "Labeled",
                "first",
                "empty",
            ],
        );
    }
    let reference = ok(root, "tar", &["-cvRf", "-", "first"], None);
    let actual = ok(root, XCT, &["-cvRf", "-", "first"], None);
    assert_eq!(actual.stderr, reference.stderr);
    assert_eq!(
        ok(root, "tar", &["-xOf", "-"], Some(&actual.stdout)).stdout,
        vec![30; 700]
    );
}

#[test]
fn gnu_tar_block_number_reports_header_recovery_and_end_markers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar numbered recovery differential test");
        return;
    }
    fs::write(root.join("one"), b"file payload").unwrap();
    fs::write(root.join("two"), b"").unwrap();
    ok(root, "tar", &["-cf", "regular.tar", "one", "two"], None);
    let bytes = fs::read(root.join("regular.tar")).unwrap();
    for damaged in [0, 1024] {
        let mut corrupt = bytes.clone();
        corrupt[damaged] ^= b'!';
        fs::write(root.join("damaged.tar"), corrupt).unwrap();
        same_tar_result(root, &["-tR", "-f", "damaged.tar"]);
        same_tar_result(root, &["-tRi", "-f", "damaged.tar"]);
    }
    let mut lone = bytes[..4 * 512].to_vec();
    lone.extend_from_slice(&bytes[1024..1536]);
    lone.resize(lone.len() + 1024, 0);
    fs::write(root.join("lone.tar"), lone).unwrap();
    same_tar_result(root, &["-tR", "-f", "lone.tar"]);
    same_tar_result(root, &["-tRi", "-f", "lone.tar"]);
    fs::write(root.join("bare.tar"), &bytes[..1536]).unwrap();
    same_tar_result(root, &["-tR", "-f", "bare.tar"]);
    assert_eq!(
        ok(root, XCT, &["-tR", "-f", "bare.tar"], None).stdout,
        b"block 0: one\nblock 2: two\nblock 3: ** End of File **\n"
    );
}

#[test]
fn gnu_tar_block_numbers_include_named_volume_prefixes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar numbered volume differential test");
        return;
    }
    fs::write(root.join("big"), vec![25; 10_800]).unwrap();
    fs::write(root.join("last"), b"").unwrap();
    for format in ["gnu", "posix"] {
        let paths = (1..=11)
            .map(|i| format!("{format}-{i}.tar"))
            .collect::<Vec<_>>();
        let mut tape = vec!["-b8"];
        tape.extend(paths.iter().flat_map(|file| ["-f", file.as_str()]));
        let mut write = vec!["-c", "-L4", "-V", "Numbered", "--format", format];
        write.extend_from_slice(&tape);
        write.extend(["big", "last"]);
        ok(root, "tar", &write, None);
        let mut list = vec!["-tMR"];
        list.extend_from_slice(&tape);
        same_tar_result(root, &list);
        let mut last = vec!["-xOvMR", "-n"];
        last.extend_from_slice(&tape);
        last.push("last");
        same_tar_result(root, &last);
        list.push("--index-file=volume-listing");
        let expected = ok(root, "tar", &list, None);
        let expected_listing = fs::read(root.join("volume-listing")).unwrap();
        let indexed = ok(root, XCT, &list, None);
        assert!(expected.stdout.is_empty() && indexed.stdout.is_empty());
        assert_eq!(
            fs::read(root.join("volume-listing")).unwrap(),
            expected_listing
        );
    }
}

#[test]
fn gnu_tar_seek_skips_checkpoints_but_counts_skipped_records_in_totals() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar record seek differential test");
        return;
    }
    fs::write(root.join("large"), vec![b'z'; 245_760]).unwrap();
    fs::write(root.join("end"), b"the last one").unwrap();
    ok(root, "tar", &["-cf", "a", "-b4", "large", "end"], None);
    ok(root, "tar", &["-czf", "a.gz", "-b4", "large", "end"], None);
    let plain = fs::read(root.join("a")).unwrap();
    let check = |exe: &str, archive, seek, data| {
        ok(
            root,
            exe,
            &[
                "-tRf",
                archive,
                "-b4",
                seek,
                "--checkpoint=20",
                "--checkpoint-action=echo=check%u",
                "--totals",
                "end",
            ],
            data,
        )
    };
    for (archive, input) in [("a", None), ("a.gz", None), ("-", Some(plain.as_slice()))] {
        for flag in ["-n", "--no-seek"] {
            let gnu = check("tar", archive, flag, input);
            let ours = check(XCT, archive, flag, input);
            assert_eq!(ours.stdout, gnu.stdout, "{archive} {flag}");
            let summarize = |output: &Output| {
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .map(|line| line.replace("tar: ", "xct: "))
                    .map(|line| {
                        if line.starts_with("Total bytes read: ") {
                            line.split(" (").next().unwrap().to_owned()
                        } else {
                            line
                        }
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(summarize(&gnu), summarize(&ours), "{archive} {flag}");
            assert_eq!(
                summarize(&ours).iter().any(|line| line == "xct: check20"),
                archive != "a" || flag == "--no-seek",
            );
        }
    }
    for flags in [["-n", "--no-seek"], ["--no-seek", "-n"]] {
        same_tar_result(
            root,
            &[
                "-tRf",
                "a",
                "-b4",
                flags[0],
                flags[1],
                "--checkpoint=20",
                "--checkpoint-action=echo=check%u",
                "end",
            ],
        );
    }
}

#[test]
fn gnu_tar_record_sizes_and_blocking_factors_match_padding() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let data: Vec<u8> = (0..=255).cycle().take(2749).collect();
    fs::write(root.join("member"), &data).unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    let minimum = 512 + data.len().next_multiple_of(512) + 1024;
    for (opts, bytes) in [
        (&["--record-size=1b"][..], 512),
        (&["--record-size=b"], 512),
        (&["--record-size=2K"], 2048),
        (&["--record-size=2k"], 2048),
        (&["--record-size=2B"], 2048),
        (&["--record-size=1024w"], 2048),
        (&["--record-size=2048c"], 2048),
        (&["--record-size", " +2k"], 2048),
        (&["--record-size=1m"], 1024 * 1024),
        (&["--blocking-factor=+3"], 1536),
        (&["-b", " 3"], 1536),
        (&["-b5", "--record-size=2b"], 1024),
        (&["--record-size=2k", "-b5"], 2560),
        (&["--record-size=0", "-b2"], 1024),
    ] {
        for writer in ["tar", XCT] {
            let args: Vec<_> = ["-cf", "-"]
                .into_iter()
                .chain(opts.iter().copied())
                .chain(["member"])
                .collect();
            let archive = ok(root, writer, &args, None).stdout;
            assert_eq!(
                archive.len(),
                minimum.next_multiple_of(bytes),
                "{writer} {opts:?}"
            );
            assert!(archive[minimum - 1024..].iter().all(|byte| *byte == 0));
            for reader in ["tar", XCT] {
                let args: Vec<_> = ["-xOBf", "-"]
                    .into_iter()
                    .chain(opts.iter().copied())
                    .collect();
                assert_eq!(ok(root, reader, &args, Some(&archive)).stdout, data);
            }
        }
    }
    for writer in ["tar", XCT] {
        let archive = ok(root, writer, &["cbf", "3", "-", "member"], None).stdout;
        assert_eq!(archive.len(), minimum.next_multiple_of(1536));
        assert_eq!(
            ok(root, writer, &["-cf", "-", "-b1", "-T", "empty"], None).stdout,
            [0; 1024]
        );
    }
    for option in [
        "--record-size=513",
        "--record-size=1c",
        "--record-size=2KiB",
        "--record-size=2kB",
        "--record-size=-1",
        "--record-size=18446744073709551616",
        "--record-size=1k ",
        "--record-size=0",
        "--blocking-factor=0",
        "--blocking-factor=-1",
        "--blocking-factor=2K",
        "--blocking-factor=2147483648",
        "--blocking-factor=٣",
        "--tape-length=2KiB",
    ] {
        same_tar_result(root, &["-cf", "-", option, "member"]);
    }
    same_tar_result(root, &["-cf", "-", "--record-size=0"]);
    for option in [
        "--record-size=1P",
        "--record-size=2G",
        "--blocking-factor=2147483647",
    ] {
        // GNU accepts the syntax. --show-defaults exits without
        // trying to allocate a buffer of the requested size.
        for exe in ["tar", XCT] {
            ok(root, exe, &[option, "--show-defaults"], None);
        }
    }
    let transport_input = vec![0x72u8; 8400];
    fs::write(root.join("roll"), &transport_input).unwrap();
    let paths = ["-f", "one", "-f", "two", "-f", "three", "-f", "four"];
    for writer in ["tar", XCT] {
        let create: Vec<_> = ["-c", "--record-size=2k", "--tape-length=+12b"]
            .into_iter()
            .chain(paths)
            .chain(["roll"])
            .collect();
        ok(root, writer, &create, None);
        assert_eq!(fs::metadata(root.join("one")).unwrap().len(), 6144);
        let read: Vec<_> = ["-xOM", "--record-size=2k"]
            .into_iter()
            .chain(paths)
            .collect();
        for reader in ["tar", XCT] {
            assert_eq!(ok(root, reader, &read, None).stdout, transport_input);
        }
    }
}

#[test]
fn gnu_tar_record_framing_preserves_physical_short_reads_and_reblocking() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) || !present("python3") {
        return;
    }
    let payload = vec![b'a'; 2111];
    fs::write(root.join("a"), &payload).unwrap();
    fs::write(root.join("b"), b"last").unwrap();
    ok(root, "tar", &["-cf", "seed", "-b2", "a", "b"], None);
    fs::write(
        root.join("transport"),
        br#"#!/usr/bin/env python3
import sys
source = sys.stdin.buffer
reply = sys.stdout.buffer
mode = sys.argv[-1]
counts = iter({
    "aligned": [117, 907, 512, 512],
    "unaligned": [117, 907, 513, 511],
    "multi": [1024, 513, 511],
}[mode])
def answer(count, data=b""):
    reply.write(b"A%d\n" % count + data)
    reply.flush()
with open("requests", "w", buffering=1) as log:
    while line := source.readline():
        if line.startswith(b"O"):
            source.readline()
            image = open("seed", "rb")
            answer(0)
        elif line.startswith(b"R"):
            count = int(line[1:])
            log.write(str(count) + "\n")
            data = image.read(min(count, next(counts, count)))
            answer(len(data), data)
        elif line == b"C\n":
            answer(0)
            break
        else:
            sys.exit(99)
"#,
    )
    .unwrap();
    fs::set_permissions(root.join("transport"), fs::Permissions::from_mode(0o700)).unwrap();
    for (mode, reblock, status, total) in [
        ("aligned", false, 0, 4096),
        ("aligned", true, 0, 5120),
        ("unaligned", false, 2, 0),
        ("unaligned", true, 0, 5120),
        ("multi", false, 2, 0),
        ("multi", true, 0, 5120),
    ] {
        let mut args = vec![
            "--rsh-command=./transport",
            "--rmt-command",
            mode,
            "-xOf",
            "localhost:seed",
            "--record-size=2b",
            "--totals",
        ];
        if reblock {
            args.push("-B");
        }
        if mode == "multi" {
            args.push("-M");
        }
        let want = cmd(root, "tar", &args, None);
        let expected_wire = fs::read(root.join("requests")).unwrap();
        let got = cmd(root, XCT, &args, None);
        assert_eq!(got.status.code(), Some(status), "{mode} {reblock}: {got:?}");
        assert_eq!(got.stdout, want.stdout, "{mode} {reblock}");
        assert_eq!(
            fs::read(root.join("requests")).unwrap(),
            expected_wire,
            "{mode} {reblock}",
        );
        assert_eq!(
            checkpoint_totals_without_rates(&got.stderr),
            checkpoint_totals_without_rates(&want.stderr),
            "{mode} {reblock}",
        );
        if status == 0 {
            assert_eq!(got.stdout, [payload.as_slice(), b"last"].concat());
            assert_eq!(
                checkpoint_totals_without_rates(&got.stderr),
                format!("Total bytes read: {total}")
            );
        } else {
            assert_eq!(got.stdout, &payload[..512]);
            assert!(String::from_utf8_lossy(&got.stderr).contains("Unaligned block (513 bytes)"));
        }
    }
}

#[test]
fn gnu_tar_record_checkpoint_actions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar checkpoint differential test");
        return;
    }
    fs::write(root.join("payload"), b"small entry").unwrap();
    let create = [
        "-cf",
        "-",
        "-b2",
        "--checkpoint=1",
        "--checkpoint-action=dot",
        "--checkpoint-action=echo=%s:%u:%%:%q",
        "payload",
    ];
    let original = ok(root, "tar", &create, None);
    let authored = ok(root, XCT, &create, None);
    let expected_status = String::from_utf8_lossy(&original.stderr).replace("tar: ", "xct: ");
    assert_eq!(authored.stderr, expected_status.as_bytes());
    assert_eq!(authored.stdout.len(), original.stdout.len());
    assert_eq!(
        ok(root, "tar", &["-tf", "-"], Some(&authored.stdout)).stdout,
        b"payload\n"
    );
    let check = r#"--checkpoint-action=exec=printf '%s:%s:%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_CHECKPOINT" "$TAR_SUBCOMMAND" "$TAR_FORMAT" "$TAR_BLOCKING_FACTOR""#;
    let list = [
        "-tf",
        "-",
        "-b2",
        "--checkpoint=1",
        "--checkpoint-action=dot",
        check,
    ];
    let expected = ok(root, "tar", &list, Some(&original.stdout));
    let actual = ok(root, XCT, &list, Some(&original.stdout));
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
    for (exe, expected_prefix) in [("tar", "Total bytes read: "), (XCT, "Total bytes read: ")] {
        let recorded = ok(
            root,
            exe,
            &["-tf", "-", "-b2", "--totals"],
            Some(&original.stdout),
        );
        let prefix = format!("{expected_prefix}{}", original.stdout.len());
        assert!(String::from_utf8_lossy(&recorded.stderr).starts_with(&prefix));
    }
    let plain = ["-tf", "-", "-b2", "--checkpoint=1"];
    let bytes = ok(root, XCT, &plain, Some(&original.stdout));
    assert_eq!(
        bytes.stderr,
        b"xct: Read checkpoint 1\nxct: Read checkpoint 2\n"
    );
}

fn checkpoint_totals_without_rates(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(|line| {
            let line = line
                .strip_prefix("tar: ")
                .or_else(|| line.strip_prefix("xct: "))
                .unwrap_or(line);
            let mut rest = line;
            let mut normalized = String::new();
            while let Some((head, tail)) = rest.split_once(" (") {
                let Some((details, suffix)) = tail.split_once(')') else {
                    break;
                };
                normalized.push_str(head);
                if !details.ends_with("/s") {
                    normalized.push_str(" (");
                    normalized.push_str(details);
                    normalized.push(')');
                }
                rest = suffix;
            }
            normalized.push_str(rest);
            normalized
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn gnu_tar_checkpoints_continue_across_archive_mutation_and_verify() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar mutation checkpoints");
        return;
    }
    for (name, bytes) in [
        ("a", b"small".as_slice()),
        ("b", &[b'x'; 512 * 9]),
        ("c", b"new".as_slice()),
    ] {
        fs::write(root.join(name), bytes).unwrap();
        xc_core::times::set_file_mtime(root.join(name), filetime::FileTime::from_unix_time(100, 0))
            .unwrap();
    }
    ok(root, "tar", &["-cf", "seed", "-b4", "a", "b"], None);
    ok(
        root,
        "tar",
        &["-cf", "ustar", "-b4", "--format=ustar", "a", "b"],
        None,
    );
    ok(root, "tar", &["-cf", "side-a", "-b4", "c"], None);
    ok(root, "tar", &["-cf", "side-b", "-b4", "a"], None);
    let exec = r#"--checkpoint-action=exec=printf '%s:%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_SUBCOMMAND" "$TAR_FORMAT" "$TAR_CHECKPOINT""#;
    let flags = [
        "--checkpoint=1",
        "--checkpoint-action=echo=%s %u %T",
        "--checkpoint-action=dot",
        "--index-file=records.log",
        exec,
        "--totals",
        "-b4",
        "-f",
        "work.tar",
    ];
    let exercise = |command, seed: Option<&str>, args: &[&str]| {
        match seed {
            Some(seed) => {
                fs::copy(root.join(seed), root.join("work.tar")).unwrap();
            }
            None => {
                let _ = fs::remove_file(root.join("work.tar"));
            }
        }
        let args = [&flags[..], args].concat();
        let output = ok(root, command, &args, None);
        let listing = ok(root, "tar", &["-tivf", "work.tar"], None).stdout;
        let payload = ok(root, "tar", &["-xiOf", "work.tar"], None).stdout;
        (
            output.stdout,
            checkpoint_totals_without_rates(&output.stderr),
            fs::read(root.join("records.log")).unwrap(),
            fs::read(root.join("work.tar")).unwrap(),
            listing,
            payload,
        )
    };
    for (seed, args) in [
        (Some("seed"), &["-r", "c"][..]),
        (Some("seed"), &["-r", "c", "--no-seek"][..]),
        (Some("seed"), &["-r", "c", "-b1", "--checkpoint=2"][..]),
        (Some("seed"), &["-r"][..]),
        (Some("seed"), &["-rW", "c"][..]),
        (Some("seed"), &["-u", "a", "b"][..]),
        (Some("seed"), &["-u", "c"][..]),
        (Some("seed"), &["-A", "side-a", "side-b"][..]),
        (Some("ustar"), &["-r", "c"][..]),
        (None, &["-r", "c"][..]),
        (None, &["-cW", "b", "c"][..]),
    ] {
        let want = exercise("tar", seed, args);
        let got = exercise(XCT, seed, args);
        assert_eq!(got.0, want.0, "{seed:?} {args:?}");
        assert_eq!(got.1, want.1, "{seed:?} {args:?}");
        assert_eq!(got.2, want.2, "{seed:?} {args:?}");
        assert_eq!(got.3.len(), want.3.len(), "{seed:?} {args:?}");
        assert_eq!(got.4, want.4, "{seed:?} {args:?}");
        assert_eq!(got.5, want.5, "{seed:?} {args:?}");
        if args[0] == "-A" || args.len() == 1 || args == ["-u", "a", "b"] {
            assert!(
                got.3 == want.3,
                "archive bytes differ for {seed:?} {args:?}"
            );
        }
    }
    let reference = exercise(XCT, Some("seed"), &["-A", "side-a", "side-b"]);
    assert_eq!(
        ok(root, "tar", &["-tif", "work.tar"], None).stdout,
        b"a\nb\nc\na\n"
    );
    assert!(
        reference.1.ends_with("Total bytes written: 6144"),
        "{reference:?}"
    );
}

#[test]
fn gnu_tar_deletion_reports_read_write_and_deleted_records() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar deletion checkpoint comparison");
        return;
    }
    fs::write(root.join("a"), b"little").unwrap();
    fs::write(root.join("b"), [0; 512 * 9]).unwrap();
    fs::write(root.join("c"), b"last").unwrap();
    ok(root, "tar", &["-cf", "seed", "-b4", "a", "b", "c"], None);
    let original = fs::read(root.join("seed")).unwrap();
    let action = r#"--checkpoint-action=exec=printf '%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_SUBCOMMAND" "$TAR_CHECKPOINT" >> hook.log"#;
    let run = |exe, path, initial: &[u8], options: &[&str]| {
        fs::write(root.join("hook.log"), []).unwrap();
        let mut args = vec![
            "--delete",
            "-f",
            path,
            "-b4",
            "--totals",
            "--checkpoint=1",
            "--checkpoint-action=echo=%s %u %T",
            "--checkpoint-action=dot",
            "--index-file=records.log",
            action,
        ];
        args.extend(options);
        let pipe = path == "-";
        if !pipe {
            fs::write(root.join(path), initial).unwrap();
        }
        let output = cmd(root, exe, &args, pipe.then_some(initial));
        let archive = if pipe {
            output.stdout.clone()
        } else {
            assert!(output.stdout.is_empty(), "{output:?}");
            fs::read(root.join(path)).unwrap()
        };
        (
            output.status.code(),
            checkpoint_totals_without_rates(&output.stderr),
            archive,
            fs::read(root.join("hook.log")).unwrap(),
            fs::read(root.join("records.log")).unwrap(),
        )
    };
    for path in ["work", "-"] {
        for options in [
            &["a"][..],
            &["b"][..],
            &["c"][..],
            &["absent"][..],
            &[],
            &["--no-seek", "absent"][..],
            &["-b1", "b"][..],
            &["--checkpoint-action=echo=%{r}T", "c"][..],
            &["--checkpoint-action=totals", "b"][..],
            &["--ignore-zeros", "b"][..],
        ] {
            let want = run("tar", path, &original, options);
            let got = run(XCT, path, &original, options);
            assert_eq!(got.0, want.0, "{path:?} {options:?}");
            assert_eq!(got.1, want.1, "{path:?} {options:?}");
            assert!(got.2 == want.2, "source bytes differ {path:?} {options:?}");
            assert_eq!(got.3, want.3, "{path:?} {options:?}");
            assert_eq!(got.4, want.4, "{path:?} {options:?}");
        }
        let want = run("tar", path, &[], &["absent"]);
        let got = run(XCT, path, &[], &["absent"]);
        assert_eq!(got, want);
    }
    ok(root, "tar", &["-cf", "short", "-b1", "a"], None);
    let short = fs::read(root.join("short")).unwrap();
    assert_eq!(
        run(XCT, "work", &short, &["-b9", "a"]),
        run("tar", "work", &short, &["-b9", "a"]),
    );
    let concatenated = [&original[..], &original[..]].concat();
    let through_zeros = ["--ignore-zeros", "b"];
    assert_eq!(
        run(XCT, "work", &concatenated, &through_zeros),
        run("tar", "work", &concatenated, &through_zeros),
    );
    let rejected = run(XCT, "work", &concatenated, &["b"]);
    assert_eq!(rejected.0, Some(2));
    assert!(rejected.1.contains("unexpected data after end of archive"));
    assert_eq!(rejected.2, concatenated);
    let long = "name".repeat(30);
    fs::write(root.join(&long), b"long-name member").unwrap();
    for format in ["gnu", "pax"] {
        ok(
            root,
            "tar",
            &[
                "-cf", "extended", "-b4", "--format", format, "a", &long, "c",
            ],
            None,
        );
        let extended = fs::read(root.join("extended")).unwrap();
        for path in ["work", "-"] {
            let want = run("tar", path, &extended, &["c"]);
            let got = run(XCT, path, &extended, &["c"]);
            assert_eq!(got.0, want.0, "{format} {path}");
            assert_eq!(got.1, want.1, "{format} {path}");
            assert!(got.2 == want.2, "{format} {path} archive differed");
            assert_eq!(got.3, want.3, "{format} {path}");
            assert_eq!(got.4, want.4, "{format} {path}");
        }
    }
    let fixture = fs::read(root.join("seed")).unwrap();
    fs::write(root.join("work"), &fixture).unwrap();
    let inode = fs::metadata(root.join("work")).unwrap().ino();
    let no_match = cmd(
        root,
        XCT,
        &["--delete", "-f", "work", "--totals", "absent"],
        None,
    );
    assert_eq!(no_match.status.code(), Some(2));
    assert_eq!(fs::metadata(root.join("work")).unwrap().ino(), inode);
    assert_eq!(fs::read(root.join("work")).unwrap(), fixture);

    // GNU tar 1.35 may retain the old in-record cursor when it rewinds after
    // deletion. Our read-back reports both retained members from the start.
    let verified = ok(
        root,
        XCT,
        &[
            "--delete",
            "-Wvf",
            "work",
            "-b4",
            "--checkpoint=1",
            "--totals",
            "a",
        ],
        None,
    );
    assert_eq!(verified.stdout, b"Verify b\nVerify c\n");
    assert!(checkpoint_totals_without_rates(&verified.stderr).contains(
        "Read checkpoint 12\nTotal bytes read: 16384\nTotal bytes written: 8192\nTotal bytes deleted: 8192"
    ));

    let missing = [
        "--delete",
        "-Wf",
        "missing.tar",
        "-b4",
        "--checkpoint=1",
        "--totals",
        "absent",
    ];
    let want = cmd(root, "tar", &missing, None);
    assert_eq!(fs::metadata(root.join("missing.tar")).unwrap().len(), 0);
    fs::remove_file(root.join("missing.tar")).unwrap();
    let got = cmd(root, XCT, &missing, None);
    assert_eq!(got.status.code(), want.status.code());
    assert_eq!(
        checkpoint_totals_without_rates(&got.stderr),
        checkpoint_totals_without_rates(&want.stderr)
    );
    assert_eq!(fs::metadata(root.join("missing.tar")).unwrap().len(), 0);
}

#[test]
fn checkpoint_wait_and_signal_totals_are_independent() {
    use std::io::BufRead;
    use std::time::Duration;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("payload"), b"tiny").unwrap();
    let mut child = Command::new(XCT)
        .current_dir(root)
        .env_remove("TAR_OPTIONS")
        .args([
            "-cf",
            "archive",
            "--checkpoint=1",
            "--checkpoint-action=echo=ready",
            "--checkpoint-action=wait=USR1",
            "--totals=SIGUSR2",
            "payload",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pipe = child.stderr.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let read = std::thread::spawn(move || {
        for line in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let message = receiver.recv_timeout(Duration::from_secs(5));
    if !message.is_ok_and(|message| message == "xct: ready") {
        let _ = child.kill();
        let _ = child.wait();
        read.join().unwrap();
        panic!("xct did not enter the checkpoint");
    }
    // SAFETY: The PID belongs to the observed, blocked child above.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGUSR2) },
        0
    );
    let totals = receiver.recv_timeout(Duration::from_secs(5));
    if !totals.is_ok_and(|line| line.starts_with("Total bytes written: 0 (0B,")) {
        let _ = child.kill();
        let _ = child.wait();
        read.join().unwrap();
        panic!("signal-triggered totals did not arrive while the record was blocked");
    }
    // SAFETY: The same child is still blocked on the wait action.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGUSR1) },
        0
    );
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("checkpoint child did not resume after the signal");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    read.join().unwrap();
}

#[test]
fn gnu_tar_listed_incremental_backups_share_snapshots_and_restore_renames() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar incremental backup cross-check");
        return;
    }
    fs::create_dir_all(root.join("src/sub/inner")).unwrap();
    fs::create_dir(root.join("src/empty")).unwrap();
    for (name, value) in [
        ("gone", "remove"),
        ("keep", "unchanged"),
        ("ignored", "exclude"),
        ("sub/inner/leaf", "move with the directory"),
    ] {
        fs::write(root.join("src").join(name), value).unwrap();
    }
    ok(
        root,
        "tar",
        &[
            "--exclude=ignored",
            "-c",
            "-g",
            "state",
            "-f",
            "base.tar",
            "src",
        ],
        None,
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::remove_file(root.join("src/gone")).unwrap();
    fs::rename(root.join("src/sub"), root.join("src/moved")).unwrap();
    fs::write(root.join("src/new"), "new data").unwrap();
    ok(
        root,
        XCT,
        &[
            "--exclude=ignored",
            "-c",
            "-g",
            "state",
            "-f",
            "delta.tar",
            "src",
        ],
        None,
    );
    let args = ["-Gtvvf", "delta.tar"];
    let listing = ok(root, XCT, &args, None).stdout;
    assert_eq!(listing, ok(root, "tar", &args, None).stdout);
    let listing = String::from_utf8(listing).unwrap();
    assert!(listing.contains("N ignored\nN keep\nD moved\nY new\n"));
    assert!(listing.contains("R src/sub\nT src/moved\n"));
    assert!(listing.contains("N leaf\n"));
    assert!(!listing.contains("src/moved/inner/leaf"));
    assert!(!listing.contains("src/gone"));

    for (dest, program) in [("xct-out", XCT), ("gnu-out", "tar")] {
        let dest = root.join(dest);
        fs::create_dir(&dest).unwrap();
        ok(&dest, program, &["-xGf", "../base.tar"], None);
        fs::write(dest.join("src/ignored"), "preserve locally").unwrap();
        fs::write(dest.join("unrelated"), "outside dump directory").unwrap();
        ok(
            &dest,
            program,
            &["-x", "-g", "no-snapshot-needed", "-f", "../delta.tar"],
            None,
        );
        assert!(!dest.join("no-snapshot-needed").exists());
        assert!(!dest.join("src/gone").exists());
        assert!(!dest.join("src/sub").exists());
        assert_eq!(fs::read(dest.join("src/new")).unwrap(), b"new data");
        assert_eq!(fs::read(dest.join("src/keep")).unwrap(), b"unchanged");
        assert_eq!(
            fs::read(dest.join("src/moved/inner/leaf")).unwrap(),
            b"move with the directory"
        );
        assert_eq!(
            fs::read(dest.join("src/ignored")).unwrap(),
            b"preserve locally"
        );
        assert!(dest.join("unrelated").exists());
    }

    // Plain extraction of the full backup treats dumpdirs as directories, not deletion lists.
    fs::create_dir_all(root.join("plain/src")).unwrap();
    fs::write(root.join("plain/src/extra"), "keep this").unwrap();
    ok(root, XCT, &["-xf", "base.tar", "-C", "plain"], None);
    assert!(root.join("plain/src/extra").exists());

    ok(
        root,
        "tar",
        &[
            "--exclude=ignored",
            "-c",
            "-g",
            "state",
            "-f",
            "next.tar",
            "src",
        ],
        None,
    );
    let next = ok(root, XCT, &["-tf", "next.tar"], None).stdout;
    assert_eq!(next, b"src/\nsrc/empty/\nsrc/moved/\nsrc/moved/inner/\n");
    ok(root, XCT, &["-df", "next.tar"], None);
    fs::write(root.join("src/empty/extra"), "local change").unwrap();
    let diff = cmd(root, XCT, &["-df", "next.tar"], None);
    let oracle = cmd(root, "tar", &["-df", "next.tar"], None);
    assert_eq!(diff.status.code(), Some(1));
    assert_eq!(diff.stdout, oracle.stdout);
}

#[test]
fn gnu_tar_incremental_pax_handles_directory_swaps_in_both_directions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar incremental PAX cross-check");
        return;
    }
    for (label, writer, reader) in [("rust", XCT, "tar"), ("gnu", "tar", XCT)] {
        let dir = root.join(label);
        fs::create_dir_all(dir.join("tree/a/deep")).unwrap();
        fs::create_dir_all(dir.join("tree/b")).unwrap();
        fs::create_dir_all(dir.join("tree/from/move")).unwrap();
        fs::create_dir(dir.join("tree/to")).unwrap();
        fs::write(dir.join("tree/a/deep/a"), "A").unwrap();
        fs::write(dir.join("tree/b/b"), "B").unwrap();
        fs::write(dir.join("tree/from/move/c"), "C").unwrap();
        let write = |archive| {
            ok(
                &dir,
                writer,
                &["-c", "--format=pax", "-g", "state", "-f", archive, "tree"],
                None,
            );
        };
        write("full.tar");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::rename(dir.join("tree/a"), dir.join("tree/temp")).unwrap();
        fs::rename(dir.join("tree/b"), dir.join("tree/a")).unwrap();
        fs::rename(dir.join("tree/temp"), dir.join("tree/b")).unwrap();
        fs::rename(dir.join("tree/from/move"), dir.join("tree/to/move")).unwrap();
        write("delta.tar");

        let args = ["-Gtvvf", "delta.tar"];
        let list = ok(&dir, reader, &args, None).stdout;
        assert_eq!(list, ok(&dir, writer, &args, None).stdout);
        let list = String::from_utf8(list).unwrap();
        assert!(list.contains("X tree\n"));
        assert!(list.contains("R tree/from/move\nT tree/to/move\n"));
        if writer == XCT {
            assert!(!list.contains("tree/b/deep/a"), "{label}: {list}");
            assert!(!list.contains("tree/to/move/c"), "{label}: {list}");
        }

        let dest = dir.join("out");
        fs::create_dir(&dest).unwrap();
        ok(&dest, reader, &["-xGf", "../full.tar"], None);
        ok(&dest, reader, &["-xGf", "../delta.tar"], None);
        assert!(!dest.join("tree/from/move").exists());
        assert!(!dest.join("tree/a/deep").exists());
        assert!(!dest.join("tree/b/b").exists());
        assert_eq!(fs::read(dest.join("tree/b/deep/a")).unwrap(), b"A");
        assert_eq!(fs::read(dest.join("tree/a/b")).unwrap(), b"B");
        assert_eq!(fs::read(dest.join("tree/to/move/c")).unwrap(), b"C");
    }
}

#[test]
fn gnu_tar_incremental_volumes_exchange_snapshots_and_restore_dumpdirs() {
    use std::io::{Seek, SeekFrom};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    // Each backup has both a long dumpdir and enough file data to rotate.
    // The GNU fixture deliberately splits the second dumpdir over media.
    for (format, limit) in [("gnu", "-L8"), ("pax", "-L12")] {
        for (order, base_writer, delta_writer) in
            [("ref-first", "tar", XCT), ("xct-first", XCT, "tar")]
        {
            let dir = root.join(format!("{format}-{order}"));
            fs::create_dir_all(dir.join("tree/old")).unwrap();
            let top_name = |i| format!("file-{i}-{}", "a".repeat(99));
            let child_name = |i| format!("long-file-{i}-{}", "b".repeat(112));
            for i in 0..38 {
                fs::write(dir.join("tree").join(top_name(i)), [i + 1; 300]).unwrap();
                fs::write(dir.join("tree/old").join(child_name(i)), [i; 300]).unwrap();
            }
            fs::write(dir.join("tree/changed"), [7; 4000]).unwrap();
            let mut sparse = fs::File::create(dir.join("tree/sparse")).unwrap();
            sparse.write_all(&[1; 2048]).unwrap();
            sparse.seek(SeekFrom::Start(65_536)).unwrap();
            sparse.write_all(&[2; 3072]).unwrap();
            sparse.set_len(262_144).unwrap();
            drop(sparse);
            let base = (0..48).map(|n| format!("base-{n}")).collect::<Vec<_>>();
            let delta = (0..48).map(|n| format!("delta-{n}")).collect::<Vec<_>>();
            let write = |writer, volumes: &[String]| {
                let mut args = vec![
                    "-cMS",
                    "-b4",
                    limit,
                    "-H",
                    format,
                    "-g",
                    "state",
                    "--hole-detection=raw",
                ];
                args.extend(volumes.iter().flat_map(|volume| ["-f", volume.as_str()]));
                args.push("tree");
                ok(&dir, writer, &args, None);
                assert!(dir.join(&volumes[1]).is_file());
                fs::read(dir.join("state")).unwrap()
            };
            let state_before = write(base_writer, &base);
            assert!(state_before.starts_with(b"GNU tar-"));
            if format == "gnu" {
                let volume = fs::read(dir.join(&base[1])).unwrap();
                assert_eq!(volume[156], b'M');
                let end = volume[..100].iter().position(|&byte| byte == 0).unwrap();
                let name = &volume[..end];
                if base_writer == XCT {
                    assert_eq!(name, b"tree/old/");
                } else {
                    assert!(matches!(name, b"tree/old" | b"tree/old/"), "{name:?}");
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            fs::rename(dir.join("tree/old"), dir.join("tree/moved")).unwrap();
            fs::remove_file(dir.join("tree").join(top_name(3))).unwrap();
            fs::write(dir.join("tree/changed"), [9; 9320]).unwrap();
            fs::write(dir.join("tree/added"), b"new file").unwrap();
            assert_ne!(write(delta_writer, &delta), state_before);

            let mut args = vec!["-tvvGM", "-b4"];
            args.extend(delta.iter().flat_map(|volume| ["-f", volume.as_str()]));
            let report = ok(&dir, XCT, &args, None);
            let report = String::from_utf8(report.stdout).unwrap();
            assert!(report.contains("R tree/old\nT tree/moved\n"), "{report}");
            assert!(
                !report.contains(&format!(" tree/moved/{}", child_name(0))),
                "{report}"
            );

            fs::create_dir(dir.join("out")).unwrap();
            for (volumes, author) in [(&base, base_writer), (&delta, delta_writer)] {
                // GNU tar can reject its own slash-less continuation. Use
                // the other implementation for each stage of the chain.
                let reader = if author == "tar" { XCT } else { "tar" };
                let mut args = vec!["-xM", "-g", "unused-state", "-b4", "-C", "out"];
                args.extend(volumes.iter().flat_map(|volume| ["-f", volume.as_str()]));
                ok(&dir, reader, &args, None);
            }
            let restored = dir.join("out/tree");
            assert!(!restored.join("old").exists());
            assert!(!restored.join(top_name(3)).exists());
            assert!(!dir.join("unused-state").exists());
            for i in 0..38 {
                if i != 3 {
                    assert_eq!(fs::read(restored.join(top_name(i))).unwrap(), [i + 1; 300]);
                }
                assert_eq!(
                    fs::read(restored.join("moved").join(child_name(i))).unwrap(),
                    [i; 300]
                );
            }
            assert_eq!(fs::read(restored.join("changed")).unwrap(), [9; 9320]);
            assert_eq!(fs::read(restored.join("added")).unwrap(), b"new file");
            assert_eq!(
                fs::read(restored.join("sparse")).unwrap(),
                fs::read(dir.join("tree/sparse")).unwrap()
            );
        }
    }
}

#[test]
fn xct_multi_volume_incremental_snapshot_survives_aborts_and_path_aliases() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/large"), b"initial").unwrap();
    ok(root, XCT, &["-cf", "seed", "-g", "state", "src"], None);
    let state = fs::read(root.join("state")).unwrap();
    fs::write(root.join("src/large"), [1; 9000]).unwrap();
    fs::hard_link(root.join("state"), root.join("later")).unwrap();
    for args in [
        vec![
            "-cM", "-b4", "-L4", "-g", "state", "-f", "refused", "-f", "later", "src",
        ],
        vec![
            "-cM",
            "-b4",
            "-L4",
            "-g",
            "state",
            "-f",
            "refused",
            "--volno-file=./state",
            "src",
        ],
    ] {
        let result = cmd(root, XCT, &args, None);
        assert_eq!(result.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&result.stderr).contains("refer to the same file"));
        assert!(!root.join("refused").exists());
        assert_eq!(fs::read(root.join("state")).unwrap(), state);
    }
    symlink("fresh", root.join("link")).unwrap();
    fs::write(root.join("select"), "printf 'link\n' >&\"$TAR_FD\"\n").unwrap();
    let failed = cmd(
        root,
        XCT,
        &[
            "-cM",
            "-b4",
            "-L4",
            "-g",
            "fresh",
            "-f",
            "partial",
            "-F",
            "sh select",
            "src",
        ],
        None,
    );
    assert_eq!(failed.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("snapshot and archive volume"));
    assert!(!root.join("fresh").exists());
    let failed = cmd(
        root,
        XCT,
        &[
            "-cM", "-b4", "-L4", "-g", "state", "-f", "partial", "-F", "exit 4", "src",
        ],
        None,
    );
    assert_eq!(failed.status.code(), Some(2));
    assert_eq!(fs::read(root.join("state")).unwrap(), state);
    assert_eq!(fs::read(root.join("later")).unwrap(), state);

    fs::write(root.join("src/volume"), b"1\n").unwrap();
    let media = [
        "-b4", "-f", "full1", "-f", "full2", "-f", "full3", "-f", "full4",
    ];
    let mut args = vec![
        "-cM",
        "-L4",
        "--level=0",
        "-g",
        "src/snapshot",
        "--volno-file=src/volume",
        "--remove-files",
    ];
    args.extend(media);
    args.extend(["src/large", "src/volume"]);
    ok(root, XCT, &args, None);
    let mut args = vec!["-tM"];
    args.extend(media);
    assert_eq!(ok(root, XCT, &args, None).stdout, b"src/large\n");
    assert!(!root.join("src/large").exists());
    assert!(root.join("src/snapshot").is_file());
    assert_ne!(fs::read(root.join("src/volume")).unwrap(), b"1\n");
}

#[test]
fn xct_incremental_snapshot_versions_reset_and_device_identity() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("tree/sub")).unwrap();
    fs::write(root.join("tree/sub/file"), "contents").unwrap();
    let meta = fs::metadata(root.join("tree")).unwrap();
    for old_format in [
        format!("1000000000\n{} {} tree\n", meta.dev(), meta.ino()),
        format!(
            "GNU tar-1.16-1\n1000000000 0\n0 0 {} {} tree\n",
            meta.dev(),
            meta.ino()
        ),
    ] {
        fs::write(root.join("state"), old_format).unwrap();
        ok(root, XCT, &["cgf", "state", "backup.tar", "tree"], None);
        assert!(
            fs::read(root.join("state"))
                .unwrap()
                .starts_with(b"GNU tar-1.35-2\n")
        );
        assert!(
            ok(root, XCT, &["-tf", "backup.tar"], None)
                .stdout
                .ends_with(b"tree/sub/file\n")
        );
    }

    // Rewrite directory device fields without touching the backed-up files.
    let state = fs::read(root.join("state")).unwrap();
    let offset = state.iter().position(|&byte| byte == b'\n').unwrap() + 1;
    let mut rebuilt = state[..offset].to_vec();
    let mut fields = state[offset..].split_inclusive(|&byte| byte == 0);
    rebuilt.extend(fields.next().unwrap());
    rebuilt.extend(fields.next().unwrap());
    while let Some(network) = fields.next() {
        rebuilt.extend(network); // NFS marker
        rebuilt.extend(fields.next().unwrap()); // seconds
        rebuilt.extend(fields.next().unwrap()); // nanoseconds
        let _ = fields.next().unwrap(); // device
        rebuilt.extend(format!("{}\0", meta.dev() + 1).into_bytes());
        rebuilt.extend(fields.next().unwrap()); // inode
        rebuilt.extend(fields.next().unwrap()); // directory name
        loop {
            let child = fields.next().unwrap();
            if child == [0] {
                rebuilt.extend([0, 0]);
                assert_eq!(fields.next().unwrap(), [0]);
                break;
            }
            rebuilt.extend(child);
        }
    }
    for (check, members) in [
        ("--no-check-device", b"tree/\ntree/sub/\n".as_slice()),
        (
            "--check-device",
            b"tree/\ntree/sub/\ntree/sub/file\n".as_slice(),
        ),
    ] {
        fs::write(root.join("state"), &rebuilt).unwrap();
        ok(
            root,
            XCT,
            &["cgf", "state", "backup.tar", check, "tree"],
            None,
        );
        assert_eq!(ok(root, XCT, &["-tf", "backup.tar"], None).stdout, members);
    }
    let saved = fs::read(root.join("state")).unwrap();
    let failed = cmd(root, XCT, &["cgf", "state", "backup.tar", "missing"], None);
    assert_eq!(failed.status.code(), Some(2));
    assert_eq!(fs::read(root.join("state")).unwrap(), saved);
    fs::write(root.join("state"), b"bad snapshot\n").unwrap();
    let corrupt = cmd(root, XCT, &["cgf", "state", "backup.tar", "tree"], None);
    assert_eq!(corrupt.status.code(), Some(2));
    assert_eq!(fs::read(root.join("state")).unwrap(), b"bad snapshot\n");
    ok(
        root,
        XCT,
        &["cgf", "state", "backup.tar", "--level=0", "tree"],
        None,
    );
    assert!(
        ok(root, XCT, &["-tf", "backup.tar"], None)
            .stdout
            .ends_with(b"tree/sub/file\n")
    );
    let same_path = cmd(root, XCT, &["cgf", "state", "state", "tree"], None);
    assert_eq!(same_path.status.code(), Some(2));
}

#[test]
fn xct_incremental_dumpdir_rejects_escaping_edits() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("out/tree")).unwrap();
    fs::create_dir_all(root.join("outside/old")).unwrap();
    fs::write(root.join("outside/old/data"), "untouched").unwrap();
    fs::write(
        root.join("out/tree/stale"),
        "do not purge malformed dumpdir",
    )
    .unwrap();
    symlink("../outside", root.join("out/link")).unwrap();

    for dump in [
        b"R../outside/old\0Ttree/moved\0\0".as_slice(),
        b"Rlink/old\0Ttree/moved\0\0",
        b"Y../../outside\0\0",
        b"Rtree/old\0\0",
    ] {
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::new(b'D'));
        header.set_path("tree/").unwrap();
        header.set_mode(0o755);
        header.set_size(dump.len() as u64);
        header.set_cksum();
        archive.append(&header, dump).unwrap();
        fs::write(root.join("bad.tar"), archive.into_inner().unwrap()).unwrap();
        let extraction = cmd(root, XCT, &["-xGf", "bad.tar", "-C", "out"], None);
        assert_eq!(extraction.status.code(), Some(2));
        assert_eq!(
            fs::read(root.join("outside/old/data")).unwrap(),
            b"untouched"
        );
        assert!(root.join("out/tree/stale").exists());
        assert!(!root.join("out/tree/moved").exists());
    }
}

#[test]
fn zip_methods_and_zip64_interoperate_with_python() {
    if !present("python3") {
        eprintln!("skipping Python ZIP interoperability");
        return;
    }
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let write_reference = r#"
import stat
import zipfile
with zipfile.ZipFile('methods.zip', 'w') as z:
    z.writestr('plain.txt', b'stored', compress_type=zipfile.ZIP_STORED)
    z.writestr('café.txt', b'deflated' * 50, compress_type=zipfile.ZIP_DEFLATED)
with zipfile.ZipFile('empty.zip', 'w'):
    pass
with zipfile.ZipFile('metadata.zip', 'w') as z:
    tool = zipfile.ZipInfo('tool')
    tool.create_system = 3
    tool.external_attr = (stat.S_IFREG | 0o751) << 16
    z.writestr(tool, b'payload')
    link = zipfile.ZipInfo('link')
    link.create_system = 3
    link.external_attr = (stat.S_IFLNK | 0o777) << 16
    z.writestr(link, b'tool')
# Force ZIP64 sizes and offsets while keeping the fixture tiny.
zipfile.ZIP64_LIMIT = 32
with zipfile.ZipFile('large-fields.zip', 'w', zipfile.ZIP_DEFLATED) as z:
    z.writestr('big.txt', b'text' * 1024)
assert b'PK\x06\x06' in open('large-fields.zip', 'rb').read()
# Empty ZIP64 starts with the 64-bit end record, not a local header.
zipfile.ZIP_FILECOUNT_LIMIT = -1
with zipfile.ZipFile('empty64.zip', 'w'):
    pass
assert open('empty64.zip', 'rb').read().startswith(b'PK\x06\x06')
"#;
    ok(
        root,
        "python3",
        &["-X", "utf8", "-c", write_reference],
        None,
    );

    let names = ok(root, XC, &["list", "methods.zip"], None).stdout;
    assert_eq!(names, "plain.txt\ncafé.txt\n".as_bytes());
    ok(root, XC, &["extract", "methods.zip", "-C", "out"], None);
    assert_eq!(fs::read(root.join("out/plain.txt")).unwrap(), b"stored");
    assert_eq!(
        fs::read(root.join("out/café.txt")).unwrap(),
        b"deflated".repeat(50)
    );
    assert_eq!(
        ok(root, XC, &["list", "large-fields.zip"], None).stdout,
        b"big.txt\n"
    );
    ok(
        root,
        XC,
        &["extract", "large-fields.zip", "-C", "out"],
        None,
    );
    assert_eq!(
        fs::read(root.join("out/big.txt")).unwrap(),
        b"text".repeat(1024)
    );
    for archive in ["empty.zip", "empty64.zip"] {
        assert!(ok(root, XC, &["list", archive], None).stdout.is_empty());
        ok(root, XC, &["extract", archive, "-C", "empty"], None);
        if root.join("empty").exists() {
            assert_eq!(fs::read_dir(root.join("empty")).unwrap().count(), 0);
        }
    }
    ok(
        root,
        XC,
        &["extract", "metadata.zip", "-C", "metadata"],
        None,
    );
    let tree = root.join("metadata");
    assert_eq!(fs::read(tree.join("tool")).unwrap(), b"payload");
    assert_eq!(
        fs::metadata(tree.join("tool")).unwrap().mode() & 0o777,
        0o751
    );
    assert_eq!(fs::read_link(tree.join("link")).unwrap(), Path::new("tool"));
    ok(
        &tree,
        XC,
        &["create", "../metadata-ours.zip", "tool", "link"],
        None,
    );

    // Change both method fields to an unassigned method. The ZIP structure
    // is otherwise unchanged, so this exercises the unsupported-method error.
    let mut unknown = fs::read(root.join("methods.zip")).unwrap();
    unknown[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
    let central = unknown
        .windows(4)
        .position(|sig| sig == b"PK\x01\x02")
        .unwrap();
    unknown[central + 10..central + 12].copy_from_slice(&u16::MAX.to_le_bytes());
    fs::write(root.join("unknown.zip"), unknown).unwrap();
    let outcome = cmd(root, XC, &["list", "unknown.zip"], None);
    assert!(!outcome.status.success());
    let diagnostic = String::from_utf8_lossy(&outcome.stderr).to_lowercase();
    assert!(
        diagnostic.contains("unsupported") && diagnostic.contains("compression"),
        "{diagnostic}"
    );

    fs::write(
        root.join("payload"),
        b"archive interoperability".repeat(100),
    )
    .unwrap();
    ok(
        root,
        XC,
        &["create", "store.zip", "--level=0", "payload"],
        None,
    );
    let stream = ok(root, XC, &["create", "-", "--format=zip", "payload"], None);
    fs::write(root.join("deflate.zip"), stream.stdout).unwrap();
    let read_ours = r#"
import stat
import zipfile
for filename, method in [('store.zip', zipfile.ZIP_STORED), ('deflate.zip', zipfile.ZIP_DEFLATED)]:
    with zipfile.ZipFile(filename) as z:
        assert z.namelist() == ['payload']
        assert z.getinfo('payload').compress_type == method
        assert z.read('payload') == b'archive interoperability' * 100
with zipfile.ZipFile('metadata-ours.zip') as z:
    tool = z.getinfo('tool').external_attr >> 16
    assert stat.S_ISREG(tool) and stat.S_IMODE(tool) == 0o751
    assert stat.S_ISLNK(z.getinfo('link').external_attr >> 16)
    assert z.read('link') == b'tool'
"#;
    ok(root, "python3", &["-c", read_ours], None);
}

#[test]
fn zip_many_tiny_files_interoperate_with_python() {
    if !present("python3") {
        eprintln!("skipping Python many-file ZIP interoperability");
        return;
    }
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let write_reference = r#"
import zipfile
with zipfile.ZipFile('tiny.zip', 'w', zipfile.ZIP_DEFLATED) as z:
    for i in range(2048):
        z.writestr(f'tiny/{i:04}.bin', i.to_bytes(4, 'little'))
"#;
    ok(root, "python3", &["-c", write_reference], None);
    let list = ok(root, XC, &["list", "tiny.zip"], None).stdout;
    assert_eq!(list.iter().filter(|byte| **byte == b'\n').count(), 2048);
    ok(root, XC, &["extract", "tiny.zip", "-C", "restored"], None);
    let tree = root.join("restored");
    for i in 0..2048_u32 {
        assert_eq!(
            fs::read(tree.join(format!("tiny/{i:04}.bin"))).unwrap(),
            i.to_le_bytes()
        );
    }
    ok(&tree, XC, &["create", "../ours.zip", "tiny"], None);
    let read_ours = r#"
import zipfile
with zipfile.ZipFile('ours.zip') as z:
    assert set(z.namelist()) == {'tiny/'} | {f'tiny/{i:04}.bin' for i in range(2048)}
    for i in range(2048):
        assert z.read(f'tiny/{i:04}.bin') == i.to_bytes(4, 'little')
"#;
    ok(root, "python3", &["-c", read_ours], None);
}

#[test]
fn zip_checksum_and_truncation_fail_without_publishing() {
    if !present("python3") {
        eprintln!("skipping Python corrupt ZIP interoperability");
        return;
    }
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let write_reference = r#"
import zipfile
with zipfile.ZipFile('original.zip', 'w') as z:
    z.writestr('victim', b'CHECKSUM_PAYLOAD')
"#;
    ok(root, "python3", &["-c", write_reference], None);
    let mut bytes = fs::read(root.join("original.zip")).unwrap();
    let body = bytes
        .windows(b"CHECKSUM_PAYLOAD".len())
        .position(|window| window == b"CHECKSUM_PAYLOAD")
        .unwrap();
    fs::write(root.join("cut.zip"), &bytes[..body + 3]).unwrap();
    bytes[body] ^= 1;
    fs::write(root.join("crc.zip"), bytes).unwrap();
    let check = r#"
import zipfile
import sys
try:
    with zipfile.ZipFile(sys.argv[1]) as z:
        z.read('victim')
except zipfile.BadZipFile as exc:
    assert sys.argv[2] in str(exc), exc
else:
    raise AssertionError('corrupt archive was accepted')
"#;
    for (archive, python_error, xc_error) in [
        ("cut.zip", "File is not a zip file", "truncated"),
        ("crc.zip", "Bad CRC", "bad crc"),
    ] {
        ok(root, "python3", &["-c", check, archive, python_error], None);
        let output = cmd(root, XC, &["extract", archive, "-C", "failed"], None);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(stderr.contains(xc_error), "{archive}: {stderr}");
        assert!(!root.join("failed/victim").exists());
    }
}

#[test]
fn solid_and_non_solid_lzma2_interoperate_with_seven_zip() {
    let program = ["7zz", "7z"].into_iter().find(|program| present(program));
    let Some(program) = program else {
        eprintln!("skipping 7-Zip interoperability");
        return;
    };
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let one = b"first sample compressible data\n".repeat(20);
    let two = b"another sample of compressible data\n".repeat(30);
    fs::write(root.join("one.txt"), &one).unwrap();
    fs::write(root.join("two.txt"), &two).unwrap();
    for (archive, solid, flag) in [
        ("solid.7z", "+", "-ms=on"),
        ("split-blocks.7z", "-", "-ms=off"),
    ] {
        ok(
            root,
            program,
            &["a", "-m0=LZMA2", flag, archive, "one.txt", "two.txt"],
            None,
        );
        let listing = ok(root, program, &["l", "-slt", archive], None).stdout;
        let listing = String::from_utf8_lossy(&listing);
        assert!(
            listing
                .lines()
                .any(|line| line.trim_end() == format!("Solid = {solid}")),
            "{listing}"
        );
        let names = ok(root, XC, &["list", archive], None).stdout;
        assert_eq!(names, b"one.txt\ntwo.txt\n");
        let dest = format!("{archive}-out");
        ok(root, XC, &["extract", archive, "-C", &dest], None);
        assert_eq!(fs::read(root.join(&dest).join("one.txt")).unwrap(), one);
        assert_eq!(fs::read(root.join(&dest).join("two.txt")).unwrap(), two);
    }
    let stream = ok(
        root,
        XC,
        &["create", "-", "--format=7z", "one.txt", "two.txt"],
        None,
    );
    fs::write(root.join("ours.7z"), stream.stdout).unwrap();
    let listing = ok(root, program, &["l", "-slt", "ours.7z"], None).stdout;
    let listing = String::from_utf8_lossy(&listing);
    assert!(listing.contains("Method = LZMA2"), "{listing}");
    assert!(listing.contains("Solid = +"), "{listing}");
    ok(root, program, &["t", "ours.7z"], None);
    ok(root, program, &["x", "-oyours", "ours.7z"], None);
    assert_eq!(fs::read(root.join("yours/one.txt")).unwrap(), one);
    assert_eq!(fs::read(root.join("yours/two.txt")).unwrap(), two);

    fs::write(root.join("empty-list"), []).unwrap();
    ok(root, program, &["a", "empty.7z", "@empty-list"], None);
    assert!(ok(root, XC, &["list", "empty.7z"], None).stdout.is_empty());
    ok(root, XC, &["extract", "empty.7z", "-C", "empty"], None);
    if root.join("empty").exists() {
        assert_eq!(fs::read_dir(root.join("empty")).unwrap().count(), 0);
    }

    fs::create_dir_all(root.join("tree/empty")).unwrap();
    fs::write(root.join("tree/file"), b"linked file").unwrap();
    symlink("file", root.join("tree/link")).unwrap();
    ok(root, program, &["a", "-snl", "tree.7z", "tree"], None);
    ok(root, XC, &["extract", "tree.7z", "-C", "from-7zip"], None);
    ok(root, XC, &["create", "our-tree.7z", "tree"], None);
    ok(root, program, &["x", "-ofrom-xc", "our-tree.7z"], None);
    for directory in ["from-7zip", "from-xc"] {
        let tree = root.join(directory).join("tree");
        assert!(tree.join("empty").is_dir());
        assert_eq!(fs::read_link(tree.join("link")).unwrap(), Path::new("file"));
        assert_eq!(fs::read(tree.join("file")).unwrap(), b"linked file");
    }

    let bytes = fs::read(root.join("ours.7z")).unwrap();
    fs::write(root.join("truncated.7z"), &bytes[..32]).unwrap();
    assert!(
        !cmd(root, program, &["t", "truncated.7z"], None)
            .status
            .success()
    );
    assert!(
        !cmd(root, XC, &["list", "truncated.7z"], None)
            .status
            .success()
    );
}

#[test]
fn rar_legacy_and_modern_reads_do_not_need_an_executable() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for (archive, fixture, listing) in [
        (
            "legacy",
            include_bytes!("fixtures/rar4.rar").as_slice(),
            b"test.txt\ntestlink\ntestdir/test.txt\ntestdir/\ntestemptydir/\n".as_slice(),
        ),
        (
            "modern",
            include_bytes!("fixtures/rar5.rar").as_slice(),
            b"test.bin\n".as_slice(),
        ),
    ] {
        fs::write(root.join(archive), fixture).unwrap();
        let exec = |args: &[&str]| {
            let output = Command::new(XC)
                .args(args)
                .env("PATH", root)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        assert_eq!(exec(&["list", archive]), listing);
        exec(&["extract", archive, "-C", &format!("{archive}-out")]);
    }
    assert_eq!(
        fs::read(root.join("legacy-out/test.txt")).unwrap(),
        b"test text document\r\n"
    );
    assert_eq!(
        fs::read(root.join("legacy-out/testdir/test.txt")).unwrap(),
        b"test text document\r\n"
    );
    assert_eq!(
        fs::read_link(root.join("legacy-out/testlink")).unwrap(),
        Path::new("test.txt")
    );
    assert!(root.join("legacy-out/testemptydir").is_dir());

    let payload = fs::read(root.join("modern-out/test.bin")).unwrap();
    assert_eq!(payload.len(), 1200);
    let mut crc = !0u32;
    for byte in payload {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0u32.wrapping_sub(crc & 1) & 0xedb8_8320);
        }
    }
    assert_eq!(!crc, 0x7cca_70cd);

    fs::write(
        root.join("encrypted.rar"),
        include_bytes!("fixtures/rar4-encrypted.rar"),
    )
    .unwrap();
    let encrypted = cmd(
        root,
        XC,
        &["extract", "encrypted.rar", "-C", "blocked"],
        None,
    );
    assert!(!encrypted.status.success());
    assert!(String::from_utf8_lossy(&encrypted.stderr).contains("encrypted archive member"));
    assert!(!root.join("blocked/foo.txt").exists());
}

#[test]
fn rar_child_failure_and_cancellation_preserve_the_destination() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let helper = root.join("helpers/rar");
    fs::create_dir(root.join("helpers")).unwrap();
    fs::create_dir(root.join("scratch")).unwrap();
    fs::write(root.join("input"), "fixture").unwrap();
    let archive = root.join("result.rar");
    let ready = root.join("rar-started");
    let command = || {
        let mut xc = Command::new(XC);
        xc.args([
            "create",
            "result.rar",
            "--overwrite",
            "--progress=always",
            "input",
        ])
        .env("PATH", "helpers")
        .env("TMPDIR", root.join("scratch"))
        .env("RAR_TEST_READY", &ready)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        xc
    };
    let executable = |script| {
        fs::write(&helper, script).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    };
    fs::write(&archive, "keep the previous archive").unwrap();
    executable("#!/bin/sh\nexit 17\n");
    let failed = command().output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("rar failed with exit status: 17"));
    assert_eq!(fs::read(&archive).unwrap(), b"keep the previous archive");

    // The fake helper creates a staged archive but rejects it during verification.
    executable(
        "#!/bin/sh\nif [ \"$1\" = t ]; then exit 19; fi\nfor arg do case \"$arg\" in /*/archive.rar) : > \"$arg\" ;; esac; done\n",
    );
    let failed = command().output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("rar failed with exit status: 19"));
    assert_eq!(fs::read(&archive).unwrap(), b"keep the previous archive");

    executable("#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$RAR_TEST_READY\"\nexec /bin/sleep 30\n");
    let mut child = command().spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let rar_pid = loop {
        if let Ok(raw) = fs::read_to_string(&ready) {
            if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                break pid;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "fake rar never started: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // SAFETY: Both PIDs are test-owned children. Signal 0 only checks existence.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let canceled = child.wait_with_output().unwrap();
    assert!(!canceled.status.success());
    assert!(String::from_utf8_lossy(&canceled.stderr).contains("interrupted"));
    assert!(canceled.stdout.is_empty());
    assert_eq!(unsafe { libc::kill(rar_pid, 0) }, -1);
    assert_eq!(fs::read(&archive).unwrap(), b"keep the previous archive");
    assert!(fs::read_dir(root.join("scratch")).unwrap().next().is_none());
}

#[test]
fn progress_logs_indeterminate_input_and_counts_only_archived_payload() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let payload = b"repeated input".repeat(100);
    let raw = ok(
        root,
        XC,
        &["compress", "-", "-", "--format=gz", "--progress=always"],
        Some(&payload),
    );
    let log = String::from_utf8(raw.stderr).unwrap();
    assert!(log.contains("File stdin"));
    assert!(log.contains("Finishing compression"));
    assert!(!log.contains('\x1b'));
    assert!(!log.contains(" 100% "));
    assert!(log.lines().last().unwrap().ends_with(&format!(
        "ratio {:.1}%",
        100.0 * raw.stdout.len() as f64 / payload.len() as f64
    )));
    assert_eq!(
        ok(root, XC, &["decompress", "-", "-"], Some(&raw.stdout)).stdout,
        payload
    );
    let automatic = ok(
        root,
        XC,
        &["compress", "-", "-", "--format=gz", "--progress=auto"],
        Some(&payload),
    );
    assert!(automatic.stderr.is_empty());

    fs::write(root.join("empty"), b"").unwrap();
    fs::write(root.join("data"), &payload).unwrap();
    fs::hard_link(root.join("data"), root.join("hard")).unwrap();
    let archive = ok(
        root,
        XC,
        &[
            "create",
            "-",
            "--format=tar",
            "--progress=always",
            "empty",
            "data",
            "hard",
        ],
        None,
    );
    let log = String::from_utf8(archive.stderr).unwrap();
    assert!(log.contains("File empty"));
    assert!(log.contains("Finalizing archive"));
    assert!(log.lines().last().unwrap().ends_with(&format!(
        "ratio {:.1}%",
        100.0 * archive.stdout.len() as f64 / payload.len() as f64
    )));
    assert_eq!(
        ok(root, XC, &["list", "-"], Some(&archive.stdout)).stdout,
        b"empty\ndata\nhard\n"
    );

    let empty = ok(
        root,
        XC,
        &["create", "-", "--format=tar", "--progress=always", "empty"],
        None,
    );
    assert!(
        String::from_utf8_lossy(&empty.stderr)
            .lines()
            .last()
            .unwrap()
            .ends_with("ratio —")
    );
}

#[test]
fn a_mutating_input_fails_without_a_success_summary() {
    use std::io::Read;
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = root.join("changing");
    fs::File::create(&source)
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    let mut child = Command::new(XC)
        .args(["create", "-", "changing", "--progress=always"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    // Once the header is emitted, the source is open. Backpressure on the
    // pipe keeps the rest of the file from being read before this truncation.
    let mut header = [0; 512];
    stdout.read_exact(&mut header).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&source)
        .unwrap();
    let remaining = io::copy(&mut stdout, &mut io::sink()).unwrap();
    assert!(remaining < 16 * 1024 * 1024);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains("shrank while archiving") || log.contains("changed while archiving"),
        "{log}"
    );
    assert!(!log.contains(" in → "), "{log}");
}

#[test]
fn a_builtin_encoder_cancels_without_a_success_summary() {
    use std::io::Read;
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::File::create(root.join("source"))
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    let mut child = Command::new(XC)
        .args(["create", "-", "source", "--progress=always"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut header = [0; 512];
    stdout.read_exact(&mut header).unwrap();
    // SAFETY: Signal only the test-owned compressor process.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    io::copy(&mut stdout, &mut io::sink()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("interrupted"), "{log}");
    assert!(!log.contains(" in → "), "{log}");
}

#[test]
fn a_signal_during_staged_stdout_finalization_is_not_success() {
    use std::io::Read;

    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut random = 0x8f4d_f45b_u32;
    let bytes = (0..1024 * 1024)
        .map(|_| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as u8
        })
        .collect::<Vec<_>>();
    fs::write(root.join("source"), bytes).unwrap();
    let mut child = Command::new(XC)
        .args(["create", "-", "--format=7z", "source", "--progress=always"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    // The solid writer has consumed the input by the time it emits the
    // signature. Backpressure keeps the random payload from finishing.
    let mut signature = [0; 6];
    stdout.read_exact(&mut signature).unwrap();
    assert_eq!(&signature, b"7z\xbc\xaf\x27\x1c");
    // SAFETY: Signal only the test-owned compressor process.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    io::copy(&mut stdout, &mut io::sink()).unwrap();
    let outcome = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&outcome.stderr);
    assert!(!outcome.status.success(), "{stderr}");
    assert!(stderr.contains("Finalizing archive"), "{stderr}");
    assert!(stderr.contains("interrupted"), "{stderr}");
    assert!(!stderr.contains(" in → "), "{stderr}");
}

#[test]
fn buffered_solid_output_keeps_the_live_ratio_unavailable() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let one = b"compressible".repeat(100);
    let two = b"solid block".repeat(120);
    fs::write(root.join("one"), &one).unwrap();
    fs::write(root.join("two"), &two).unwrap();
    let encoded = ok(
        root,
        XC,
        &[
            "create",
            "-",
            "--format=7z",
            "--progress=always",
            "one",
            "two",
        ],
        None,
    );
    assert!(encoded.stdout.starts_with(b"7z\xbc\xaf\x27\x1c"));
    let log = String::from_utf8(encoded.stderr).unwrap();
    let finalizing = log
        .lines()
        .find(|line| line.starts_with("Total Finalizing archive"));
    assert!(
        finalizing.is_some_and(|line| line.contains("100%") && line.ends_with("ratio —")),
        "{log}"
    );
    assert!(log.lines().last().unwrap().ends_with(&format!(
        "ratio {:.1}%",
        100.0 * encoded.stdout.len() as f64 / (one.len() + two.len()) as f64
    )));
}

#[cfg(target_os = "linux")]
#[test]
fn failed_writes_leave_named_archives_intact_and_report_partial_stdout() {
    use std::os::unix::process::CommandExt;
    fn limit_worker(child: &mut Command) {
        // SAFETY: The forked child makes only async-signal-safe syscalls before exec.
        // The file-size limit causes write(2) to fail without affecting the parent.
        unsafe {
            child.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 4_096,
                    rlim_max: 4_096,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                    || libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::File::create(root.join("input"))
        .unwrap()
        .set_len(16 * 1024)
        .unwrap();
    for archive in ["old.tar", "old.zip"] {
        let output = root.join(archive);
        fs::write(&output, b"keep the committed archive").unwrap();
        let mut child = Command::new(XC);
        child
            .current_dir(root)
            .args(["create", archive, "--overwrite", "input"]);
        if archive.ends_with(".zip") {
            child.arg("--level=0");
        }
        limit_worker(&mut child);
        let result = child.output().unwrap();
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("File too large"),
            "{result:?}"
        );
        assert_eq!(fs::read(output).unwrap(), b"keep the committed archive");
    }
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);

    let stdout = root.join("partial.tar");
    let mut child = Command::new(XC);
    child
        .current_dir(root)
        .args(["create", "-", "--progress=always", "input"])
        .stdout(fs::File::create(&stdout).unwrap());
    limit_worker(&mut child);
    let result = child.output().unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(stderr.contains("File too large"), "{stderr}");
    assert!(!stderr.contains(" in → "), "{stderr}");
    let partial = fs::read(stdout).unwrap();
    assert_eq!(partial.len(), 4096);
    assert!(partial.starts_with(b"input\0"));
}

#[test]
fn archive_in_the_input_tree_does_not_include_itself() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/input"), b"payload").unwrap();
    ok(root, XC, &["create", "tree/output.tar", "tree"], None);
    fs::hard_link(root.join("tree/output.tar"), root.join("tree/old-output")).unwrap();
    ok(
        root,
        XC,
        &["create", "tree/output.tar", "--overwrite", "tree"],
        None,
    );
    let list = ok(root, XC, &["list", "tree/output.tar"], None);
    assert_eq!(list.stdout, b"tree/\ntree/input\n");
}

#[test]
fn redirected_stdout_archive_and_its_hardlink_are_not_inputs() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let commands: [(&str, &str, &[&str]); 3] = [
        ("reference", "tar", &["-cf", "-", "tree"]),
        ("xct", XCT, &["-cf", "-", "tree"]),
        ("xc", XC, &["create", "-", "tree"]),
    ];
    let mut reference = None;
    for (case, tool, args) in commands {
        if tool == "tar" && !gnu_tar(root) {
            eprintln!("skipping GNU tar redirected archive differential check");
            continue;
        }
        let work = root.join(case);
        fs::create_dir_all(work.join("tree")).unwrap();
        fs::write(work.join("tree/input"), b"payload").unwrap();
        let file = fs::File::create(work.join("tree/archive")).unwrap();
        fs::hard_link(work.join("tree/archive"), work.join("tree/alias")).unwrap();
        let result = Command::new(tool)
            .args(args)
            .current_dir(&work)
            .env("LC_ALL", "C")
            .env_remove("TAR_OPTIONS")
            .stdout(file)
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{tool}: {diagnostic}");
        let list = ok(&work, XC, &["list", "tree/archive"], None);
        assert_eq!(list.stdout, b"tree/\ntree/input\n");
        if tool == "tar" {
            let mut lines = diagnostic
                .lines()
                .map(|line| line.replacen("tar: ", "xct: ", 1))
                .collect::<Vec<_>>();
            lines.sort_unstable();
            reference = Some(lines);
        } else if tool == XCT {
            let mut lines = diagnostic.lines().collect::<Vec<_>>();
            lines.sort_unstable();
            if let Some(reference) = &reference {
                assert_eq!(&lines, reference);
            }
        } else {
            assert!(diagnostic.is_empty());
        }
    }
}

#[test]
fn gnu_and_pax_volumes_interoperate_in_both_directions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar multi-volume interoperability");
        return;
    }
    fs::create_dir(root.join("tree")).unwrap();
    let long = format!("tree/longer-name-{}", "l".repeat(116));
    let members = ["tree/body", "tree/zero", "tree/another", &long];
    let payloads = [
        (0..=255)
            .cycle()
            .take(18_432)
            .chain(*b"end")
            .collect::<Vec<u8>>(),
        vec![],
        b"abc".repeat(129),
        b"long".repeat(2222),
    ];
    for (name, data) in members.iter().zip(&payloads) {
        fs::write(root.join(name), data).unwrap();
    }
    for (style, record, length) in [("gnu", "4", "2"), ("pax", "8", "4")] {
        for (i, (writer, reader)) in [(XCT, "tar"), ("tar", XCT)].into_iter().enumerate() {
            let stem = format!("{style}-{i}");
            let archives: Vec<_> = (0..36).map(|n| format!("{stem}.{n:02}")).collect();
            let tape = ["-b", record]
                .into_iter()
                .chain(archives.iter().flat_map(|path| ["-f", path.as_str()]))
                .collect::<Vec<_>>();
            let argv = ["-c", "-H", style, "-L", length]
                .into_iter()
                .chain(tape.iter().copied())
                .chain(members)
                .collect::<Vec<_>>();
            ok(root, writer, &argv, None);

            let first_volume = fs::read(root.join(&archives[0])).unwrap();
            let cont_volume = fs::read(root.join(&archives[1])).unwrap();
            let capacity = length.parse::<usize>().unwrap() * 1024;
            assert_eq!(first_volume.len(), capacity);
            assert_eq!(cont_volume.len(), capacity);
            assert_eq!(cont_volume[156], if style == "pax" { b'g' } else { b'M' });
            if style == "pax" {
                assert!(
                    cont_volume
                        .windows(b"GNU.volume.offset=".len())
                        .any(|x| x == b"GNU.volume.offset=")
                );
            }

            let mut argv = vec!["-tM"];
            argv.extend_from_slice(&tape);
            let listed = ok(root, reader, &argv, None).stdout;
            assert_eq!(listed, format!("{}\n", members.join("\n")).as_bytes());

            // Skipping payload instead of extracting it still validates every continuation.
            argv.push(&long);
            assert_eq!(
                ok(root, reader, &argv, None).stdout,
                format!("{long}\n").as_bytes()
            );

            let dest = format!("{stem}-out");
            fs::create_dir(root.join(&dest)).unwrap();
            let mut argv = vec!["-xM"];
            argv.extend_from_slice(&tape);
            argv.extend(["-C", &dest]);
            ok(root, reader, &argv, None);
            for (name, payload) in members.iter().zip(&payloads) {
                assert_eq!(&fs::read(root.join(&dest).join(name)).unwrap(), payload);
            }

            argv[0] = "-dM";
            ok(root, reader, &argv, None);

            if reader == XCT {
                let swapped = cmd(
                    root,
                    XCT,
                    &["-tM", "-b", record, "-f", &archives[0], "-f", &archives[2]],
                    None,
                );
                assert_eq!(swapped.status.code(), Some(2));
                assert!(String::from_utf8_lossy(&swapped.stderr).contains("out of sequence"));
                let missing = cmd(
                    root,
                    XCT,
                    &["-tM", "-b", record, "-f", &archives[0], "-f", "not-present"],
                    None,
                );
                assert_eq!(missing.status.code(), Some(2));
                assert!(String::from_utf8_lossy(&missing.stderr).contains("not-present"));
            }
        }
    }
}

#[test]
fn gnu_tar_multi_volume_checkpoints_keep_the_current_medium_and_totals() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar multi-volume record reporting comparison");
        return;
    }
    fs::write(
        root.join("body"),
        (0..=255).cycle().take(12_297).collect::<Vec<_>>(),
    )
    .unwrap();
    fs::write(root.join("tail"), b"last").unwrap();
    let hook = r#"--checkpoint-action=exec=printf '%s:%s:%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_FORMAT" "$TAR_CHECKPOINT" "$TAR_SUBCOMMAND" "$TAR_BLOCKING_FACTOR""#;
    let reporting = [
        "--checkpoint=1",
        "--checkpoint-action=echo=%s %u %T",
        hook,
        "--totals",
    ];
    let volumes = [
        "one", "two", "three", "four", "five", "six", "seven", "eight",
    ];
    for (style, block, length) in [("gnu", "-b4", "-L4"), ("pax", "-b8", "-L8")] {
        let media = ["-M", "-V", "SET", "-H", style, block, length]
            .into_iter()
            .chain(volumes.iter().flat_map(|name| ["-f", name]))
            .chain(reporting)
            .collect::<Vec<_>>();
        let create = [&["-c"][..], &media[..], &["body", "tail"][..]].concat();
        let expected = ok(root, "tar", &create, None);
        let compare = |actual: &Output, expected: &Output, operation| {
            assert_eq!(actual.stdout, expected.stdout, "{style} {operation}");
            assert_eq!(
                checkpoint_totals_without_rates(&actual.stderr),
                checkpoint_totals_without_rates(&expected.stderr),
                "{style} {operation}",
            );
        };
        for action in ["-t", "-d", "-x"] {
            let args = [&[action][..], &media[..]].concat();
            let reference_dir = tempfile::tempdir_in(root).unwrap();
            let implementation_dir = tempfile::tempdir_in(root).unwrap();
            let mut reference = args.clone();
            let mut implementation = args;
            if action == "-x" {
                reference.extend(["-C", reference_dir.path().to_str().unwrap()]);
                implementation.extend(["-C", implementation_dir.path().to_str().unwrap()]);
            }
            let want = ok(root, "tar", &reference, None);
            let got = ok(root, XCT, &implementation, None);
            compare(&got, &want, action);
            if action == "-x" {
                for member in ["body", "tail"] {
                    assert_eq!(
                        fs::read(reference_dir.path().join(member)).unwrap(),
                        fs::read(implementation_dir.path().join(member)).unwrap(),
                    );
                }
            }
        }
        let actual = ok(root, XCT, &create, None);
        compare(&actual, &expected, "create");
        let records = checkpoint_totals_without_rates(&actual.stderr);
        let checkpoint_four = if style == "gnu" {
            "write 4 W: 4096"
        } else {
            "write 4 W: 8192"
        };
        assert!(records.contains(checkpoint_four), "{records}");
        assert!(String::from_utf8_lossy(&actual.stdout).contains("two:"));
    }
}

#[test]
fn gnu_tar_multi_volume_create_reports_block_numbers_at_rollover() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar multi-volume write ordinal comparison");
        return;
    }
    let long = "x".repeat(115);
    let regulars = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
    for member in regulars {
        fs::write(root.join(member), vec![0; 1300]).unwrap();
    }
    fs::write(root.join(&long), b"text").unwrap();
    symlink(&long, root.join("link")).unwrap();
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/tail"), vec![0; 310]).unwrap();
    let sources = [
        "a", "b", "c", &long, "d", "e", "f", "g", "h", "i", "link", "dir",
    ];
    let hook = r#"--checkpoint-action=exec=printf 'checkpoint %s\n' "$TAR_CHECKPOINT""#;
    for (format, labelled) in [("gnu", true), ("gnu", false), ("pax", true), ("pax", false)] {
        let make = |exe, stem| {
            let paths: Vec<_> = (1..24).map(|n| format!("{stem}-{n}")).collect();
            let mut args = vec!["-cvMR", "-H", format, "-b4", "-L6", "--checkpoint=1", hook];
            if labelled {
                args.extend(["-V", "Set"]);
            }
            args.extend(paths.iter().flat_map(|path| ["-f", path]));
            args.extend(sources);
            let report = ok(root, exe, &args, None);
            let paths: Vec<_> = paths
                .into_iter()
                .take_while(|path| root.join(path).exists())
                .collect();
            (report, paths)
        };
        let (reference, want) = make("tar", "gnu");
        let (authored, got) = make(XCT, "xct");
        assert_same_tar_output(
            &reference,
            &authored,
            &[format, if labelled { "label" } else { "no-label" }],
        );
        let lengths = |paths: &[String]| {
            paths
                .iter()
                .map(|path| fs::metadata(root.join(path)).unwrap().len())
                .collect::<Vec<_>>()
        };
        assert_eq!(lengths(&got), lengths(&want), "{format} {labelled}");
        let read_tail = |paths: &[String]| {
            let mut args = vec!["-xOM", "-b4"];
            args.extend(paths.iter().flat_map(|path| ["-f", path]));
            args.push("dir/tail");
            assert_eq!(ok(root, XCT, &args, None).stdout, vec![0; 310]);
        };
        read_tail(&want);
        read_tail(&got);
        for path in want.iter().chain(&got) {
            fs::remove_file(root.join(path)).unwrap();
        }
    }
}

#[test]
fn xct_reads_long_link_metadata_split_between_volumes() {
    let tmp = tempdir().unwrap();
    let target = "link-target".repeat(11);
    for (format, leading_size, label, extension_type) in
        [("gnu", 1300, Some("Set"), b'K'), ("pax", 513, None, b'x')]
    {
        let root = tmp.path().join(format);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("leading"), vec![1; leading_size]).unwrap();
        symlink(&target, root.join("link")).unwrap();
        let mut args = vec!["-cM", "-H", format, "-b2", "-L3"];
        if let Some(label) = label {
            args.extend(["-V", label]);
        }
        let paths = ["first", "second", "third", "fourth"];
        args.extend(paths.iter().flat_map(|path| ["-f", path]));
        args.extend(["leading", "link"]);
        ok(&root, XCT, &args, None);
        let first = fs::read(root.join("first")).unwrap();
        assert_eq!(first.len(), 3072);
        assert_eq!(first[5 * 512 + 156], extension_type, "{format}");
        let mut args = vec!["-xM", "-b2", "-C", "out"];
        args.extend(
            paths
                .iter()
                .take_while(|path| root.join(path).exists())
                .flat_map(|path| ["-f", path]),
        );
        fs::create_dir(root.join("out")).unwrap();
        ok(&root, XCT, &args, None);
        assert_eq!(
            fs::read_link(root.join("out/link")).unwrap(),
            Path::new(&target)
        );
        assert_eq!(
            fs::read(root.join("out/leading")).unwrap(),
            vec![1; leading_size]
        );
    }
}

#[test]
fn gnu_tar_multi_volume_mutations_match_reports_and_preserve_earlier_media() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let names = (1..=12).map(|n| format!("part-{n}")).collect::<Vec<_>>();
    let media = names.iter().flat_map(|name| ["-f", name.as_str()]);
    let read_data = |dir: &Path| {
        names
            .iter()
            .take_while(|name| dir.join(name).exists())
            .map(|name| fs::read(dir.join(name)).unwrap())
            .collect::<Vec<_>>()
    };
    let payload = vec![42; 8500];
    let addition = vec![0xa5; 9000];
    for format in ["gnu", "pax"] {
        for (op, input, selected) in [
            ("-rvMR", "add", "add"),
            ("-uvMR", "add", "add"),
            ("-AvMR", "appendix", "little"),
        ] {
            let mut cases = Vec::new();
            for (exe, side) in [("tar", "ref"), (XCT, "xct")] {
                let dir = root.join(format!("{format}-{op}-{side}"));
                fs::create_dir(&dir).unwrap();
                for (member, data) in [
                    ("first", &[1; 20][..]),
                    ("body", &payload),
                    ("final", &[3; 32]),
                    ("add", &addition),
                    ("little", &[4; 64]),
                ] {
                    fs::write(dir.join(member), data).unwrap();
                    set_file_mtime(dir.join(member), FileTime::from_unix_time(100, 0)).unwrap();
                }
                let mut create = vec!["-cM", "-H", format, "-b4", "-L6"];
                create.extend(media.clone());
                create.extend(["first", "body", "final"]);
                ok(&dir, "tar", &create, None);
                ok(&dir, "tar", &["-cf", "appendix", "-b4", "little"], None);
                let original = read_data(&dir);
                assert!(original.len() >= 3);
                let hook = "--checkpoint-action=echo=%s %u %T";
                let mut edit = vec![
                    op,
                    "-b4",
                    "-L6",
                    "--volno-file=state",
                    "--checkpoint=1",
                    hook,
                    "--totals",
                ];
                edit.extend(media.clone());
                edit.push(input);
                let result = ok(&dir, exe, &edit, None);
                let current = read_data(&dir);
                let earlier = if format == "gnu" { 1 } else { 3 };
                assert_eq!(current[..earlier], original[..earlier]);
                assert!(current.iter().zip(&original).any(|(new, old)| new != old));
                let mut list = vec!["-tM", "-b4"];
                list.extend(media.clone());
                for reader in ["tar", XCT] {
                    let expect = format!("first\nbody\nfinal\n{selected}\n");
                    assert_eq!(ok(&dir, reader, &list, None).stdout, expect.as_bytes());
                    let mut read = vec!["-xOM", "-b4"];
                    read.extend(media.clone());
                    read.push(selected);
                    let want = if input == "appendix" {
                        &[4; 64][..]
                    } else {
                        &addition
                    };
                    assert_eq!(ok(&dir, reader, &read, None).stdout, want);
                }
                cases.push((
                    result.stdout,
                    checkpoint_totals_without_rates(&result.stderr),
                    current.iter().map(Vec::len).collect::<Vec<_>>(),
                    fs::read(dir.join("state")).unwrap(),
                ));
                if op == "-uvMR" {
                    let mut update = vec!["-uM", "-b4"];
                    update.extend(media.clone());
                    update.push("add");
                    ok(&dir, exe, &update, None);
                    if exe == XCT {
                        assert_eq!(read_data(&dir), current);
                    }
                    let newer = b"newer version of add";
                    fs::write(dir.join("add"), newer).unwrap();
                    set_file_mtime(dir.join("add"), FileTime::from_unix_time(200, 0)).unwrap();
                    ok(&dir, exe, &update, None);
                    let mut versions = vec!["-xOM", "-b4"];
                    versions.extend(media.clone());
                    versions.push("add");
                    let want = [addition.as_slice(), newer].concat();
                    for reader in ["tar", XCT] {
                        assert_eq!(ok(&dir, reader, &versions, None).stdout, want);
                    }
                }
            }
            assert_eq!(cases[0], cases[1], "{format} {op}");
        }
    }
}

#[test]
fn gnu_tar_multi_volume_edits_start_at_the_final_continuation() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let media = [
        "-f", "one", "-f", "two", "-f", "three", "-f", "four", "-f", "five",
    ];
    for (format, size, labelled, last, marker) in [
        ("gnu", 15331, false, "three", 0),
        ("gnu", 13500, true, "three", 512),
        ("pax", 14200, false, "four", 0),
        ("pax", 13000, true, "four", 0),
    ] {
        let dir = root.join(format!("{format}-{size}"));
        fs::create_dir(&dir).unwrap();
        let payload: Vec<u8> = (1..=255).cycle().take(size).collect();
        let addition = b"an added member";
        for (name, bytes) in [("old", payload.as_slice()), ("new", addition)] {
            fs::write(dir.join(name), bytes).unwrap();
            set_file_mtime(dir.join(name), FileTime::from_unix_time(100, 123)).unwrap();
        }
        let label = labelled.then_some(["-V", "TAG"]).into_iter().flatten();
        let mut create = vec!["-cM", "-b4", "-L6", "-H", format];
        create.extend(label.clone());
        create.extend(media);
        create.push("old");
        ok(&dir, "tar", &create, None);
        ok(&dir, "tar", &["-cf", "appendix", "-b4", "new"], None);
        let original = fs::read(dir.join(last)).unwrap();
        assert_eq!(
            original[marker + 156],
            if format == "gnu" { b'M' } else { b'g' }
        );
        if format == "pax" {
            assert!(original.windows(20).any(|b| b == b"GNU.volume.filename="));
        }
        let earlier: Vec<_> = media
            .chunks_exact(2)
            .map(|pair| pair[1])
            .take_while(|name| *name != last)
            .map(|name| (name, fs::read(dir.join(name)).unwrap()))
            .collect();
        for op in ["-tM", "-xM"] {
            let err = cmd(&dir, XCT, &[op, "-b4", "-f", last], None);
            assert_eq!(err.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&err.stderr).contains("supply the first volume"));
            assert!(!dir.join("GNUFileParts").exists());
        }
        if labelled {
            let err = cmd(
                &dir,
                XCT,
                &["-rM", "-f", last, "-b4", "-V", "wrong", "new"],
                None,
            );
            assert_eq!(err.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&err.stderr).contains("does not match 'wrong'"));
            assert_eq!(fs::read(dir.join(last)).unwrap(), original);
        }
        for (op, source, selected, want) in [
            ("-rvMR", "new", "new", addition.as_slice()),
            ("-uvMR", "old", "old", payload.as_slice()),
            ("-AvMR", "appendix", "new", addition.as_slice()),
        ] {
            let mut edit = vec![op, "-b4", "-f", last];
            edit.extend(label.clone());
            edit.push(source);
            let mut reference = None;
            for exe in ["tar", XCT] {
                fs::write(dir.join(last), &original).unwrap();
                let got = ok(&dir, exe, &edit, None);
                if let Some((stdout, stderr)) = &reference {
                    assert_eq!(
                        (&got.stdout, &got.stderr),
                        (stdout, stderr),
                        "{format} {op}"
                    );
                } else {
                    reference = Some((got.stdout, got.stderr));
                }
                for (name, bytes) in &earlier {
                    assert_eq!(&fs::read(dir.join(name)).unwrap(), bytes);
                }
                let mut list = vec!["-tM", "-b4"];
                list.extend(media);
                let mut extract = vec!["-xOM", "-b4"];
                if selected == "old" {
                    extract.push("--occurrence=2");
                }
                extract.extend(media);
                extract.push(selected);
                let mut read_original = vec!["-xOM", "-b4", "--occurrence=1"];
                read_original.extend(media);
                read_original.push("old");
                for reader in ["tar", XCT] {
                    let expected = format!(
                        "{}old\n{selected}\n",
                        if labelled { "TAG Volume 1\n" } else { "" }
                    );
                    assert_eq!(ok(&dir, reader, &list, None).stdout, expected.as_bytes());
                    assert_eq!(ok(&dir, reader, &read_original, None).stdout, payload);
                    assert_eq!(ok(&dir, reader, &extract, None).stdout, want);
                }
            }
        }
    }
}

#[test]
fn xct_detached_volume_edit_checks_the_local_end_before_rewriting() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let media = [
        "-f", "one", "-f", "two", "-f", "three", "-f", "four", "-f", "five",
    ];
    fs::write(root.join("new"), b"new member").unwrap();
    for (style, factor, length, fill_size, end_block) in [
        ("gnu", "-b3", "-L2", 2048, 3),
        ("pax", "-b3", "-L4", 1536, 7),
    ] {
        fs::write(root.join("old"), [b'X'; 800]).unwrap();
        fs::write(root.join("fill"), vec![b'F'; fill_size]).unwrap();
        let mut create = vec!["-cM", factor, length, "-H", style];
        create.extend(media);
        create.extend(["fill", "old"]);
        ok(root, "tar", &create, None);
        let before = fs::read(root.join("one")).unwrap();
        let last = root.join("two");
        let original = fs::read(&last).unwrap();
        if style == "gnu" {
            assert_eq!(&original[369..381], b"00000000000\0");
        } else {
            assert!(original.windows(20).any(|b| b == b"GNU.volume.offset=0\n"));
        }
        // A truncated continuation and a complete payload with no end
        // block must both fail without consuming a later existing path.
        let next = root.join("later");
        fs::write(&next, [0; 2048]).unwrap();
        for len in [(end_block - 1) * 512, end_block * 512] {
            fs::write(&last, &original[..len]).unwrap();
            let bad = cmd(
                root,
                XCT,
                &["-rM", factor, "-f", "two", "-f", "later", "new"],
                None,
            );
            assert_eq!(bad.status.code(), Some(2));
            assert_eq!(fs::read(&last).unwrap(), &original[..len]);
            assert_eq!(fs::read(&next).unwrap(), [0; 2048]);
        }
        let mut ambiguous = original.clone();
        ambiguous[(end_block - 2) * 512..(end_block - 1) * 512].fill(0);
        fs::write(&last, &ambiguous).unwrap();
        let bad = cmd(root, XCT, &["-rM", factor, "-f", "two", "new"], None);
        assert_eq!(bad.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&bad.stderr).contains("ambiguous archive continuation"));
        assert_eq!(fs::read(&last).unwrap(), ambiguous);
        let args = ["-rvMR", factor, "-f", "two", "new"];
        fs::write(&last, &original).unwrap();
        let want = ok(root, "tar", &args, None);
        fs::write(&last, &original).unwrap();
        let got = ok(root, XCT, &args, None);
        assert_eq!(got.stdout, want.stdout);
        assert_eq!(fs::read(root.join("one")).unwrap(), before);
        let mut list = vec!["-tM", factor];
        list.extend(media);
        for reader in ["tar", XCT] {
            assert_eq!(ok(root, reader, &list, None).stdout, b"fill\nold\nnew\n");
        }
    }
}

#[test]
fn xct_edits_a_detached_remote_volume_and_can_extend_the_set() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    let media = [
        "-f", "one", "-f", "two", "-f", "three", "-f", "four", "-f", "five", "-f", "six",
    ];
    for (format, size, last, next) in [
        ("gnu", 15331, "three", "four"),
        ("pax", 14200, "four", "five"),
    ] {
        let dir = root.join(format);
        fs::create_dir(&dir).unwrap();
        let body: Vec<u8> = (1..=255).cycle().take(size).collect();
        let added: Vec<u8> = (1..=255).rev().cycle().take(11300).collect();
        fs::write(dir.join("old"), &body).unwrap();
        fs::write(dir.join("new"), &added).unwrap();
        let mut create = vec!["-cM", "-b4", "-L6", "-H", format];
        create.extend(media);
        create.push("old");
        ok(&dir, "tar", &create, None);
        let earlier: Vec<_> = media
            .chunks_exact(2)
            .map(|pair| pair[1])
            .take_while(|name| *name != last)
            .map(|name| (name, fs::read(dir.join(name)).unwrap()))
            .collect();
        let remote = format!("archiver@localhost:{last}");
        let transport = root.join("transport");
        fs::write(dir.join("state"), b"9\n").unwrap();
        assert!(!dir.join(next).exists());
        ok(
            &dir,
            XCT,
            &[
                "-rM",
                "-b4",
                "-L10",
                "--volno-file=state",
                "--rsh-command",
                transport.to_str().unwrap(),
                "--rmt-command",
                &server,
                "-f",
                &remote,
                "-f",
                next,
                "new",
            ],
            None,
        );
        assert!(dir.join(next).exists());
        assert_eq!(fs::read(dir.join("state")).unwrap(), b"10\n");
        for (name, bytes) in earlier {
            assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
        }
        let mut read = vec!["-xOM", "-b4"];
        read.extend(media);
        let expect = [body.as_slice(), added.as_slice()].concat();
        for exe in ["tar", XCT] {
            assert_eq!(ok(&dir, exe, &read, None).stdout, expect);
        }
    }
}

#[test]
fn xct_multi_volume_catenate_tracks_payload_when_appended_member_rolls_over() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let original: Vec<u8> = (0..=255).cycle().take(8500).collect();
    let appended: Vec<u8> = (0..=255).rev().cycle().take(9000).collect();
    fs::write(root.join("body"), &original).unwrap();
    fs::write(root.join("other"), &appended).unwrap();
    fs::write(root.join("last"), b"after the first appendix").unwrap();
    let media = [
        "-b4", "-f", "one", "-f", "two", "-f", "three", "-f", "four", "-f", "five", "-f", "six",
        "-f", "seven",
    ];
    for style in ["gnu", "pax"] {
        let mut seed = vec!["-cM", "-H", style, "-L6"];
        seed.extend(media);
        seed.push("body");
        ok(root, XCT, &seed, None);
        let first = fs::read(root.join("one")).unwrap();
        ok(
            root,
            XCT,
            &["-cf", "add.tar", "-b4", "-H", style, "other"],
            None,
        );
        ok(root, XCT, &["-cf", "last.tar", "-b4", "last"], None);
        let mut cat = vec!["-AM", "-L6"];
        cat.extend(media);
        cat.extend(["add.tar", "last.tar"]);
        ok(root, XCT, &cat, None);
        assert_eq!(fs::read(root.join("one")).unwrap(), first);
        let mut read = vec!["-xOM"];
        read.extend(media);
        read.push("other");
        assert_eq!(ok(root, XCT, &read, None).stdout, appended);
        if gnu_tar(root) {
            assert_eq!(ok(root, "tar", &read, None).stdout, appended);
        }
        let mut read = vec!["-xOMi", "--occurrence"];
        read.extend(media);
        read.push("last");
        assert_eq!(
            ok(root, XCT, &read, None).stdout,
            b"after the first appendix"
        );
    }
}

#[test]
fn gnu_tar_interactive_append_and_update_interleave_member_and_media_prompts() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for mode in ["-rwM", "-uwM"] {
        let mut transcripts = Vec::new();
        for (exe, tag) in [("tar", "ref"), (XCT, "xct")] {
            let dir = root.join(format!("{mode}-{tag}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("old"), [1; 200]).unwrap();
            fs::write(dir.join("first"), [2; 4500]).unwrap();
            fs::write(dir.join("skip"), b"declined entry").unwrap();
            fs::write(dir.join("last"), [3; 100]).unwrap();
            set_file_mtime(dir.join("old"), FileTime::from_unix_time(100, 125_000_000)).unwrap();
            ok(&dir, "tar", &["-cM", "-b2", "-L2", "-f", "p1", "old"], None);
            let mut args = vec![mode, "-b2", "-L2", "-f", "p1"];
            if mode == "-uwM" {
                // Legacy GNU records compare at whole-second resolution.
                args.push("old");
            }
            args.extend(["first", "skip", "last"]);
            let replies = b"y\ny\nn p2\nn p3\nn\ny\ny\nn p4\nn p5\n";
            let (status, text) = console_command(&dir, exe, &args, replies);
            assert_eq!(status, 0, "{mode}: {}", String::from_utf8_lossy(&text));
            let transcript = String::from_utf8_lossy(&text);
            assert!(transcript.starts_with("add 'first'?add 'first'?\x07Prepare volume #2"));
            assert!(transcript.contains("add 'skip'?add 'last'?add 'last'?\x07Prepare volume #4"));
            assert!(!transcript.contains("add 'old'?"));
            transcripts.push(text);
            let media = [
                "-b2", "-f", "p1", "-f", "p2", "-f", "p3", "-f", "p4", "-f", "p5",
            ];
            let list = ["-tM"].into_iter().chain(media).collect::<Vec<_>>();
            let extract = ["-xOM"].into_iter().chain(media).collect::<Vec<_>>();
            let mut expected = vec![1; 200];
            expected.extend([2; 4500]);
            expected.extend([3; 100]);
            for reader in ["tar", XCT] {
                assert_eq!(ok(&dir, reader, &list, None).stdout, b"old\nfirst\nlast\n");
                assert_eq!(ok(&dir, reader, &extract, None).stdout, expected);
            }
        }
        assert_eq!(transcripts[0], transcripts[1], "{mode}");
    }
}

#[test]
fn xct_interactive_volume_edit_decline_keeps_existing_media_and_checks_future_inputs() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("original"), b"saved archive member").unwrap();
    fs::write(root.join("large"), [44; 4500]).unwrap();
    fs::write(root.join("pending"), b"future input").unwrap();
    fs::hard_link(root.join("pending"), root.join("alias")).unwrap();
    ok(root, XCT, &["-cf", "part", "-b2", "original"], None);
    let old = fs::read(root.join("part")).unwrap();
    let stamp = FileTime::from_unix_time(100, 1);
    set_file_mtime(root.join("part"), stamp).unwrap();
    let args = ["-rwM", "-b2", "-L2", "-f", "part", "large", "pending"];
    let result = ok(root, XCT, &args, Some(b"y\nn\nn\n"));
    assert_eq!(result.stdout, b"add 'large'?add 'large'?add 'pending'?");
    assert!(result.stderr.is_empty());
    assert_eq!(fs::read(root.join("part")).unwrap(), old);
    assert_eq!(
        xc_core::times::modified(&fs::metadata(root.join("part")).unwrap()),
        stamp
    );

    fs::hard_link(root.join("part"), root.join("archive-alias")).unwrap();
    let unchanged = ok(
        root,
        XCT,
        &[
            "-rwM",
            "-b2",
            "-f",
            "part",
            "--remove-files",
            "archive-alias",
        ],
        None,
    );
    assert!(unchanged.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unchanged.stderr).contains("archive cannot contain itself"));
    assert_eq!(fs::read(root.join("archive-alias")).unwrap(), old);
    ok(
        root,
        XCT,
        &["-rwM", "-b2", "-f", "empty", "large"],
        Some(b"n\n"),
    );
    assert!(
        ok(root, XCT, &["-tM", "-b2", "-f", "empty"], None)
            .stdout
            .is_empty()
    );

    let args = [
        "-rwM",
        "-b2",
        "-L2",
        "-f",
        "part",
        "-F",
        r#"printf 'alias\n' >&"$TAR_FD""#,
        "large",
        "pending",
    ];
    let refused = cmd(root, XCT, &args, Some(b"y\ny\n"));
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(refused.stdout, b"add 'large'?add 'large'?");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("is also a backup input"));
    assert_eq!(fs::read(root.join("pending")).unwrap(), b"future input");
    assert_eq!(fs::read(root.join("alias")).unwrap(), b"future input");
}

#[test]
fn gnu_tar_interactive_update_honors_subsecond_pax_mtimes() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for (exe, tag) in [("tar", "ref"), (XCT, "xct")] {
        let dir = root.join(tag);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("source"), b"old").unwrap();
        set_file_mtime(
            dir.join("source"),
            FileTime::from_unix_time(100, 200_000_000),
        )
        .unwrap();
        ok(
            &dir,
            "tar",
            &["-cf", "part", "-H", "pax", "-b4", "source"],
            None,
        );
        let update = ["-uwM", "-b4", "-f", "part", "source"];
        assert!(ok(&dir, exe, &update, None).stdout.is_empty());
        fs::write(dir.join("source"), b"new").unwrap();
        set_file_mtime(
            dir.join("source"),
            FileTime::from_unix_time(100, 700_000_000),
        )
        .unwrap();
        assert_eq!(
            ok(&dir, exe, &update, Some(b"y\ny\n")).stdout,
            b"add 'source'?add 'source'?"
        );
        for reader in ["tar", XCT] {
            let read = ["-xOM", "-b4", "-f", "part", "source"];
            assert_eq!(ok(&dir, reader, &read, None).stdout, b"oldnew");
        }
    }
}

#[test]
fn xct_mutation_volume_scripts_receive_the_active_subcommand() {
    let tmp = tempdir().unwrap();
    for (flag, subcommand) in [("-rM", "-r"), ("-uM", "-u"), ("-AM", "-A")] {
        let dir = tmp.path().join(subcommand);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("old"), [1; 8500]).unwrap();
        fs::write(dir.join("new"), [2; 8500]).unwrap();
        fs::write(
            dir.join("choose"),
            "printf '%s %s\n' \"$TAR_VOLUME\" \"$TAR_SUBCOMMAND\" >> trace\nprintf 'part%s\n' \"$TAR_VOLUME\" >&\"$TAR_FD\"\n",
        )
        .unwrap();
        let media = ["-b4", "-L4", "-f", "part1", "-F", "sh choose"];
        let mut create = vec!["-cM"];
        create.extend(media);
        create.push("old");
        ok(&dir, XCT, &create, None);
        let initial = fs::read_to_string(dir.join("trace"))
            .unwrap()
            .lines()
            .count();
        assert!(initial >= 2);
        fs::write(dir.join("trace"), []).unwrap();
        let mut args = vec![flag];
        args.extend(media);
        if flag == "-AM" {
            ok(&dir, XCT, &["-cf", "another.tar", "-b4", "new"], None);
            args.push("another.tar");
        } else {
            args.push("new");
        }
        ok(&dir, XCT, &args, None);
        let trace = fs::read_to_string(dir.join("trace")).unwrap();
        let rows = trace.lines().collect::<Vec<_>>();
        assert!(rows.len() > initial, "{flag}: {trace}");
        for (i, row) in rows.into_iter().enumerate() {
            assert_eq!(row, format!("{} {subcommand}", i + 2));
        }
        let mut restore = vec!["-xOM", "-b4", "-f", "part1", "-F", "sh choose"];
        restore.push("new");
        assert_eq!(ok(&dir, XCT, &restore, None).stdout, [2; 8500]);
    }
}

#[test]
fn xct_rejects_multi_volume_delete_without_changing_media() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("source"), vec![42; 5120]).unwrap();
    let media = ["-b2", "-f", "one", "-f", "two", "-f", "three", "-f", "four"];
    let mut args = vec!["-cM", "-L2"];
    args.extend(media);
    args.push("source");
    ok(root, XCT, &args, None);
    let snapshot = || ["one", "two", "three", "four"].map(|name| fs::read(root.join(name)).ok());
    let before = snapshot();
    assert!(before[1].is_some());
    let mut args = vec!["--delete", "-M"];
    args.extend(media);
    args.push("source");
    let result = cmd(root, XCT, &args, None);
    assert_eq!(result.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("multi-volume deletion is not supported")
    );
    assert_eq!(snapshot(), before);
}

#[test]
fn gnu_tar_rejects_multi_volume_verification_before_writing() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    fs::write(root.join("source"), b"member").unwrap();
    fs::write(root.join("first"), b"intact").unwrap();
    same_tar_result(
        root,
        &["-cWM", "-b4", "-f", "first", "-f", "second", "source"],
    );
    assert_eq!(fs::read(root.join("first")).unwrap(), b"intact");
    assert!(!root.join("second").exists());
}

#[test]
fn gnu_tar_label_checkpoints_stop_after_the_first_header() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar label checkpoint comparison");
        return;
    }
    let name = "long-name".repeat(13);
    fs::write(root.join(&name), vec![0; 4609]).unwrap();
    let hook = r#"--checkpoint-action=exec=printf '%s:%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_SUBCOMMAND" "$TAR_FORMAT" "$TAR_CHECKPOINT""#;
    for (style, label) in [("gnu", true), ("pax", true), ("gnu", false), ("pax", false)] {
        let mut create = vec!["-cf", "volume.tar", "-b1", "-H", style];
        if label {
            create.extend(["-V", "SET"]);
        }
        create.push(&name);
        ok(root, "tar", &create, None);
        let args = [
            "--test-label",
            "-f",
            "volume.tar",
            "-b1",
            "--checkpoint=1",
            hook,
        ];
        same_tar_result(root, &args);
        let args = [
            "--test-label",
            "-f",
            "volume.tar",
            "-b1",
            "--checkpoint=1",
            "--totals",
        ];
        let tested = ok(root, XCT, &args, None);
        assert_eq!(tested.stdout, if label { b"SET\n".as_slice() } else { b"" });
        let summary = checkpoint_totals_without_rates(&tested.stderr);
        let last = summary.lines().last().unwrap();
        let read = last
            .strip_prefix("Total bytes read: ")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((512..4609).contains(&read), "{summary}");
    }
}

#[test]
fn gnu_tar_transformed_names_survive_volume_boundaries() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar name transform across volumes");
        return;
    }
    let data = b"volume payload\n".repeat(500);
    fs::write(root.join("source"), &data).unwrap();
    for (style, record, length) in [("gnu", "4", "2"), ("pax", "8", "4")] {
        for (writer, reader) in [(XCT, "tar"), ("tar", XCT)] {
            let (dest, first) = if writer == XCT {
                ("xct-dir", "xct")
            } else {
                ("gnu-dir", "gnu")
            };
            let output = format!("{style}-{dest}");
            fs::create_dir(root.join(&output)).unwrap();
            let archives = (1..=7)
                .map(|n| format!("{style}-{first}-{n}.tar"))
                .collect::<Vec<_>>();
            let tape = ["-b", record]
                .into_iter()
                .chain(archives.iter().flat_map(|path| ["-f", path.as_str()]))
                .collect::<Vec<_>>();
            let mut args = vec!["-c", "-H", style, "-L", length];
            args.extend_from_slice(&tape);
            args.extend(["--transform=s|^source$|stored|", "source"]);
            ok(root, writer, &args, None);
            let mut args = vec![
                "-xMv",
                "-C",
                &output,
                "--transform=s|^stored$|restored|",
                "--show-transformed-names",
            ];
            args.extend_from_slice(&tape);
            let result = ok(root, reader, &args, None);
            assert_eq!(result.stdout, b"restored\n");
            assert_eq!(fs::read(root.join(output).join("restored")).unwrap(), data);
        }
    }
}

#[test]
fn volume_scripts_exchange_paths_and_numbers_with_gnu_tar() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar volume-script interoperability");
        return;
    }
    let data = b"Rotate volumes in a known order.\n".repeat(901);
    fs::write(root.join("source"), &data).unwrap();
    fs::write(
        root.join("rotate.sh"),
        r#"printf '%s:%s:%s:%s:%s\n' "$TAR_VOLUME" "$TAR_SUBCOMMAND" "$TAR_BLOCKING_FACTOR" "$TAR_FORMAT" "$TAR_ARCHIVE" >> calls
printf 'part-%s\n' "$TAR_VOLUME" >&"$TAR_FD"
"#,
    )
    .unwrap();

    let sequence = [
        "--restrict",
        "--volno-file=count",
        "-b4",
        "-f",
        "part-7",
        "--new-volume-script",
        "sh rotate.sh",
    ];
    for (writer, reader) in [(XCT, "tar"), ("tar", XCT)] {
        fs::write(root.join("count"), b"7\n").unwrap();
        let create = ["-c", "-L", "2"]
            .into_iter()
            .chain(sequence)
            .chain(["source"])
            .collect::<Vec<_>>();
        ok(root, writer, &create, None);
        let last = fs::read_to_string(root.join("count")).unwrap();
        assert!(last.trim().parse::<u64>().unwrap() > 9);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .next()
                .unwrap()
                .starts_with("8:-c:4:gnu:part-7"),
            "{calls}"
        );

        fs::write(root.join("calls"), b"").unwrap();
        fs::write(root.join("count"), b"7\n").unwrap();
        let read = ["-xO"].into_iter().chain(sequence).collect::<Vec<_>>();
        assert_eq!(ok(root, reader, &read, None).stdout, data);
        assert_eq!(fs::read_to_string(root.join("count")).unwrap(), last);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .next()
                .unwrap()
                .starts_with("8:-x:4:oldgnu:part-7"),
            "{calls}"
        );
        fs::write(root.join("calls"), b"").unwrap();
    }
}

#[test]
fn gnu_tar_interactive_volume_creation_interleaves_member_and_media_prompts() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for (mode, replies, abort) in [
        (
            "-cwM",
            &b"yes\nn part2\nn part3\nno\ny\nn part4\nn part5\n"[..],
            false,
        ),
        (
            "-cwMG",
            &b"yes\nn part2\nn part3\ny\nno\nn part4\nn part5\n"[..],
            false,
        ),
        ("-cwM", &b"yes\nq\n"[..], true),
    ] {
        let mut transcript = Vec::new();
        for (writer, tag) in [("tar", "ref"), (XCT, "xct")] {
            let dir = root.join(format!("{mode}-{tag}-{abort}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("large"), [7; 4600]).unwrap();
            fs::write(dir.join("skip"), b"not archived").unwrap();
            fs::write(dir.join("last"), b"archived").unwrap();
            let console = fs::File::create(dir.join("console")).unwrap();
            let mut child = Command::new(writer)
                .current_dir(&dir)
                .env("LC_ALL", "C")
                .env_remove("TAR_OPTIONS")
                .args([mode, "-b2", "-L2", "-f", "part1", "large", "skip", "last"])
                .stdin(Stdio::piped())
                .stdout(Stdio::from(console.try_clone().unwrap()))
                .stderr(Stdio::from(console))
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(replies).unwrap();
            assert_eq!(
                child.wait().unwrap().code(),
                Some(if abort { 2 } else { 0 })
            );
            let log = fs::read_to_string(dir.join("console")).unwrap();
            assert!(
                log.starts_with("add 'large'?\x07Prepare volume #2"),
                "{log}"
            );
            if abort {
                assert!(log.contains("WARNING: Archive is incomplete"), "{log}");
                assert!(!log.contains("add 'last'"), "{log}");
                assert!(!dir.join("part2").exists());
            } else {
                assert!(log.contains("add 'last'?"), "{log}");
                for reader in ["tar", XCT] {
                    let media = [
                        "-b2", "-f", "part1", "-f", "part2", "-f", "part3", "-f", "part4", "-f",
                        "part5",
                    ];
                    let list = ["-tM"].into_iter().chain(media).collect::<Vec<_>>();
                    assert_eq!(ok(&dir, reader, &list, None).stdout, b"large\nlast\n");
                    let read = ["-xOM"]
                        .into_iter()
                        .chain(media)
                        .chain(["large"])
                        .collect::<Vec<_>>();
                    assert_eq!(ok(&dir, reader, &read, None).stdout, [7; 4600]);
                }
            }
            transcript.push(log.replace("tar: ", "xct: "));
        }
        assert_eq!(transcript[0], transcript[1], "{mode} {abort}");
    }
}

#[test]
fn xct_interactive_media_protects_pending_inputs_and_skips_new_archive_parts() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("large"), [9; 4600]).unwrap();
    fs::write(root.join("tree/pending"), b"original input").unwrap();
    fs::hard_link(root.join("tree/pending"), root.join("alias")).unwrap();
    let result = cmd(
        root,
        XCT,
        &[
            "-cwM",
            "-b2",
            "-L2",
            "-f",
            "first",
            "-F",
            "printf 'alias\n' >&\"$TAR_FD\"",
            "large",
            "tree",
        ],
        Some(b"y\n"),
    );
    assert_eq!(result.status.code(), Some(2));
    assert_eq!(result.stdout, b"add 'large'?");
    assert!(String::from_utf8_lossy(&result.stderr).contains("is also a backup input"));
    assert_eq!(
        fs::read(root.join("tree/pending")).unwrap(),
        b"original input"
    );
    assert_eq!(fs::read(root.join("alias")).unwrap(), b"original input");
    assert_eq!(fs::metadata(root.join("first")).unwrap().len(), 2048);

    let chooser = "printf 'tree/vol%s\n' \"$TAR_VOLUME\" >&\"$TAR_FD\"";
    let result = ok(
        root,
        XCT,
        &[
            "-cwM",
            "-b2",
            "-L2",
            "-f",
            "first",
            "-F",
            chooser,
            "--sort=name",
            "large",
            "tree",
        ],
        Some(b"y\ny\ny\n"),
    );
    assert_eq!(result.stdout, b"add 'large'?add 'tree'?add 'tree/pending'?");
    assert!(root.join("tree/vol2").is_file());
    let list = ok(
        root,
        XCT,
        &["-tM", "-b2", "-f", "first", "-F", chooser],
        None,
    );
    assert_eq!(list.stdout, b"large\ntree/\ntree/pending\n");
}

#[test]
fn gnu_tar_backs_up_each_written_volume_with_the_requested_policy() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    for (policy, scripted, abort) in [
        ("simple", false, false),
        ("numbered", false, false),
        ("existing", true, false),
        ("simple", false, true),
    ] {
        let mut outcomes = Vec::new();
        for (exe, tag) in [("tar", "ref"), (XCT, "xct")] {
            let dir = root.join(format!("{policy}-{scripted}-{abort}-{tag}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("source"), [7; 4000]).unwrap();
            for n in 1..=6 {
                fs::write(dir.join(format!("part{n}")), format!("old part {n}")).unwrap();
            }
            fs::write(dir.join("part2.~2~"), b"older").unwrap();
            let method = format!("--backup={policy}");
            let mut args = vec![
                "-cvM",
                "-b2",
                "-L2",
                &method,
                "--suffix=.saved",
                "-f",
                "part1",
            ];
            if !abort {
                args.extend(["-V", "Set"]);
            }
            if scripted {
                args.extend(["-F", r#"printf 'part%s\n' "$TAR_VOLUME" >&"$TAR_FD""#]);
            } else {
                args.extend(["-f", "part2"]);
                if !abort {
                    args.extend(["-f", "part3", "-f", "part4", "-f", "part5", "-f", "part6"]);
                }
            }
            args.push("source");
            let result = cmd(&dir, exe, &args, Some(b"q\n"));
            assert_eq!(
                result.status.code(),
                Some(if abort { 2 } else { 0 }),
                "{result:?}"
            );
            let last = if abort { 2 } else { 5 };
            for n in 1..=last {
                let backup = match (policy, n) {
                    ("numbered" | "existing", 2) => "part2.~3~".to_owned(),
                    ("numbered", n) => format!("part{n}.~1~"),
                    (_, n) => format!("part{n}.saved"),
                };
                assert_eq!(
                    fs::read_to_string(dir.join(backup)).unwrap(),
                    format!("old part {n}")
                );
            }
            for n in last + 1..=6 {
                assert_eq!(
                    fs::read_to_string(dir.join(format!("part{n}"))).unwrap(),
                    format!("old part {n}")
                );
                assert!(!dir.join(format!("part{n}.saved")).exists());
            }
            assert_eq!(fs::read(dir.join("part2.~2~")).unwrap(), b"older");
            if !abort {
                let read = [
                    "-xOM", "-b2", "-f", "part1", "-f", "part2", "-f", "part3", "-f", "part4",
                    "-f", "part5",
                ];
                for reader in ["tar", XCT] {
                    assert_eq!(ok(&dir, reader, &read, None).stdout, [7; 4000]);
                }
            }
            outcomes.push(result);
        }
        assert_same_tar_output(&outcomes[0], &outcomes[1], &[policy]);
    }
}

#[test]
fn gnu_tar_append_only_backs_up_newly_written_media() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let mut results = Vec::new();
    for (exe, tag) in [("tar", "ref"), (XCT, "xct")] {
        let dir = root.join(tag);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("before"), b"original").unwrap();
        fs::write(dir.join("after"), [19; 3000]).unwrap();
        ok(&dir, "tar", &["-cf", "one", "-b2", "before"], None);
        for name in ["two", "three", "four"] {
            fs::write(dir.join(name), name).unwrap();
        }
        let media = ["-b2", "-f", "one", "-f", "two", "-f", "three", "-f", "four"];
        let args = ["-rvM", "-L2", "--backup=numbered"]
            .into_iter()
            .chain(media)
            .chain(["after"])
            .collect::<Vec<_>>();
        results.push(ok(&dir, exe, &args, None));
        assert!(!dir.join("one.~1~").exists());
        assert_eq!(fs::read(dir.join("two.~1~")).unwrap(), b"two");
        let read = ["-xOM"].into_iter().chain(media).collect::<Vec<_>>();
        let mut expected = b"original".to_vec();
        expected.extend([19; 3000]);
        for reader in ["tar", XCT] {
            assert_eq!(ok(&dir, reader, &read, None).stdout, expected);
        }
    }
    assert_same_tar_output(&results[0], &results[1], &["-rM", "--backup=numbered"]);
}

#[test]
fn xct_volume_backups_refuse_to_replace_inputs_and_other_media() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("out"), b"previous volume").unwrap();
    fs::write(root.join("out.saved"), b"valuable input").unwrap();
    fs::write(root.join("source"), [7; 5000]).unwrap();
    let interactive = cmd(
        root,
        XCT,
        &[
            "-cwM",
            "-b2",
            "-L2",
            "-f",
            "out",
            "--backup=simple",
            "--suffix=.saved",
            "source",
            "out.saved",
        ],
        None,
    );
    assert_eq!(interactive.status.code(), Some(2));
    assert!(interactive.stdout.is_empty());
    assert!(String::from_utf8_lossy(&interactive.stderr).contains("is also a backup input"));
    assert_eq!(fs::read(root.join("out")).unwrap(), b"previous volume");
    assert_eq!(fs::read(root.join("out.saved")).unwrap(), b"valuable input");
    for (extra, reason) in [
        (vec!["out.saved"], "is also a backup input"),
        (
            vec!["-f", "out.saved"],
            "would overwrite another archive volume",
        ),
        (
            vec!["--volno-file=out.saved"],
            "volume number file and archive volume",
        ),
    ] {
        let saved = if extra.contains(&"--volno-file=out.saved") {
            &b"1\n"[..]
        } else {
            &b"valuable input"[..]
        };
        fs::write(root.join("out.saved"), saved).unwrap();
        let args = [
            "-cM",
            "-b2",
            "-L2",
            "-f",
            "out",
            "--backup=simple",
            "--suffix=.saved",
        ]
        .into_iter()
        .chain(extra)
        .chain(["source"])
        .collect::<Vec<_>>();
        let result = cmd(root, XCT, &args, None);
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(reason),
            "{result:?}"
        );
        assert_eq!(fs::read(root.join("out")).unwrap(), b"previous volume");
        assert_eq!(fs::read(root.join("out.saved")).unwrap(), saved);
    }
    fs::remove_file(root.join("out.saved")).unwrap();
    let result = cmd(
        root,
        XCT,
        &[
            "-cM",
            "-b2",
            "-L2",
            "-f",
            "out",
            "--backup=simple",
            "--suffix=.saved",
            "-F",
            r#"printf 'out.saved\n' >&"$TAR_FD""#,
            "source",
        ],
        None,
    );
    assert_eq!(result.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("would overwrite an earlier volume or its backup")
    );
    assert_eq!(
        fs::read(root.join("out.saved")).unwrap(),
        b"previous volume"
    );
    assert_eq!(fs::metadata(root.join("out")).unwrap().len(), 2048);
}

#[test]
fn xct_volume_backup_retries_another_path_after_a_rename_failure() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("source"), [37; 4000]).unwrap();
    for name in ["first", "second", "alternate"] {
        fs::write(root.join(name), name).unwrap();
    }
    fs::create_dir(root.join("second.saved")).unwrap();
    fs::write(root.join("second.saved/keep"), b"directory contents").unwrap();
    let args = [
        "-cM",
        "-b2",
        "-L2",
        "--backup=simple",
        "--suffix=.saved",
        "-f",
        "first",
        "-f",
        "second",
        "-f",
        "third",
        "-f",
        "fourth",
        "source",
    ];
    let result = ok(root, XCT, &args, Some(b"n alternate\n"));
    let diagnostics = String::from_utf8_lossy(&result.stderr);
    assert!(
        diagnostics.contains("second: Warning: Cannot open"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Prepare volume #2"), "{diagnostics}");
    assert_eq!(fs::read(root.join("second")).unwrap(), b"second");
    assert_eq!(
        fs::read(root.join("second.saved/keep")).unwrap(),
        b"directory contents"
    );
    assert_eq!(fs::read(root.join("first.saved")).unwrap(), b"first");
    assert_eq!(
        fs::read(root.join("alternate.saved")).unwrap(),
        b"alternate"
    );
    let read = [
        "-xOM",
        "-b2",
        "-f",
        "first",
        "-f",
        "alternate",
        "-f",
        "third",
        "-f",
        "fourth",
    ];
    assert_eq!(ok(root, XCT, &read, None).stdout, [37; 4000]);
}

#[test]
fn volume_writer_does_not_reopen_an_input_or_an_earlier_output() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let contents = vec![0x51; 8192];
    fs::write(root.join("source"), &contents).unwrap();
    for (path, message) in [
        ("source", "is also a backup input"),
        ("first", "would overwrite an earlier volume"),
    ] {
        let script = format!("printf '%s\\n' {path} >&\"$TAR_FD\"");
        let failed = cmd(
            root,
            XCT,
            &[
                "-c", "-b", "2", "-L", "1", "-f", "first", "-F", &script, "source",
            ],
            None,
        );
        assert_eq!(failed.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&failed.stderr).contains(message));
        assert_eq!(fs::read(root.join("source")).unwrap(), contents);
        assert_eq!(fs::metadata(root.join("first")).unwrap().len(), 1024);
    }
    let failed = cmd(
        root,
        XCT,
        &["-c", "-M", "-z", "-f", "compressed", "source"],
        None,
    );
    assert_eq!(failed.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&failed.stderr)
            .contains("Cannot use multi-volume compressed archives")
    );
    assert!(!root.join("compressed").exists());
}

#[test]
fn gnu_tar_pax_header_templates_and_reproducible_output() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar PAX header option differential test");
        return;
    }
    fs::create_dir(root.join("folder")).unwrap();
    fs::write(root.join("folder/data"), b"archive data").unwrap();
    set_file_mtime(root.join("folder/data"), FileTime::from_unix_time(100, 0)).unwrap();
    let reproducible = "--pax-option=delete=atime,delete=ctime";
    for exe in ["tar", XCT] {
        let single = ok(root, exe, &["-cf", "-", reproducible, "folder/data"], None).stdout;
        // With integral mtime and no generated atime/ctime, neither a local
        // nor a global extension is necessary.
        assert_eq!(single[156], b'0');
        assert_eq!(&single[257..263], b"ustar\0");
    }
    set_file_mtime(
        root.join("folder/data"),
        FileTime::from_unix_time(100, 250_000_000),
    )
    .unwrap();
    let option = concat!(
        "--pax-option=delete=atime,delete=ctime,",
        "globexthdr.name=meta/global.%n/%,globexthdr.mtime={@11},",
        "exthdr.name=%d/meta/%f.%%.%n.%q/,exthdr.mtime=22,",
        "uid=51,uid=52,comment=global,mtime:=300,mtime:=400,",
        "xct.note:=local note",
    );
    let args = [
        "-cf",
        "-",
        option,
        "--transform=s|^folder|moved|",
        "folder/data",
    ];
    let gnu = ok(root, "tar", &args, None).stdout;
    let local = ok(root, XCT, &args, None).stdout;
    let inspect = |bytes: &[u8]| {
        let mut out = Vec::new();
        let mut offset = 0;
        while bytes[offset..offset + 512].iter().any(|&byte| byte != 0) {
            let header = tar::Header::from_byte_slice(&bytes[offset..offset + 512]);
            let size = header.entry_size().unwrap() as usize;
            let data = &bytes[offset + 512..offset + 512 + size];
            let name = header.path_bytes().into_owned();
            out.push((
                header.entry_type().as_byte(),
                name,
                header.mtime().unwrap(),
                data.to_vec(),
            ));
            offset += 512 + size.next_multiple_of(512);
        }
        out
    };
    assert_eq!(inspect(&local), inspect(&gnu));
    let records = inspect(&local);
    assert_eq!(records[0].0, b'g');
    assert_eq!(records[0].1, b"meta/global.1/%");
    assert_eq!(records[0].2, 11);
    assert_eq!(records[1].0, b'x');
    assert_eq!(records[1].1, b"folder/meta/data.%.0.%q");
    assert_eq!(records[1].2, 22);
    assert_eq!(records[2].1, b"moved/data");
    assert_eq!(
        ok(root, XCT, &args, None).stdout,
        local,
        "a second run with fixed extension times and no atime/ctime is reproducible"
    );
    let metadata = ok(
        root,
        XCT,
        &["-tvf", "-", "--numeric-owner", "--full-time"],
        Some(&gnu),
    );
    assert!(String::from_utf8_lossy(&metadata.stdout).contains("52/"));
    assert!(String::from_utf8_lossy(&metadata.stdout).contains("1970-01-01 00:05:00 moved/data"));
    let gnu_read = ok(
        root,
        "tar",
        &["-tvf", "-", "--numeric-owner", "--full-time"],
        Some(&local),
    );
    assert_eq!(gnu_read.stdout, metadata.stdout);
    assert!(String::from_utf8_lossy(&gnu_read.stderr).contains("xct.note"));
}

#[test]
fn gnu_tar_pax_read_defaults_per_file_overrides_and_deletion() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar PAX read option differential test");
        return;
    }
    fs::write(root.join("one"), b"first byte stream").unwrap();
    fs::write(root.join("two"), b"second byte stream").unwrap();
    set_file_mtime(root.join("one"), FileTime::from_unix_time(100, 500_000_000)).unwrap();
    set_file_mtime(root.join("two"), FileTime::from_unix_time(100, 0)).unwrap();
    symlink("one", root.join("symlink")).unwrap();
    let archive = "test.tar";
    ok(
        root,
        "tar",
        &[
            "-cf",
            archive,
            "--pax-option=mtime=300,uid=11,gid=12",
            "one",
            "two",
            "symlink",
        ],
        None,
    );
    for option in [
        "mtime=600,uid=200",
        "delete=mtime,delete=uid",
        "mtime:=600,uid:=200,gid:=300",
        "path:=renamed,linkpath:=relative",
        "delete=mtim?,mtime:={@540}",
        "unknown:=ignored-by-reader",
    ] {
        same_tar_result(
            root,
            &["-tvf", archive, "--numeric-owner", "--pax-option", option],
        );
    }
    for (exe, dir) in [("tar", "gnu-out"), (XCT, "xct-out")] {
        fs::create_dir(root.join(dir)).unwrap();
        ok(
            root,
            exe,
            &[
                "-xf",
                archive,
                "-C",
                dir,
                "--no-same-owner",
                "--pax-option=path:=renamed,mtime:=100.123456789",
                "renamed",
                "--occurrence",
            ],
            None,
        );
        let renamed = root.join(dir).join("renamed");
        assert_eq!(fs::read(&renamed).unwrap(), b"first byte stream");
        assert_eq!(
            xc_core::times::modified(&fs::metadata(&renamed).unwrap()),
            FileTime::from_unix_time(100, 123_456_789),
        );
    }
    ok(
        root,
        "tar",
        &["-cf", "plain.tar", "--format=gnu", "one"],
        None,
    );
    same_tar_result(
        root,
        &[
            "-tvf",
            "plain.tar",
            "--format=gnu",
            "--numeric-owner",
            "--pax-option=path:=renamed,uid:=888,mtime:=0",
            "renamed",
        ],
    );
    for bad in [
        "delete=*",
        "GNU.sparse.major:=0",
        "GNU.volume.label=not-allowed",
        "unknown-keyword",
        "=45",
        "exthdr.mtime=12.5",
    ] {
        same_tar_result(root, &["-tf", archive, "--pax-option", bad]);
    }
    same_tar_result(
        root,
        &[
            "-cf",
            "invalid.tar",
            "--format=gnu",
            "--pax-option=comment=invalid",
            "one",
        ],
    );
    assert!(!root.join("invalid.tar").exists());
    if xattr::set(root.join("one"), "user.fixture", b"attribute").is_ok() {
        for (exe, name) in [("tar", "gnu-attr.tar"), (XCT, "xct-attr.tar")] {
            ok(
                root,
                exe,
                &[
                    "-cf",
                    name,
                    "--xattrs",
                    "--pax-option=delete=SCHILY.xattr.*",
                    "one",
                ],
                None,
            );
            assert!(
                !fs::read(root.join(name))
                    .unwrap()
                    .windows(b"SCHILY.xattr.".len())
                    .any(|part| part == b"SCHILY.xattr.")
            );
        }
        ok(root, XCT, &["-cf", "xct-attr.tar", "--xattrs", "one"], None);
        fs::create_dir(root.join("attr-out")).unwrap();
        ok(
            root,
            XCT,
            &[
                "-xf",
                "xct-attr.tar",
                "--xattrs",
                "--pax-option=delete=SCHILY.xattr.*",
                "-C",
                "attr-out",
            ],
            None,
        );
        assert_eq!(
            xattr::get(root.join("attr-out/one"), "user.fixture").unwrap(),
            None
        );
    }
}

#[test]
fn gnu_tar_global_pax_records_survive_append_and_are_dropped_by_delete() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar global PAX mutation differential test");
        return;
    }
    let mut archive = tar::Builder::new(Vec::new());
    for (global, member, data) in [
        (&b"9 uid=55\n9 gid=99\n"[..], "one", &b"first"[..]),
        (&b"9 uid=66\n9 uid=77\n"[..], "two", &b"second"[..]),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_path("GlobalHeader").unwrap();
        header.set_size(global.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::XGlobalHeader);
        header.set_cksum();
        archive.append(&header, global).unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_path(member).unwrap();
        header.set_size(data.len() as u64);
        header.set_uid(19);
        header.set_gid(20);
        header.set_mtime(100);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        archive.append(&header, data).unwrap();
    }
    let raw = archive.into_inner().unwrap();
    fs::write(root.join("raw.tar"), &raw).unwrap();
    fs::write(root.join("three"), b"appended").unwrap();
    same_tar_result(root, &["-tvf", "raw.tar", "--numeric-owner"]);
    let list = ok(root, XCT, &["-tvf", "raw.tar", "--numeric-owner"], None).stdout;
    assert!(String::from_utf8_lossy(&list).contains("55/99"));
    assert!(String::from_utf8_lossy(&list).contains("66/20"));
    for name in ["one", "two"] {
        fs::write(root.join(name), name).unwrap();
    }
    for (exe, file) in [("tar", "ref.tar"), (XCT, "local.tar")] {
        fs::write(root.join(file), &raw).unwrap();
        ok(
            root,
            exe,
            &["-rf", file, "--pax-option=uid:=123", "three"],
            None,
        );
        same_tar_result(root, &["-tvf", file, "--numeric-owner"]);
        assert_eq!(
            ok(root, XCT, &["-xOf", file, "three"], None).stdout,
            b"appended"
        );
        let bytes = fs::read(root.join(file)).unwrap();
        same_tar_result(root, &["-rf", file, "--pax-option=uid=444", "three"]);
        assert_eq!(fs::read(root.join(file)).unwrap(), bytes);
        ok(root, exe, &["--delete", "-f", file, "one"], None);
        assert_eq!(
            ok(root, "tar", &["-xOf", file, "two"], None).stdout,
            b"second"
        );
        let listing = ok(root, "tar", &["-tvf", file, "--numeric-owner"], None).stdout;
        assert!(String::from_utf8_lossy(&listing).contains("19/20"));
        assert!(
            !fs::read(root.join(file))
                .unwrap()
                .windows(9)
                .any(|bytes| bytes == b"9 uid=66\n")
        );
    }
    assert_eq!(
        ok(root, XCT, &["-tvf", "local.tar", "--numeric-owner"], None).stdout,
        ok(root, "tar", &["-tvf", "ref.tar", "--numeric-owner"], None).stdout,
    );
    for (exe, file) in [("tar", "ref.tar"), (XCT, "local.tar")] {
        ok(
            root,
            exe,
            &[
                "-cf",
                file,
                "-V",
                "Mapped",
                "--pax-option=uid=55",
                "one",
                "two",
            ],
            None,
        );
        ok(
            root,
            exe,
            &[
                "-rf",
                file,
                "-V",
                "Mapped",
                "--pax-option=uid:=123",
                "three",
            ],
            None,
        );
        ok(
            root,
            exe,
            &["--delete", "-f", file, "-V", "Mapped", "one"],
            None,
        );
        same_tar_result(root, &["-tvf", file, "-V", "Mapped", "--numeric-owner"]);
        let listing = ok(root, "tar", &["-tvf", file, "--numeric-owner"], None).stdout;
        let listing = String::from_utf8_lossy(&listing);
        let mut lines = listing.lines();
        assert!(lines.next().unwrap().contains("Mapped--Volume Header--"));
        assert!(lines.next().unwrap().contains("55/"));
        assert!(lines.next().unwrap().contains("123/"));
    }
    for (exe, file) in [("tar", "ref-cat.tar"), (XCT, "local-cat.tar")] {
        ok(root, exe, &["-cf", file, "three"], None);
        ok(root, exe, &["-Af", file, "raw.tar"], None);
        assert_eq!(
            ok(root, XCT, &["-xOf", file, "one", "two"], None).stdout,
            b"firstsecond"
        );
    }
    assert_eq!(
        ok(
            root,
            "tar",
            &["-tvf", "ref-cat.tar", "--numeric-owner"],
            None
        )
        .stdout,
        ok(
            root,
            XCT,
            &["-tvf", "local-cat.tar", "--numeric-owner"],
            None
        )
        .stdout,
    );
    xc_core::times::set_file_mtime(root.join("one"), filetime::FileTime::from_unix_time(100, 0))
        .unwrap();
    for (exe, file) in [("tar", "ref-update.tar"), (XCT, "local-update.tar")] {
        ok(
            root,
            exe,
            &[
                "-cf",
                file,
                "--pax-option=mtime=500,delete=atime,delete=ctime",
                "one",
            ],
            None,
        );
        xc_core::times::set_file_mtime(
            root.join("one"),
            filetime::FileTime::from_unix_time(200, 0),
        )
        .unwrap();
        ok(root, exe, &["-uf", file, "one"], None);
        assert_eq!(ok(root, XCT, &["-tf", file], None).stdout, b"one\n");
    }
}

#[test]
fn gnu_tar_pax_header_options_apply_to_volume_prefixes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar PAX volume header option differential test");
        return;
    }
    let data = vec![25u8; 10_800];
    fs::write(root.join("payload"), &data).unwrap();
    let volumes = (1..=10)
        .map(|i| format!("part-{i}.tar"))
        .collect::<Vec<_>>();
    let tape = volumes
        .iter()
        .flat_map(|volume| ["-f", volume.as_str()])
        .collect::<Vec<_>>();
    let settings = "--pax-option=globexthdr.name=global/%n,exthdr.name=extended/%f,globexthdr.mtime=10,uid=511,uid:=512";
    for (writer, reader) in [(XCT, "tar"), ("tar", XCT), (XCT, XCT)] {
        let rename = writer == XCT && reader == XCT;
        let mut args = vec!["-c", "-L4", "-b8", "-V", "Metadata", settings];
        if rename {
            args.push("--pax-option=path:=stored");
        }
        args.extend_from_slice(&tape);
        args.push("payload");
        ok(root, writer, &args, None);
        let second = fs::read(root.join(&volumes[1])).unwrap();
        let header = tar::Header::from_byte_slice(&second[..512]);
        assert_eq!(header.path_bytes(), b"global/2".as_slice());
        assert_eq!(header.mtime().unwrap(), 10);
        let pax = &second[512..512 + header.entry_size().unwrap() as usize];
        let first = fs::read(root.join(&volumes[0])).unwrap();
        assert!(first.windows(11).any(|bytes| bytes == b"11 uid=511\n"));
        assert!(!pax.windows(11).any(|bytes| bytes == b"11 uid=511\n"));
        assert!(pax.windows(11).any(|bytes| bytes == b"11 uid=512\n"));
        let mut args = vec!["-xOM", "-b8", "-V", "Metadata"];
        args.extend_from_slice(&tape);
        assert_eq!(ok(root, reader, &args, None).stdout, data);
        for volume in &volumes {
            let _ = fs::remove_file(root.join(volume));
        }
    }
}

#[test]
fn gnu_tar_archive_labels_and_guards() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar label differential test");
        return;
    }
    fs::write(root.join("member"), b"payload").unwrap();
    fs::write(root.join("empty-list"), b"").unwrap();
    for format in ["gnu", "posix"] {
        for (writer, archive) in [(XCT, "local.tar"), ("tar", "reference.tar")] {
            let options = [
                "-cvvf",
                archive,
                "--format",
                format,
                "-V",
                "build/nightly",
                "member",
            ];
            let creation = ok(root, writer, &options, None);
            if format == "gnu" {
                let listing = String::from_utf8(creation.stdout).unwrap();
                assert!(listing.starts_with("V--------- 0/0               0 1970-01-01 00:00 build/nightly--Volume Header--\n"), "{listing}");
            } else {
                assert!(!creation.stdout.windows(7).any(|part| part == b"--Volum"));
            }
            let bytes = fs::read(root.join(archive)).unwrap();
            assert_eq!(bytes.len() % (20 * 512), 0);
            assert_eq!(bytes[156], if format == "gnu" { b'V' } else { b'g' });
            for extra in [
                &[][..],
                &["-v"],
                &["-vv", "build/nightly"],
                &["build/nightly", "other"],
                &["-v", "other", "none"],
                &["-v", "other", "build/nightly"],
                &["--wildcards", "build/*"],
                &["--no-anchored", "nightly"],
                &["--ignore-case", "BUILD/NIGHTLY"],
                &["--wildcards", "missing*"],
                &["missing*"],
                &["-V", "build/*"],
                &["-V", "wrong"],
                &["--wildcards", "--no-anchored", "nigh*"],
            ] {
                let mut args = vec!["--test-label", "-f", archive];
                args.extend_from_slice(extra);
                same_tar_result(root, &args);
            }
            for extra in [
                &[][..],
                &["-v"],
                &["member"],
                &["-v", "build/nightly"],
                &["--exclude=build/*"],
                &["-v", "missing"],
                &["-V", "build/*"],
                &["-V", "no-match"],
            ] {
                let mut args = vec!["-tf", archive];
                args.extend_from_slice(extra);
                same_tar_result(root, &args);
            }
            same_tar_result(root, &["-df", archive, "-V", "build/*"]);
            for (tool, output) in [("tar", "ref-out"), (XCT, "local-out")] {
                fs::create_dir(root.join(output)).unwrap();
                let denied = cmd(
                    root,
                    tool,
                    &["-xf", archive, "-C", output, "-V", "no-match"],
                    None,
                );
                assert_eq!(denied.status.code(), Some(2));
                assert!(fs::read_dir(root.join(output)).unwrap().next().is_none());
                ok(
                    root,
                    tool,
                    &["-xf", archive, "-C", output, "-V", "build/*"],
                    None,
                );
                assert_eq!(
                    fs::read(root.join(output).join("member")).unwrap(),
                    b"payload"
                );
                assert!(!root.join(output).join("build").exists());
                fs::remove_dir_all(root.join(output)).unwrap();
            }
        }
        ok(
            root,
            XCT,
            &["-cf", "blank.tar", "--format", format, "-V", "", "member"],
            None,
        );
        same_tar_result(root, &["--test-label", "-vf", "blank.tar"]);
        same_tar_result(root, &["-tf", "blank.tar", "--label="]);
        ok(
            root,
            XCT,
            &[
                "-cf",
                "empty.tar",
                "--format",
                format,
                "-V",
                "label-only",
                "-T",
                "empty-list",
            ],
            None,
        );
        same_tar_result(root, &["--test-label", "-vf", "empty.tar"]);
        same_tar_result(root, &["-tf", "empty.tar"]);
    }
    ok(root, XCT, &["-cf", "plain.tar", "member"], None);
    for extra in [
        &[][..],
        &["missing"],
        &["-v", "missing*"],
        &["-V", "required"],
    ] {
        let mut args = vec!["--test-label", "-f", "plain.tar"];
        args.extend_from_slice(extra);
        same_tar_result(root, &args);
    }
    for args in [
        &["--test-label", "-f", "not-created"][..],
        &["--test-label", "-f", "empty-list"],
        &[
            "-cf",
            "unsupported.tar",
            "--format=ustar",
            "-V",
            "check",
            "member",
        ],
        &["--test-label", "-c", "-f", "unsupported.tar"],
        &["--test-label", "--occurrence", "-f", "plain.tar", "member"],
        &["--test-label", "--starting-file=member", "-f", "plain.tar"],
    ] {
        same_tar_result(root, args);
    }
    let oversized = "x".repeat(100);
    same_tar_result(root, &["-cf", "too-long.tar", "-V", &oversized, "member"]);
    same_tar_result(
        root,
        &[
            "-cM",
            "-f",
            "too-long.tar",
            "-V",
            &oversized[..82],
            "member",
        ],
    );
    assert!(!root.join("too-long.tar").exists());
}

#[test]
fn gnu_tar_label_checks_guard_mutation_and_verification() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar label mutation differential test");
        return;
    }
    for name in ["one", "two"] {
        fs::write(root.join(name), name).unwrap();
    }
    for format in ["gnu", "posix"] {
        same_tar_result(
            root,
            &[
                "-cvWf",
                "verify.tar",
                "--format",
                format,
                "-V",
                "release",
                "one",
            ],
        );
        for guard in [false, true] {
            for (exe, archive) in [("tar", "gnu.tar"), (XCT, "xct.tar")] {
                ok(
                    root,
                    exe,
                    &["-cf", archive, "--format", format, "-V", "release", "one"],
                    None,
                );
                let before = fs::read(root.join(archive)).unwrap();
                let wrong = cmd(root, exe, &["-rf", archive, "-V", "wrong", "two"], None);
                assert_eq!(wrong.status.code(), Some(2));
                assert_eq!(fs::read(root.join(archive)).unwrap(), before);
                ok(root, exe, &["-rf", archive, "-V", "release", "two"], None);
                assert_eq!(
                    ok(root, "tar", &["-tf", archive], None).stdout,
                    b"release\none\ntwo\n"
                );
                let mut args = vec!["--delete", "-f", archive, "one"];
                if guard {
                    args.extend(["-V", "release"]);
                }
                ok(root, exe, &args, None);
            }
            for option in ["--test-label", "-t"] {
                assert_eq!(
                    ok(root, XCT, &[option, "-f", "xct.tar"], None).stdout,
                    ok(root, "tar", &[option, "-f", "gnu.tar"], None).stdout,
                );
            }
        }
    }
}

#[test]
fn xct_test_label_stops_after_headers_even_on_open_input() {
    use std::time::{Duration, Instant};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let bytes = (0..700_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs::write(root.join("payload"), bytes).unwrap();
    for format in ["gnu", "posix"] {
        let args = [
            "-cf", "full.tar", "--format", format, "-V", "Fast", "payload",
        ];
        ok(root, XCT, &args, None);
        let archive = fs::read(root.join("full.tar")).unwrap();
        let mut limit = 0;
        loop {
            let header = tar::Header::from_byte_slice(&archive[limit..limit + 512]);
            limit += 512;
            if matches!(header.entry_type().as_byte(), b'g' | b'x') {
                limit += header.entry_size().unwrap().next_multiple_of(512) as usize;
            } else {
                break;
            }
        }
        let mut child = Command::new(XCT)
            .args(["--test-label", "-f", "-"])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&archive[..limit]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                drop(stdin);
                child.kill().ok();
                let _ = child.wait();
                panic!("--test-label waited for the {format} archive payload");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout, b"Fast\n");
        ok(
            root,
            XCT,
            &[
                "-zcf",
                "full.tar.gz",
                "--format",
                format,
                "-V",
                "Fast",
                "payload",
            ],
            None,
        );
        assert_eq!(
            ok(root, XCT, &["--test-label", "-f", "full.tar.gz"], None).stdout,
            b"Fast\n"
        );
        if present("gzip") {
            assert_eq!(
                ok(
                    root,
                    XCT,
                    &["--test-label", "-I", "gzip", "-f", "full.tar.gz"],
                    None
                )
                .stdout,
                b"Fast\n"
            );
        }
        assert_eq!(
            ok(
                root,
                XCT,
                &["-xOzf", "full.tar.gz", "-V", "Fast", "payload"],
                None
            )
            .stdout
            .len(),
            700_000
        );
    }
}

#[test]
fn gnu_tar_numbered_labels_are_written_and_checked_across_volumes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar labeled volume writer differential test");
        return;
    }
    let bytes = b"spans named media\n".repeat(600);
    fs::write(root.join("body"), &bytes).unwrap();
    let archive_names = (1..=10)
        .map(|n| format!("volume-{n}.tar"))
        .collect::<Vec<_>>();
    let tape = archive_names
        .iter()
        .flat_map(|name| ["-f", name.as_str()])
        .collect::<Vec<_>>();
    for format in ["gnu", "posix"] {
        for (writer, reader) in [(XCT, "tar"), ("tar", XCT)] {
            let mut create = vec!["-c", "-b8", "-L4", "-V", "Offline", "--format", format];
            create.extend_from_slice(&tape);
            create.push("body");
            ok(root, writer, &create, None);
            let mut list = vec!["-tM", "-b8", "-V", "Offline"];
            list.extend_from_slice(&tape);
            assert_eq!(
                ok(root, reader, &list, None).stdout,
                b"Offline Volume 1\nbody\n"
            );
            let mut extract = vec!["-xOM", "-b8", "-V", "Offline"];
            extract.extend_from_slice(&tape);
            assert_eq!(ok(root, reader, &extract, None).stdout, bytes);
            assert_eq!(
                ok(
                    root,
                    reader,
                    &[
                        "--test-label",
                        "-M",
                        "-f",
                        &archive_names[0],
                        "-V",
                        "Offline"
                    ],
                    None
                )
                .stdout,
                b"Offline Volume 1\n",
            );
            ok(
                root,
                reader,
                &["--test-label", "-M", "-f", &archive_names[0], "Offline"],
                None,
            );
            let mut second = fs::read(root.join(&archive_names[1])).unwrap();
            if format == "gnu" {
                let mut header = tar::Header::from_byte_slice(&second[..512]).clone();
                header.as_old_mut().name[..7].copy_from_slice(b"Invalid");
                header.set_cksum();
                second[..512].copy_from_slice(header.as_bytes());
            } else {
                let index = second
                    .windows(7)
                    .position(|bytes| bytes == b"Offline")
                    .unwrap();
                second[index..index + 7].copy_from_slice(b"Invalid");
            }
            fs::write(root.join(&archive_names[1]), second).unwrap();
            let rejected = cmd(root, XCT, &extract, None);
            assert_eq!(rejected.status.code(), Some(2));
            assert!(
                String::from_utf8_lossy(&rejected.stderr).contains("Invalid Volume 2"),
                "{rejected:?}"
            );
            for name in &archive_names {
                let _ = fs::remove_file(root.join(name));
            }
        }
    }
}

#[test]
fn xct_reads_a_pax_labelled_volume_at_the_end_marker_boundary() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar PAX end-of-archive boundary fixture");
        return;
    }
    let data = vec![0x4a; 1024];
    fs::write(root.join("payload"), &data).unwrap();
    let tape = [
        "-b8",
        "-f",
        "first.tar",
        "-f",
        "second.tar",
        "-f",
        "extra.tar",
    ];
    for writer in ["tar", XCT] {
        let mut args = vec!["-c", "--format=pax", "-L4", "-V", "Tail"];
        args.extend_from_slice(&tape);
        args.push("payload");
        ok(root, writer, &args, None);
        let second = fs::read(root.join("second.tar")).unwrap();
        assert_eq!(second[156], b'g');
        assert!(second.windows(13).any(|bytes| bytes == b"Tail Volume 2"));
        assert!(second[1024..].iter().all(|&byte| byte == 0));
        let mut read = vec!["-xOM", "-V", "Tail"];
        read.extend_from_slice(&tape);
        assert_eq!(ok(root, XCT, &read, None).stdout, data);
    }
}

#[test]
fn gnu_tar_labelled_volumes_are_read_without_extracting_the_label() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar labelled volumes");
        return;
    }
    let bytes = vec![17; 6500];
    fs::write(root.join("payload"), &bytes).unwrap();
    for format in ["gnu", "pax"] {
        let files: Vec<_> = (0..9).map(|n| format!("{format}-{n}")).collect();
        let tape: Vec<_> = files.iter().flat_map(|p| ["-f", p.as_str()]).collect();
        let mut args = vec!["-c", "-b8", "-L4", "-V", "Backup", "-H", format];
        args.extend_from_slice(&tape);
        args.push("payload");
        ok(root, "tar", &args, None);
        let mut args = vec!["-tvM", "-b8"];
        args.extend_from_slice(&tape);
        assert_eq!(
            ok(root, XCT, &args, None).stdout,
            ok(root, "tar", &args, None).stdout
        );
        let dest = format!("{format}-restored");
        fs::create_dir(root.join(&dest)).unwrap();
        args[0] = "-xM";
        args.extend(["-C", &dest]);
        ok(root, XCT, &args, None);
        assert_eq!(fs::read(root.join(&dest).join("payload")).unwrap(), bytes);
        assert!(!root.join(&dest).join("Backup Volume 1").exists());

        ok(
            root,
            "tar",
            &["-cf", "single.tar", "-H", format, "-V", "Backup", "payload"],
            None,
        );
        assert_eq!(
            ok(root, XC, &["list", "single.tar"], None).stdout,
            b"payload\n"
        );
    }
}

#[test]
fn archive_volume_prompts_can_select_a_new_regular_file() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let bytes = vec![0x47; 1900];
    fs::write(root.join("file"), &bytes).unwrap();
    let answers = b"n second\nn third\n";
    let write = ok(
        root,
        XCT,
        &["-c", "-b", "3", "-L1536c", "-f", "first", "file"],
        Some(answers),
    );
    assert!(String::from_utf8_lossy(&write.stderr).contains("Prepare volume #2"));
    assert_eq!(fs::metadata(root.join("first")).unwrap().len(), 1536);
    assert_eq!(fs::metadata(root.join("second")).unwrap().len(), 1536);
    assert_eq!(
        ok(root, XCT, &["-xOM", "-b3", "-f", "first"], Some(answers)).stdout,
        bytes
    );
}

#[test]
fn gnu_tar_volume_menu_restricts_only_the_subshell() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let bytes = vec![0x47; 1900];
    fs::write(root.join("source"), &bytes).unwrap();
    fs::write(
        root.join("fake-shell"),
        b"#!/bin/sh\nprintf '%s\\n' \"$*\" >> shell-log\nprintf 'shell returned\\n' >&2\nexit 37\n",
    )
    .unwrap();
    fs::set_permissions(root.join("fake-shell"), fs::Permissions::from_mode(0o700)).unwrap();
    let invoke = |exe: &str, args: &[&str], defaults: &str, answers: &[u8]| {
        let mut command = Command::new(exe);
        command
            .args(args)
            .current_dir(root)
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("SHELL", root.join("fake-shell"))
            .env("TAR_OPTIONS", defaults);
        let output = run_command(command, Some(answers));
        let log = match fs::read(root.join("shell-log")) {
            Ok(log) => {
                fs::remove_file(root.join("shell-log")).unwrap();
                log
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("{error}"),
        };
        (output, log)
    };
    let answers = b"?\n!\nn\nn\t second \nnthird\n";
    let create = ["-c", "-b3", "-L1536c", "-f", "first's part", "source"];
    let read = ["-xOM", "-b3", "-f", "first's part"];
    let cases = [
        (create.as_slice(), "", answers.as_slice(), true, 0),
        (&read, "", answers, true, 0),
        (&read, "--restrict", answers, false, 0),
        (
            &["--restrict", "-xOM", "-b3", "-f", "first's part"],
            "",
            answers,
            false,
            0,
        ),
        (&read, "--restrict", b"q\n", false, 2),
        (&read, "--restrict", b"", false, 2),
        (
            &["-c", "-b3", "-L1536c", "-f", "partial", "source"],
            "--restrict",
            b"",
            false,
            2,
        ),
        (
            &["-c", "-b3", "-L1", "-f", "too-small", "source"],
            "",
            b"",
            false,
            2,
        ),
    ];
    for (args, defaults, answers, shell, status) in cases {
        let (want, want_log) = invoke("tar", args, defaults, answers);
        let (got, got_log) = invoke(XCT, args, defaults, answers);
        assert_same_tar_output(&want, &got, args);
        assert_eq!(got.status.code(), Some(status));
        let expected: &[u8] = if shell { b"-i\n" } else { b"" };
        assert_eq!(want_log, expected);
        assert_eq!(got_log, expected);
        if status == 0 && args.contains(&"-xOM") {
            assert_eq!(got.stdout, bytes);
        }
    }
    assert!(!root.join("too-small").exists());
}

fn remote_test_transport(root: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;

    if !gnu_tar(root) {
        return None;
    }
    let defaults = ok(root, "tar", &["--show-defaults"], None);
    let defaults = String::from_utf8(defaults.stdout).unwrap();
    let server = defaults
        .split_ascii_whitespace()
        .find_map(|word| word.strip_prefix("--rmt-command="))
        .filter(|path| Path::new(path).is_file())
        .or_else(|| {
            ["/usr/sbin/rmt-tar", "/usr/lib/tar/rmt", "/etc/rmt"]
                .into_iter()
                .find(|path| Path::new(path).is_file())
        });
    let Some(server) = server else {
        eprintln!("skipping GNU tar remote archive exchange: rmt server not installed");
        return None;
    };
    fs::write(
        root.join("transport"),
        br#"#!/bin/sh
[ "$1" = localhost ] || exit 94
[ "$2" = -l ] || exit 95
[ "$3" = archiver ] || exit 96
[ "$#" = 4 ] || exit 97
if [ -n "$RMT_TEST_LOG" ]; then
    exec "$4" --debug=10 --debug-file="$RMT_TEST_LOG"
fi
exec "$4"
"#,
    )
    .unwrap();
    fs::set_permissions(root.join("transport"), fs::Permissions::from_mode(0o700)).unwrap();
    Some(server.to_owned())
}

#[test]
fn gnu_tar_remote_regular_archives_interoperate() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    let source = b"the remote path contains spaces\n".repeat(2048);
    fs::write(root.join("source"), &source).unwrap();
    let default_args = ["--rsh-command=./transport", "--rmt-command", &server];
    for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
        for (flag, name) in [
            ("", "plain"),
            ("-z", "gzip"),
            ("-j", "bzip"),
            ("-J", "xz"),
            ("--zstd", "zstd"),
        ] {
            let remote = format!(
                "archiver@localhost:archive {name} from {}",
                if writer == "tar" { "tar" } else { "xct" }
            );
            let mut args = default_args.to_vec();
            args.extend(["-cf", &remote, "-V", "backup"]);
            if !flag.is_empty() {
                args.push(flag);
            }
            args.push("source");
            ok(root, writer, &args, None);
            let mut args = default_args.to_vec();
            args.extend(["-xOf", &remote]);
            assert_eq!(ok(root, reader, &args, None).stdout, source);
            let mut args = default_args.to_vec();
            args.extend(["-df", &remote, "source"]);
            ok(root, reader, &args, None);
            let mut args = default_args.to_vec();
            args.extend(["--test-label", "-f", &remote, "backup"]);
            ok(root, reader, &args, None);
        }
    }
    for exe in ["tar", XCT] {
        // Transport overrides never run for an explicitly local archive.
        let args = [
            "--rsh-command=/missing",
            "--rmt-command=/missing",
            "--force-local",
            "-cf",
            "host:local",
            "source",
        ];
        ok(root, exe, &args, None);
        assert_eq!(
            ok(root, exe, &["--force-local", "-tf", "host:local"], None).stdout,
            b"source\n"
        );
    }
    same_tar_result(
        root,
        &[
            "--rsh-command=./transport",
            "--rmt-command",
            &server,
            "-tf",
            "archiver@localhost:missing",
        ],
    );
    let read = |flags: &[&str], log: &str| {
        let out = Command::new(XCT)
            .args(default_args)
            .args(flags)
            .args(["-tf", "archiver@localhost:archive plain from tar"])
            .env("RMT_TEST_LOG", log)
            .env_remove("TAR_OPTIONS")
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"backup\nsource\n");
        fs::read_to_string(root.join(log)).unwrap()
    };
    let seek = read(&["-n"], "seek.log");
    let stream = read(&["-n", "--no-seek"], "stream.log");
    assert!(seek.lines().any(|line| line == "C: L2"), "{seek}");
    assert!(
        seek.lines().filter(|&line| line == "C: L0").count() >= 2,
        "{seek}"
    );
    assert!(
        !stream.lines().any(|line| line.starts_with("C: L")),
        "{stream}"
    );
}

#[test]
fn gnu_tar_remote_external_filters_interoperate() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !present("gzip") {
        eprintln!("skipping remote external gzip exchange: gzip not installed");
        return;
    }
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    let mut bits = 0x9e3779b9u32;
    let payload = (0..648_517)
        .map(|_| {
            bits ^= bits << 13;
            bits ^= bits >> 17;
            bits ^= bits << 5;
            bits as u8
        })
        .collect::<Vec<_>>();
    fs::write(root.join("source"), &payload).unwrap();
    fs::write(
        root.join("filter with spaces"),
        br#"#!/bin/sh
[ "$1" = "one argument" ] || exit 51
shift
if [ "$#" -eq 0 ]; then
    exec gzip -1 -n
fi
[ "$#" -eq 1 ] && [ "$1" = -d ] || exit 52
exec gzip -d
"#,
    )
    .unwrap();
    fs::set_permissions(
        root.join("filter with spaces"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let transport = ["--rsh-command=./transport", "--rmt-command", &server, "-b7"];
    let filter = ["-I", "'./filter with spaces' 'one argument'"];
    for (n, (writer, reader)) in [("tar", XCT), (XCT, "tar")].into_iter().enumerate() {
        let path = format!("external-{n}");
        let remote = format!("archiver@localhost:{path}");
        let mut args = transport.to_vec();
        args.extend(filter);
        args.extend(["-cf", &remote, "-V", "External", "source"]);
        ok(root, writer, &args, None);
        let length = fs::metadata(root.join(&path)).unwrap().len();
        assert!(length > 600_000 && length % (7 * 512) == 0);

        let mut args = transport.to_vec();
        args.extend(filter);
        args.extend(["-xOf", &remote, "source"]);
        assert_eq!(ok(root, reader, &args, None).stdout, payload);
        let mut args = transport.to_vec();
        args.extend(["-tf", &remote]);
        assert_eq!(ok(root, reader, &args, None).stdout, b"External\nsource\n");
        let mut args = transport.to_vec();
        args.extend(filter);
        args.extend(["--test-label", "-f", &remote, "External"]);
        ok(root, reader, &args, None);
    }

    // Creating with a shell pipeline still uses the same parser and pipes
    // as the local -I option. A filter error must not consume the source.
    let mut args = transport.to_vec();
    args.extend([
        "-I",
        "cat | gzip -1",
        "-cf",
        "archiver@localhost:shell-pipeline",
        "source",
    ]);
    ok(root, XCT, &args, None);
    let mut args = transport.to_vec();
    args.extend(["-xOf", "archiver@localhost:shell-pipeline", "source"]);
    assert_eq!(ok(root, "tar", &args, None).stdout, payload);
    for mode in ["-cf", "-tf"] {
        let mut args = transport.to_vec();
        args.extend(["-I", "sh -c 'cat >/dev/null; exit 9'", mode]);
        args.extend(if mode == "-cf" {
            ["archiver@localhost:failed", "--remove-files", "source"].as_slice()
        } else {
            ["archiver@localhost:external-0"].as_slice()
        });
        let output = cmd(root, XCT, &args, None);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Child returned status 9"),
            "{output:?}"
        );
        assert_eq!(fs::read(root.join("source")).unwrap(), payload);
    }
}

#[test]
fn gnu_tar_remote_legacy_filters_interoperate() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    let source = b"legacy remote compression\n".repeat(14_000);
    fs::write(root.join("source"), &source).unwrap();
    let transport = ["--rsh-command=./transport", "--rmt-command", &server, "-b4"];
    for (helper, flag) in [
        ("compress", "-Z"),
        ("lzip", "--lzip"),
        ("lzma", "--lzma"),
        ("lzop", "--lzop"),
    ] {
        if !present(helper) {
            eprintln!("skipping remote {flag}: {helper} is not installed");
            continue;
        }
        for (n, (writer, reader)) in [("tar", XCT), (XCT, "tar")].into_iter().enumerate() {
            let remote = format!("archiver@localhost:legacy-{helper}-{n}");
            let mut args = transport.to_vec();
            args.extend([flag, "-cf", &remote, "source"]);
            ok(root, writer, &args, None);
            let mut args = transport.to_vec();
            args.extend([flag, "-xOf", &remote, "source"]);
            assert_eq!(ok(root, reader, &args, None).stdout, source);
            let mut args = transport.to_vec();
            args.extend(["-tf", &remote]);
            assert_eq!(ok(root, reader, &args, None).stdout, b"source\n");
        }
    }
}

#[test]
fn xct_remote_filter_starts_writing_and_cancels_an_open_prefix_read() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !present("python3") {
        return;
    }
    fs::write(root.join("payload"), vec![0x44; 1_000_000]).unwrap();
    fs::write(
        root.join("transport"),
        b"#!/bin/sh\nexec python3 ./gate-peer.py \"$2\"\n",
    )
    .unwrap();
    fs::set_permissions(root.join("transport"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        root.join("gate-peer.py"),
        br#"import pathlib, sys, time

inp, out = sys.stdin.buffer, sys.stdout.buffer
mode = sys.argv[1]
def reply(data):
    out.write(data)
    out.flush()

assert inp.readline() == b'Oarchive\n'
assert inp.readline()
with open('recorded.tar', 'wb' if mode == 'write' else 'rb') as archive:
    reply(b'A0\n')
    reads = 0
    for command in inp:
        if command.startswith(b'W'):
            n = int(command[1:])
            data = inp.read(n)
            assert len(data) == n == 1024
            archive.write(data)
            pathlib.Path('received-record').touch()
            reply(b'A%d\n' % n)
        elif command.startswith(b'R'):
            reads += 1
            if reads == 2:
                pathlib.Path('asked-for-next-record').touch()
                for i in range(500):
                    if pathlib.Path('release').exists():
                        break
                    time.sleep(0.02)
            data = archive.read(int(command[1:]))
            reply(b'A%d\n' % len(data) + data)
        elif command == b'C\n':
            reply(b'A0\n')
            break
        else:
            raise RuntimeError(command)
"#,
    )
    .unwrap();
    fs::write(
        root.join("gate-filter.py"),
        br#"import pathlib, shutil, sys, time
inp, out = sys.stdin.buffer, sys.stdout.buffer
def wait(name):
    for i in range(500):
        if pathlib.Path(name).exists():
            return
        time.sleep(0.02)
    raise RuntimeError('missing ' + name)

if sys.argv[1:] == ['-d']:
    wait('asked-for-next-record')
    out.write(inp.read(1024))
    out.flush()
    wait('release')
else:
    out.write(inp.read(1024))
    out.flush()
    wait('received-record')
    shutil.copyfileobj(inp, out)
"#,
    )
    .unwrap();
    let transport = [
        "--rsh-command=./transport",
        "-b2",
        "-I",
        "python3 ./gate-filter.py",
    ];
    let mut args = transport.to_vec();
    args.extend([
        "--rmt-command=write",
        "-cf",
        "localhost:archive",
        "-V",
        "Streaming",
        "payload",
    ]);
    let wrote = Command::new(XCT)
        .args(args)
        .env_remove("TAR_OPTIONS")
        .env("TMPDIR", root.join("unused-temp-directory"))
        .current_dir(root)
        .output()
        .unwrap();
    assert!(wrote.status.success(), "{wrote:?}");
    assert!(!root.join("unused-temp-directory").exists());
    let mut reader = Command::new(XCT)
        .args(transport)
        .args([
            "--rmt-command=read",
            "--test-label",
            "-f",
            "localhost:archive",
        ])
        .env_remove("TAR_OPTIONS")
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let completed = loop {
        if reader.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    fs::write(root.join("release"), []).unwrap();
    if !completed {
        let _ = reader.kill();
    }
    let read = reader.wait_with_output().unwrap();
    assert!(root.join("asked-for-next-record").exists());
    assert!(completed, "label reader waited for more RMT data: {read:?}");
    assert!(read.status.success(), "{read:?}");
    assert_eq!(read.stdout, b"Streaming\n");
}

#[test]
fn gnu_tar_remote_mutations_exchange_seekable_archives() {
    use filetime::FileTime;
    use xc_core::times::set_file_mtime;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    let large: Vec<u8> = (1..=255).cycle().take(177_777).collect();
    for (name, data) in [
        ("a", &b"original\n"[..]),
        ("drop-small", &b"short\n"[..]),
        ("keep-large", large.as_slice()),
        ("drop-large", &large[..95173]),
        ("tail", &b"tail\n"[..]),
        ("added", &b"new member\n"[..]),
    ] {
        fs::write(root.join(name), data).unwrap();
        set_file_mtime(root.join(name), FileTime::from_unix_time(100, 0)).unwrap();
    }
    ok(
        root,
        "tar",
        &[
            "-b4",
            "-cf",
            "seed.tar",
            "a",
            "drop-small",
            "keep-large",
            "drop-large",
            "tail",
        ],
        None,
    );
    let transport = [
        "--rsh-command=./transport",
        "--rmt-command",
        &server,
        "-b4",
        "-f",
    ];
    let targets = ["archiver@localhost:gnu.tar", "archiver@localhost:xct.tar"];
    for name in ["gnu.tar", "xct.tar"] {
        fs::copy(root.join("seed.tar"), root.join(name)).unwrap();
    }
    let execute = |cli, target, options: &[&str], names: &[&str]| {
        let mut args = options.to_vec();
        args.extend(transport);
        args.push(target);
        args.extend(names);
        cmd(root, cli, &args, None)
    };
    let compare = |options: &[&str], names: &[&str]| {
        let want = execute("tar", targets[0], options, names);
        let got = execute(XCT, targets[1], options, names);
        assert_same_tar_output(&want, &got, options);
        got
    };
    assert!(
        compare(
            &["-rWvR", "--checkpoint=8", "--checkpoint-action=echo=%s %u"],
            &["added"]
        )
        .status
        .success()
    );
    let retained = fs::read(root.join("xct.tar")).unwrap();
    {
        let mut args = vec!["-u"];
        args.extend(transport);
        args.extend([targets[1], "a"]);
        let out = Command::new(XCT)
            .args(&args)
            .current_dir(root)
            .env("LC_ALL", "C")
            .env("RMT_TEST_LOG", "update-wire")
            .env_remove("TAR_OPTIONS")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let log = fs::read_to_string(root.join("update-wire")).unwrap();
        assert!(!log.lines().any(|line| line.starts_with("C: W")), "{log}");
        let read_bytes: usize = log
            .lines()
            .filter_map(|line| line.strip_prefix("C: R"))
            .filter_map(|count| count.parse::<usize>().ok())
            .sum();
        assert!(
            read_bytes < retained.len() / 2,
            "{read_bytes} bytes requested"
        );
    }
    assert_eq!(fs::read(root.join("xct.tar")).unwrap(), retained);
    let forced_check = compare(&["-uWvR"], &["a"]);
    assert!(forced_check.status.success(), "{forced_check:?}");
    assert!(String::from_utf8_lossy(&forced_check.stdout).contains("Verify block"));
    let forced_check = compare(&["-uWvR"], &["a"]);
    assert!(forced_check.status.success(), "{forced_check:?}");
    assert!(String::from_utf8_lossy(&forced_check.stdout).contains("Verify block"));
    fs::write(root.join("a"), b"newer version\n").unwrap();
    set_file_mtime(root.join("a"), FileTime::from_unix_time(200, 0)).unwrap();
    assert!(compare(&["-u"], &["a"]).status.success());
    let original_size = fs::metadata(root.join("xct.tar")).unwrap().len();
    assert!(
        compare(&["--delete"], &["drop-small", "drop-large"])
            .status
            .success()
    );
    assert!(
        compare(&["--delete", "--occurrence=1"], &["a"])
            .status
            .success()
    );
    assert_eq!(
        fs::metadata(root.join("xct.tar")).unwrap().len(),
        original_size
    );
    for target in targets {
        let listed = execute("tar", target, &["-t"], &[]);
        assert!(listed.status.success(), "{listed:?}");
        assert_eq!(listed.stdout, b"keep-large\ntail\nadded\na\n");
        assert_eq!(
            execute(XCT, target, &["-xO"], &["keep-large"]).stdout,
            large
        );
        assert_eq!(
            execute(XCT, target, &["-xO"], &["a"]).stdout,
            b"newer version\n"
        );
    }
    let pruned = fs::read(root.join("xct.tar")).unwrap();
    assert_eq!(compare(&["--delete"], &["absent"]).status.code(), Some(2));
    assert_eq!(fs::read(root.join("xct.tar")).unwrap(), pruned);
    assert!(compare(&["-r"], &["tail"]).status.success());
    assert_eq!(
        compare(&["-t"], &[]).stdout,
        b"keep-large\ntail\nadded\na\ntail\n"
    );

    ok(root, "tar", &["-b4", "-cf", "side1.tar", "added"], None);
    ok(root, "tar", &["-b4", "-cf", "side2.tar", "tail"], None);
    ok(root, "tar", &["-b4", "-cf", "short.tar", "a"], None);
    for target in ["gnu.tar", "xct.tar"] {
        fs::copy(root.join("short.tar"), root.join(target)).unwrap();
    }
    assert!(
        compare(&["-A"], &["side1.tar", "side2.tar"])
            .status
            .success()
    );
    assert_eq!(compare(&["-t"], &[]).stdout, b"a\nadded\n");
    assert_eq!(compare(&["-ti"], &[]).stdout, b"a\nadded\ntail\n");
    assert_eq!(
        fs::read(root.join("gnu.tar")).unwrap(),
        fs::read(root.join("xct.tar")).unwrap()
    );

    let new_archive = "archiver@localhost:created.tar";
    assert!(execute(XCT, new_archive, &["-r"], &["a"]).status.success());
    assert_eq!(execute("tar", new_archive, &["-t"], &[]).stdout, b"a\n");

    let compressed_archive = "archiver@localhost:compressed.tar.gz";
    let compressed = execute("tar", compressed_archive, &["-cz"], &["added"]);
    assert!(compressed.status.success(), "{compressed:?}");
    let contents = fs::read(root.join("compressed.tar.gz")).unwrap();
    for option in ["-r", "-u", "-A", "--delete"] {
        let rejected = execute(XCT, compressed_archive, &[option], &["a"]);
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        assert_eq!(fs::read(root.join("compressed.tar.gz")).unwrap(), contents);
    }
    let broken = fs::read(root.join("seed.tar")).unwrap();
    fs::write(root.join("broken.tar"), &broken[..1536]).unwrap();
    let rejected = execute(XCT, "archiver@localhost:broken.tar", &["-r"], &["a"]);
    assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
    assert_eq!(fs::read(root.join("broken.tar")).unwrap(), &broken[..1536]);
}

#[test]
fn gnu_tar_remote_delete_reports_the_compaction_records() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    fs::write(root.join("first"), b"first").unwrap();
    fs::write(root.join("large"), vec![b'x'; 512 * 19]).unwrap();
    fs::write(root.join("last"), b"last").unwrap();
    ok(
        root,
        "tar",
        &["-cf", "seed", "-b4", "first", "large", "last"],
        None,
    );
    let seed = fs::read(root.join("seed")).unwrap();
    let target = root.join("remote.tar");
    let hook = r#"--checkpoint-action=exec=printf '%s:%s:%s\n' "$TAR_ARCHIVE" "$TAR_SUBCOMMAND" "$TAR_CHECKPOINT""#;
    let flags = [
        "--delete",
        "--rsh-command=./transport",
        "--rmt-command",
        &server,
        "-f",
        "archiver@localhost:remote.tar",
        "-b4",
        "--checkpoint=1",
        "--checkpoint-action=echo=%s %u %T",
        "--totals",
        hook,
    ];
    for args in [
        &["first"][..],
        &["large"][..],
        &["last"][..],
        &["absent"][..],
        &["--no-seek", "last"][..],
        &["--ignore-zeros", "large"][..],
    ] {
        let exercise = |exe| {
            fs::write(&target, &seed).unwrap();
            let output = cmd(root, exe, &[&flags[..], args].concat(), None);
            let image = fs::read(&target).unwrap();
            (output, image)
        };
        let (want, reference) = exercise("tar");
        let (got, authored) = exercise(XCT);
        assert_eq!(got.status.code(), want.status.code(), "{args:?}");
        assert_eq!(got.stdout, want.stdout, "{args:?}");
        assert_eq!(
            checkpoint_totals_without_rates(&got.stderr),
            checkpoint_totals_without_rates(&want.stderr),
            "{args:?}",
        );
        assert!(authored == reference, "{args:?} altered different records");
        assert_eq!(
            authored.len(),
            seed.len(),
            "RMT does not truncate the old tail"
        );
    }
    fs::write(&target, &seed).unwrap();
    let verified = Command::new(XCT)
        .args(flags)
        .args(["-Wv", "first"])
        .env("LC_ALL", "C")
        .env("RMT_TEST_LOG", "delete-wire")
        .env_remove("TAR_OPTIONS")
        .current_dir(root)
        .output()
        .unwrap();
    assert!(verified.status.success(), "{verified:?}");
    let report = String::from_utf8_lossy(&verified.stdout);
    assert!(report.contains("Verify large\n") && report.contains("Verify last\n"));
    let wire = fs::read_to_string(root.join("delete-wire")).unwrap();
    assert_eq!(
        wire.lines().filter(|line| line.starts_with("C: O")).count(),
        1
    );
    assert_eq!(
        wire.lines().filter(|line| line.starts_with("C: C")).count(),
        1
    );
    assert!(wire.lines().any(|line| line.starts_with("C: W")));

    let damaged = &seed[..seed.len() - 1536];
    fs::write(&target, damaged).unwrap();
    let rejected = cmd(root, XCT, &[&flags[..], &["first"]].concat(), None);
    assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
    assert_eq!(fs::read(&target).unwrap(), damaged);
}

#[test]
fn gnu_tar_remote_verify_uses_one_read_write_session() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    fs::write(root.join("a"), b"alpha\n").unwrap();
    fs::write(root.join("b"), b"beta\n").unwrap();
    let mut args = vec![
        "--rsh-command=./transport",
        "--rmt-command",
        &server,
        "-cWvR",
        "-b4",
        "-f",
        "archiver@localhost:verified remote.tar",
        "a",
        "b",
    ];
    same_tar_result(root, &args);
    let run = |exe, log| {
        Command::new(exe)
            .args(&args)
            .env("LC_ALL", "C")
            .env("RMT_TEST_LOG", log)
            .env_remove("TAR_OPTIONS")
            .current_dir(root)
            .output()
            .unwrap()
    };
    let want = run("tar", "gnu-wire");
    let got = run(XCT, "xct-wire");
    assert_same_tar_output(&want, &got, &args);
    assert!(got.status.success());
    assert_eq!(
        got.stdout,
        b"block 0: a\nblock 2: b\nVerify block 9: a\nVerify block 11: b\n"
    );
    let commands = |file| {
        fs::read_to_string(root.join(file))
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("C: ").map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let wire = commands("xct-wire");
    assert_eq!(commands("gnu-wire"), wire);
    assert_eq!(
        wire,
        [
            "Overified remote.tar",
            "66 O_RDWR|O_CREAT",
            "W2048",
            "W2048",
            "I2",
            "1",
            "L0",
            "0",
            "R2048",
            "R2048",
            "C",
        ]
    );
    args.push("--index-file=verify-report");
    let want = ok(root, "tar", &args, None);
    let want_report = fs::read(root.join("verify-report")).unwrap();
    let got = ok(root, XCT, &args, None);
    assert_same_tar_output(&want, &got, &args);
    assert!(got.stdout.is_empty());
    assert_eq!(fs::read(root.join("verify-report")).unwrap(), want_report);

    for action in ["-czWf", "-cMWf"] {
        same_tar_result(root, &[action, "archiver@localhost:unsupported", "a"]);
    }
}

#[test]
fn xct_remote_verify_preserves_sources_when_readback_cannot_be_confirmed() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !present("python3") {
        return;
    }
    fs::write(
        root.join("test-transport"),
        br#"#!/bin/sh
exec python3 ./verify-peer.py "$2"
"#,
    )
    .unwrap();
    fs::set_permissions(
        root.join("test-transport"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(
        root.join("verify-peer.py"),
        br#"import sys

commands = sys.stdin.buffer
replies = sys.stdout.buffer
scenario = sys.argv[1]
def reply(data):
    replies.write(data)
    replies.flush()

assert commands.readline() == b'Oarchive.tar\n'
flags = commands.readline()
assert b'O_RDWR|O_CREAT' in flags
with open('archive.tar', 'w+b') as archive:
    reply(b'A0\n')
    for line in commands:
        with open('verify-log', 'ab') as log:
            log.write(line)
        if line.startswith(b'W'):
            n = int(line[1:])
            data = commands.read(n)
            assert len(data) == n
            archive.write(data)
            reply(b'A%d\n' % n)
        elif line == b'I2\n':
            assert commands.readline() == b'1\n'
            reply(b'E25\nInappropriate ioctl for device\n')
        elif line == b'L0\n':
            assert commands.readline() == b'0\n'
            if scenario == 'unseekable':
                reply(b'E29\nIllegal seek\n')
                continue
            if scenario == 'corrupt':
                archive.seek(512)
                archive.write(b'!')
            if scenario == 'truncated':
                archive.truncate(1024)
            archive.seek(0)
            reply(b'A0\n')
        elif line.startswith(b'R'):
            data = archive.read(int(line[1:]))
            reply(b'A%d\n' % len(data) + data)
        elif line == b'C\n':
            reply(b'E5\nfixture failed to close\n' if scenario == 'bad-close' else b'A0\n')
            break
        else:
            raise AssertionError(line)
"#,
    )
    .unwrap();
    for (scenario, status) in [
        ("corrupt", 1),
        ("truncated", 2),
        ("unseekable", 0),
        ("bad-close", 2),
        ("match", 0),
    ] {
        fs::write(root.join("source"), b"source contents\n").unwrap();
        fs::write(root.join("verify-log"), []).unwrap();
        let args = [
            "--rsh-command=./test-transport",
            "--rmt-command",
            scenario,
            "--remove-files",
            "-cWf",
            "localhost:archive.tar",
            "source",
        ];
        let got = cmd(root, XCT, &args, None);
        assert_eq!(got.status.code(), Some(status), "{scenario}: {got:?}");
        let out = String::from_utf8_lossy(&got.stdout);
        let err = String::from_utf8_lossy(&got.stderr);
        let log = fs::read_to_string(root.join("verify-log")).unwrap();
        assert!(log.starts_with("W10240\nI2\nL0\n"), "{log}");
        assert!(log.ends_with("C\n"), "{log}");
        if scenario == "match" {
            assert!(!root.join("source").exists());
        } else {
            assert_eq!(fs::read(root.join("source")).unwrap(), b"source contents\n");
        }
        match scenario {
            "corrupt" => assert!(out.contains("source: Contents differ"), "{got:?}"),
            "truncated" => assert!(
                err.contains("archive ended before its end markers"),
                "{got:?}"
            ),
            "unseekable" => assert!(
                err.contains("Warning: Cannot seek: Illegal seek"),
                "{got:?}"
            ),
            "bad-close" => assert!(err.contains("fixture failed to close"), "{got:?}"),
            "match" => assert!(got.stdout.is_empty() && got.stderr.is_empty(), "{got:?}"),
            _ => unreachable!(),
        }
    }
    if gnu_tar(root) {
        fs::write(root.join("source"), b"source contents\n").unwrap();
        same_tar_result(
            root,
            &[
                "--rsh-command=./test-transport",
                "--rmt-command",
                "unseekable",
                "-cWf",
                "localhost:archive.tar",
                "source",
            ],
        );
    }
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/old"), b"old state").unwrap();
    ok(
        root,
        XCT,
        &["-cf", "seed.tar", "--listed-incremental=state", "tree"],
        None,
    );
    let previous = fs::read(root.join("state")).unwrap();
    fs::write(root.join("tree/new"), b"new state").unwrap();
    let refused = ok(
        root,
        XCT,
        &[
            "--rsh-command=./test-transport",
            "--rmt-command=unseekable",
            "--listed-incremental=state",
            "-cWf",
            "localhost:archive.tar",
            "tree",
        ],
        None,
    );
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Warning: Cannot seek"));
    assert_eq!(fs::read(root.join("state")).unwrap(), previous);
}

#[test]
#[cfg(target_os = "linux")]
fn linux_tape_mutation_backspaces_actual_records() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("tape.c"),
        include_bytes!("fixtures/linux-tape-shim.c"),
    )
    .unwrap();
    let shim = root.join("tape.so");
    ok(
        root,
        "cc",
        &["-shared", "-fPIC", "-O2", "-o", "tape.so", "tape.c"],
        None,
    );
    symlink("/dev/null", root.join("drive")).unwrap();
    let medium = root.join("medium1.tar");
    let trace = root.join("tape-trace");
    let run = |args: &[&str], extra: &[(&str, &str)], input| {
        fs::write(&trace, []).unwrap();
        let mut command = Command::new(XCT);
        command
            .args(args)
            .env("LD_PRELOAD", &shim)
            .env("XC_TEST_TAPE_RECORD", "2048")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env_remove("TAR_OPTIONS")
            .envs(extra.iter().copied())
            .current_dir(root);
        let output = run_command(command, input);
        (output, fs::read_to_string(&trace).unwrap())
    };
    let first: Vec<_> = (0..1000).map(|index| (index % 143) as u8).collect();
    fs::write(root.join("first"), &first).unwrap();
    fs::write(root.join("second"), b"second").unwrap();
    fs::write(root.join("third"), b"third").unwrap();
    for (fixed_size, count) in [("0", 2), ("1024", 4)] {
        let (output, _) = run(&["-cf", "drive", "-b4", "first"], &[], None);
        assert!(output.status.success(), "{output:?}");
        let edit = [
            ("XC_TEST_TAPE_EDIT", "1"),
            ("XC_TEST_TAPE_FIXED_BLOCK", fixed_size),
            ("XC_TEST_TAPE_FILE_NUMBER", "1"),
        ];
        // The first end marker is the last block in record one. The second
        // is in record two, so both physical records must be backspaced.
        let (output, wire) = run(
            &[
                "-rWvf",
                "drive",
                "-b4",
                "--checkpoint=1",
                "--checkpoint-action=echo=%s %u %T",
                "--totals",
                "second",
            ],
            &edit,
            None,
        );
        assert!(output.status.success(), "{output:?}\n{wire}");
        let recorded = checkpoint_totals_without_rates(&output.stderr);
        assert_eq!(
            recorded,
            "read 1 W: 0\nwrite 2 W: 0\nwrite 3 W: 2048\nread 4 W: 4096\nread 5 W: 4096\nTotal bytes written: 4096",
        );
        assert_eq!(output.stdout, b"second\nVerify first\nVerify second\n");
        assert!(
            wire.contains(&format!(
                "1 read 2048\n1 read 2048\n1 backspace-record {count}\n1 write 2048\n"
            )),
            "{wire}"
        );
        assert_eq!(wire.matches("1 open 2\n").count(), 1);
        assert!(wire.contains("1 rewind 1\n1 space-file 1\n"), "{wire}");
        assert_eq!(
            ok(root, XCT, &["-xOf", "medium1.tar", "first"], None).stdout,
            first
        );
        if gnu_tar(root) {
            same_tar_result(root, &["-tf", "medium1.tar"]);
        }
    }

    let original = fs::read(&medium).unwrap();
    let editing = [("XC_TEST_TAPE_EDIT", "1")];
    let (output, wire) = run(&["-uvf", "drive", "-b4", "second"], &editing, None);
    assert!(
        output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert!(
        !wire.contains("write") && !wire.contains("backspace"),
        "{wire}"
    );
    assert_eq!(fs::read(&medium).unwrap(), original);

    let (output, wire) = run(&["-rvwf", "drive", "-b4", "third"], &editing, Some(b"n\n"));
    assert!(output.status.success(), "{output:?}");
    assert!(
        !wire.contains("write") && !wire.contains("backspace"),
        "{wire}"
    );
    assert_eq!(fs::read(&medium).unwrap(), original);

    let refused = [
        ("XC_TEST_TAPE_EDIT", "1"),
        ("XC_TEST_TAPE_REFUSE_POSITION", "1"),
    ];
    let (output, wire) = run(
        &["-rf", "drive", "-b4", "--remove-files", "third"],
        &refused,
        None,
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("backspacing"));
    assert_eq!(wire.matches("backspace-record").count(), 1);
    assert!(!wire.contains("write") && !wire.contains("seek "), "{wire}");
    assert!(root.join("third").is_file());
    assert_eq!(fs::read(&medium).unwrap(), original);

    fs::write(root.join("second"), b"newer").unwrap();
    xc_core::times::set_file_mtime(
        root.join("second"),
        filetime::FileTime::from_unix_time(2_000_000_000, 0),
    )
    .unwrap();
    let (output, _) = run(&["-uf", "drive", "-b4", "second"], &editing, None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        ok(root, XCT, &["-xOf", "medium1.tar", "second"], None).stdout,
        b"secondnewer"
    );

    ok(root, XCT, &["-cf", "side.tar", "-b4", "third"], None);
    let (output, _) = run(&["-Af", "drive", "-b4", "side.tar"], &editing, None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        ok(root, XCT, &["-tif", "medium1.tar"], None).stdout,
        b"first\nsecond\nsecond\nthird\n"
    );
    if gnu_tar(root) {
        same_tar_result(root, &["-tif", "medium1.tar"]);
    }

    let (output, _) = run(
        &["-cf", "drive", "-b4", "first", "second", "third"],
        &[],
        None,
    );
    assert!(output.status.success(), "{output:?}");
    let original = fs::read(&medium).unwrap();
    let (output, wire) = run(
        &["--delete", "-f", "drive", "-b4", "--totals", "absent"],
        &editing,
        None,
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        !wire.contains("write") && !wire.contains("backspace"),
        "{wire}"
    );
    assert_eq!(fs::read(&medium).unwrap(), original);
    assert!(
        checkpoint_totals_without_rates(&output.stderr)
            .contains("Total bytes read: 6144\nTotal bytes written: 0\nTotal bytes deleted: 0")
    );

    let later_file = [
        ("XC_TEST_TAPE_EDIT", "1"),
        ("XC_TEST_TAPE_FILE_NUMBER", "1"),
    ];
    let wrong_file = [
        ("XC_TEST_TAPE_EDIT", "1"),
        ("XC_TEST_TAPE_FILE_NUMBER", "1"),
        ("XC_TEST_TAPE_WRONG_FILE", "1"),
    ];
    let (output, wire) = run(
        &["--delete", "-f", "drive", "-b4", "first"],
        &wrong_file,
        None,
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}\n{wire}");
    assert!(
        wire.contains("1 rewind 1\n1 space-file 1\n") && !wire.contains("write"),
        "{wire}"
    );
    assert_eq!(fs::read(&medium).unwrap(), original);
    let (output, wire) = run(
        &[
            "--delete",
            "-Wvf",
            "drive",
            "-b4",
            "--checkpoint=1",
            "--checkpoint-action=echo=%s %u %T",
            "--totals",
            "first",
        ],
        &later_file,
        None,
    );
    assert!(output.status.success(), "{output:?}\n{wire}");
    assert_eq!(output.stdout, b"Verify second\nVerify third\n");
    assert_eq!(
        checkpoint_totals_without_rates(&output.stderr),
        concat!(
            "read 1 R: 0,W: 0,D: 0\n",
            "read 2 R: 2048,W: 0,D: 2048\n",
            "read 3 R: 4096,W: 0,D: 4096\n",
            "read 4 R: 6144,W: 0,D: 6144\n",
            "write 5 R: 6144,W: 0,D: 6144\n",
            "write 6 R: 6144,W: 2048,D: 4096\n",
            "read 7 R: 6144,W: 4096,D: 2048\n",
            "read 8 R: 8192,W: 4096,D: 4096\n",
            "Total bytes read: 10240\nTotal bytes written: 4096\nTotal bytes deleted: 6144",
        )
    );
    assert!(
        wire.contains("1 filemark 0\n1 rewind 1\n1 space-file 1\n1 write 2048\n"),
        "{wire}"
    );
    assert_eq!(
        ok(root, XCT, &["-tf", "medium1.tar"], None).stdout,
        b"second\nthird\n"
    );
    assert_eq!(
        ok(root, XCT, &["-xOf", "medium1.tar", "third"], None).stdout,
        b"third"
    );
    if gnu_tar(root) {
        same_tar_result(root, &["-tf", "medium1.tar"]);
    }

    let concatenated = [original, fs::read(root.join("side.tar")).unwrap()].concat();
    fs::write(&medium, &concatenated).unwrap();
    let (output, wire) = run(&["--delete", "-f", "drive", "-b4", "first"], &editing, None);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("unexpected data after end of tape archive")
    );
    assert!(
        !wire.contains("write") && !wire.contains("backspace"),
        "{wire}"
    );
    assert_eq!(fs::read(&medium).unwrap(), concatenated);

    let (output, _) = run(&["-cf", "drive", "-b4", "first"], &[], None);
    assert!(output.status.success(), "{output:?}");
    let mut damaged = fs::read(&medium).unwrap();
    damaged[2048] = b'!';
    fs::write(&medium, &damaged).unwrap();
    let (output, wire) = run(&["-rf", "drive", "-b4", "third"], &editing, None);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing end-of-archive blocks"));
    assert!(
        !wire.contains("write") && !wire.contains("backspace"),
        "{wire}"
    );
    assert_eq!(fs::read(&medium).unwrap(), damaged);
}

#[test]
#[cfg(target_os = "linux")]
fn linux_tape_record_io_and_media_changes() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("tape.c"),
        include_bytes!("fixtures/linux-tape-shim.c"),
    )
    .unwrap();
    let shim = root.join("tape.so");
    ok(
        root,
        "cc",
        &["-shared", "-fPIC", "-O2", "-o", "tape.so", "tape.c"],
        None,
    );
    symlink("/dev/null", root.join("drive")).unwrap();
    let archive = root.join("medium1.tar");
    let trace = root.join("tape-trace");
    let run = |args: &[&str], extra: &[(&str, &str)]| {
        fs::write(&trace, []).unwrap();
        let mut command = Command::new(XCT);
        command
            .args(args)
            .env("LD_PRELOAD", &shim)
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env_remove("TAR_OPTIONS")
            .envs(extra.iter().copied())
            .current_dir(root);
        let output = run_command(command, None);
        (output, fs::read_to_string(&trace).unwrap())
    };
    let completed = |args: &[&str], extra: &[(&str, &str)]| {
        let (output, wire) = run(args, extra);
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{args:?}: {output:?}\n{wire}"
        );
        (output.stdout, wire)
    };
    let payload: Vec<_> = (0..24001).map(|index| (index % 191) as u8).collect();
    fs::write(root.join("payload"), &payload).unwrap();

    let (_, wire) = completed(
        &[
            "-cf",
            "drive",
            "--backup=simple",
            "--label=tape-sample",
            "payload",
        ],
        &[],
    );
    assert_eq!(
        wire,
        "1 open 1\n1 write 10240\n1 write 10240\n1 write 10240\n1 close 0\n"
    );
    assert_eq!(
        fs::read_link(root.join("drive")).unwrap(),
        Path::new("/dev/null")
    );
    assert!(!root.join("drive~").exists());
    assert_eq!(
        completed(&["-tRf", "drive"], &[]).0,
        b"block 0: tape-sample\nblock 1: payload\nblock 49: ** Block of NULs **\n",
    );
    completed(&["--test-label", "-f", "drive", "tape-sample"], &[]);
    let (data, wire) = completed(&["-xO", "-nf", "drive", "payload"], &[]);
    assert_eq!(data, payload);
    assert_eq!(
        wire,
        "1 open 0\n1 read 10240\n1 read 10240\n1 read 10240\n1 read 10240\n1 filemark 0\n1 close 0\n"
    );
    completed(&["-df", "drive"], &[]);
    if gnu_tar(root) {
        assert_eq!(
            ok(root, "tar", &["-xOf", "medium1.tar", "payload"], None).stdout,
            payload
        );
    }

    fs::write(root.join("small-record"), b"short physical record\n").unwrap();
    completed(
        &["-cf", "drive", "--record-size=2k", "small-record"],
        &[("XC_TEST_TAPE_RECORD", "2048")],
    );
    let args = ["-xOvf", "drive", "--record-size=3k"];
    let (output, wire) = run(&args, &[("XC_TEST_TAPE_RECORD", "3072")]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"short physical record\n");
    assert_eq!(
        output.stderr,
        b"xct: Record size = 4 blocks\nsmall-record\n"
    );
    assert_eq!(
        wire,
        "1 open 0\n1 read 3072\n1 read 3072\n1 filemark 0\n1 close 0\n",
    );
    let args = [
        "-xOBvf",
        "drive",
        "--record-size=3k",
        "--warning=no-record-size",
    ];
    let (output, _) = run(&args, &[("XC_TEST_TAPE_RECORD", "3072")]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"short physical record\n");
    assert_eq!(output.stderr, b"small-record\n");

    for flag in ["-z", "-j", "-J", "--zstd"] {
        let (_, wire) = completed(&["-cf", "drive", flag, "payload"], &[]);
        assert!(wire.contains("1 write 10240\n"), "{flag}: {wire}");
        assert_eq!(fs::metadata(&archive).unwrap().len() % 10240, 0);
        assert_eq!(
            completed(&["-xOf", "drive", "payload"], &[]).0,
            payload,
            "{flag}"
        );
    }
    if present("gzip") {
        completed(&["-cf", "drive", "-I", "gzip -1", "payload"], &[]);
        assert_eq!(
            completed(&["-xOf", "drive", "-I", "gzip", "payload"], &[]).0,
            payload
        );
    }

    let (verify, wire) = completed(&["-cWvf", "drive", "payload"], &[]);
    assert_eq!(verify, b"payload\nVerify payload\n");
    assert_eq!(wire.matches("1 open 2\n").count(), 1);
    assert!(
        wire.contains("1 write 10240\n1 rewind 1\n1 read 10240\n"),
        "{wire}"
    );
    assert!(wire.ends_with("1 close 0\n"), "{wire}");

    let (verify, wire) = completed(
        &["-cWvf", "drive", "payload"],
        &[("XC_TEST_TAPE_FILE_NUMBER", "2")],
    );
    assert_eq!(verify, b"payload\nVerify payload\n");
    assert!(
        wire.contains("1 rewind 1\n1 space-file 2\n1 read 10240\n"),
        "{wire}"
    );

    for (failure, code, warning) in [
        ("XC_TEST_TAPE_CORRUPT", 1, "Contents differ"),
        ("XC_TEST_TAPE_REFUSE_POSITION", 0, "Cannot seek"),
        ("XC_TEST_TAPE_WRONG_FILE", 0, "Cannot seek"),
        (
            "XC_TEST_TAPE_CLOSE_ERROR",
            2,
            "closing verified tape archive",
        ),
    ] {
        let (output, wire) = run(
            &["-cWf", "drive", "--remove-files", "payload"],
            &[(failure, "1"), ("XC_TEST_TAPE_FILE_NUMBER", "1")],
        );
        assert_eq!(output.status.code(), Some(code), "{output:?}\n{wire}");
        assert_eq!(fs::read(root.join("payload")).unwrap(), payload);
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(report.contains(warning), "{warning}: {report}");
        assert!(wire.ends_with("1 close 0\n"), "{wire}");
    }
    let (output, wire) = run(
        &["-cf", "drive", "--remove-files", "payload"],
        &[("XC_TEST_TAPE_CAPACITY", "10240")],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(fs::read(root.join("payload")).unwrap(), payload);
    assert!(
        wire.ends_with("1 write 10240\n1 full 28\n1 close 0\n"),
        "{wire}"
    );

    fs::write(
        root.join("advance"),
        b"#!/bin/sh\nprintf '%s\\n' \"$TAR_VOLUME\" > active-part\nprintf '%s\\n' 'swap' >> tape-trace\n",
    )
    .unwrap();
    fs::set_permissions(root.join("advance"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("active-part"), b"1\n").unwrap();
    let (_, wire) = completed(
        &["-cM", "-b4", "-F", "./advance", "-f", "drive", "payload"],
        &[
            ("XC_TEST_TAPE_RECORD", "2048"),
            ("XC_TEST_TAPE_CAPACITY", "4096"),
        ],
    );
    assert!(
        wire.contains("1 full 28\n1 close 0\nswap\n2 open 1\n"),
        "{wire}"
    );
    assert_eq!(fs::metadata(&archive).unwrap().len(), 4096);
    fs::write(root.join("active-part"), b"1\n").unwrap();
    let (data, wire) = completed(
        &["-xOM", "-b4", "-F", "./advance", "-f", "drive", "payload"],
        &[("XC_TEST_TAPE_RECORD", "2048")],
    );
    assert_eq!(data, payload);
    assert!(
        wire.contains("1 filemark 0\n1 close 0\nswap\n2 open 0\n"),
        "{wire}"
    );
    if gnu_tar(root) {
        let args = [
            "-xOM",
            "-b4",
            "-f",
            "medium1.tar",
            "-f",
            "medium2.tar",
            "payload",
        ];
        assert_eq!(ok(root, "tar", &args, None).stdout, payload);
    }

    symlink("/dev/null", root.join("drive.tgz")).unwrap();
    fs::write(root.join("active-part"), b"1\n").unwrap();
    let (_, wire) = completed(
        &[
            "-caM",
            "-b4",
            "-L32b",
            "-F",
            "./advance",
            "-f",
            "drive.tgz",
            "payload",
        ],
        &[("XC_TEST_TAPE_RECORD", "2048")],
    );
    assert!(
        wire.starts_with("1 open 1\n1 write 2048\n1 close 0\nswap\n2 open 1\n"),
        "{wire}"
    );
    let compressed = fs::read(&archive).unwrap();
    assert!(compressed.starts_with(b"\x1f\x8b"));
    assert_eq!(compressed.len(), 2048);
    if present("gzip") && gnu_tar(root) {
        let plain = ok(root, "gzip", &["-dc"], Some(&compressed)).stdout;
        assert_eq!(plain.len(), 16_384);
        fs::write(root.join("decoded-first.tar"), plain).unwrap();
        let args = [
            "-xOM",
            "-b4",
            "-f",
            "decoded-first.tar",
            "-f",
            "medium2.tar",
            "payload",
        ];
        assert_eq!(ok(root, "tar", &args, None).stdout, payload);
    }

    // A character device isn't a tape unless the driver identifies it as one.
    let rejected = cmd(root, XCT, &["-tMf", "/dev/null"], None);
    assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("named regular files or tape devices")
    );
}

#[test]
fn gnu_tar_remote_write_replays_only_unwritten_tape_blocks() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !present("python3") {
        eprintln!("skipping simulated tape write fixture: python3 not installed");
        return;
    }
    let differential = gnu_tar(root);
    let first: Vec<_> = (0..1800).map(|index| (index % 191) as u8).collect();
    let second: Vec<_> = (0..3600).map(|index| (index % 157) as u8).collect();
    fs::write(
        root.join("transport"),
        b"#!/bin/sh\nexec python3 ../tape.py \"$2\"\n",
    )
    .unwrap();
    fs::set_permissions(root.join("transport"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        root.join("tape.py"),
        include_bytes!("fixtures/rmt-volume-writer.py"),
    )
    .unwrap();
    let write = |exe: &str, name: &str, mode: &str, style: &str| {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("first"), &first).unwrap();
        fs::write(dir.join("second"), &second).unwrap();
        let mut metadata = Vec::new();
        if mode == "pax-header" {
            xattr::set(dir.join("first"), "user.continuation", &vec![b'x'; 2500]).unwrap();
            metadata.push("--xattrs");
        }
        let mut args = vec![
            "--rsh-command=../transport",
            "--rmt-command",
            mode,
            "-cM",
            "-b4",
            "--format",
            style,
            "-f",
            "localhost:part1",
            "-f",
            "localhost:part2",
        ];
        args.extend(metadata);
        if name.starts_with("checkpoints-") {
            args.extend([
                "--checkpoint=1",
                "--checkpoint-action=echo=%s %u %T",
                "--totals",
            ]);
        }
        args.extend(["first", "second"]);
        let output = cmd(&dir, exe, &args, None);
        (
            dir.clone(),
            output,
            fs::read_to_string(dir.join("wire")).unwrap(),
        )
    };
    let verify = |reader, dir: &Path| {
        for (member, expected) in [("first", &first), ("second", &second)] {
            let result = ok(
                dir,
                reader,
                &["-xOM", "-b4", "-f", "part1", "-f", "part2", member],
                None,
            );
            assert_eq!(
                &result.stdout,
                expected,
                "{reader} {member} in {}",
                dir.display()
            );
        }
    };

    let (dir, reported, wire) = write(XCT, "checkpoints-short", "short", "gnu");
    assert!(reported.status.success(), "{reported:?}\n{wire}");
    let stats = checkpoint_totals_without_rates(&reported.stderr);
    assert!(
        stats.contains("write 2 W: 2048\nwrite 3 W: 2560\n"),
        "{stats}"
    );
    let actual_size = fs::metadata(dir.join("part1")).unwrap().len()
        + fs::metadata(dir.join("part2")).unwrap().len();
    assert!(
        stats.ends_with(&format!("Total bytes written: {actual_size}")),
        "{stats}"
    );
    verify(XCT, &dir);
    if differential {
        let (_, reference, _) = write("tar", "checkpoints-enospc-ref", "enospc", "gnu");
        let (_, reported, _) = write(XCT, "checkpoints-enospc", "enospc", "gnu");
        assert!(reference.status.success() && reported.status.success());
        assert_eq!(
            checkpoint_totals_without_rates(&reported.stderr),
            checkpoint_totals_without_rates(&reference.stderr),
        );
    }

    for (mode, size, continuation) in [
        ("enospc", 2048, true),
        ("eio", 2048, true),
        ("enxio", 2048, true),
        ("short", 2560, false),
        ("second-body", 3072, true),
    ] {
        let (dir, result, wire) = write(XCT, mode, mode, "gnu");
        assert!(
            result.status.success() && result.stderr.is_empty(),
            "{mode}: {result:?}"
        );
        assert_eq!(fs::metadata(dir.join("part1")).unwrap().len(), size);
        assert!(wire.contains("part1 close\npart2 open\n"), "{mode}: {wire}");
        let bytes = fs::read(dir.join("part2")).unwrap();
        assert_eq!(bytes[156] == b'M', continuation, "{mode}");
        verify(XCT, &dir);
        if differential {
            verify("tar", &dir);
        }
    }
    if differential {
        for mode in ["enospc", "eio", "enxio", "short", "second-body"] {
            let (dir, result, wire) = write("tar", &format!("gnu-{mode}"), mode, "gnu");
            if result.status.success() {
                assert!(wire.contains("part1 close\npart2 open\n"), "{mode}: {wire}");
            } else {
                // GNU tar 1.35 shuts down its RMT pipe on a positive short
                // count, reports a close error, then writes the remainder to
                // the next medium anyway. The resulting volumes are readable.
                assert!(
                    matches!(mode, "short" | "second-body"),
                    "{mode}: {result:?}"
                );
                assert_eq!(result.status.code(), Some(2), "{result:?}");
                assert!(
                    String::from_utf8_lossy(&result.stderr).contains("Cannot close"),
                    "{result:?}"
                );
                assert!(
                    wire.contains("part2 open\n") && !wire.contains("part1 close\n"),
                    "{wire}"
                );
            }
            verify(XCT, &dir);
        }
    }
    let (dir, result, _) = write(XCT, "pax", "enospc", "posix");
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{result:?}"
    );
    verify(XCT, &dir);
    if differential {
        verify("tar", &dir);
    }
    let (dir, result, _) = write(XCT, "pax-header", "pax-header", "posix");
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{result:?}"
    );
    fs::create_dir(dir.join("restored")).unwrap();
    ok(
        &dir,
        XCT,
        &[
            "-xM", "-b4", "-f", "part1", "-f", "part2", "-C", "restored", "--xattrs",
        ],
        None,
    );
    assert_eq!(
        xattr::get(dir.join("restored/first"), "user.continuation").unwrap(),
        Some(vec![b'x'; 2500]),
    );
    verify(XCT, &dir);
    if differential {
        verify("tar", &dir);
    }
    for (mode, tail) in [
        ("fatal", "part1 F28\n"),
        ("denied", "part1 E13\n"),
        ("unaligned", "part1 W2048:511\n"),
        ("bad-close", "part1 E28\npart1 close\n"),
    ] {
        let (dir, output, wire) = write(XCT, mode, mode, "gnu");
        assert_eq!(output.status.code(), Some(2), "{mode}: {output:?}");
        assert!(!dir.join("part2").exists(), "{mode}: {wire}");
        assert_eq!(wire, format!("part1 open\npart1 W2048:2048\n{tail}"));
    }
}

#[test]
fn gnu_tar_remote_read_switches_at_tape_end_of_media() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !present("python3") {
        eprintln!("skipping simulated tape end-of-media fixture: python3 not installed");
        return;
    }
    let payload = b"record boundary ".repeat(125);
    assert_eq!(payload.len(), 2000);
    fs::write(root.join("payload"), &payload).unwrap();
    ok(
        root,
        XCT,
        &[
            "-cM", "-b4", "-L4b", "-f", "part1", "-f", "part2", "payload",
        ],
        None,
    );
    fs::write(
        root.join("tape-transport"),
        b"#!/bin/sh\nexec python3 ./tape.py \"$2\"\n",
    )
    .unwrap();
    fs::set_permissions(
        root.join("tape-transport"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(
        root.join("tape.py"),
        br#"import sys

mode = sys.argv[1]
commands = sys.stdin.buffer
responses = sys.stdout.buffer
path = commands.readline().removeprefix(b'O').strip()
assert path in (b'part1', b'part2')
assert commands.readline().startswith(b'0')

def log(line):
    with open('wire', 'ab') as logfile:
        logfile.write(line + b' ' + path + b'\n')

def reply(data):
    responses.write(data)
    responses.flush()

with open(path, 'rb') as tape:
    log(b'open')
    reply(b'A0\n')
    for command in commands:
        if command.startswith(b'R'):
            size = int(command[1:])
            data = tape.read(min(size, 1024) if mode == 'fragmented' else size)
            if not data and path == b'part1':
                code = {'fatal': b'F28', 'io-error': b'E5'}.get(mode, b'E28')
                log(code)
                reply(code + b'\nsimulated tape condition\n')
                if mode == 'fatal':
                    break
            else:
                reply(b'A%d\n' % len(data) + data)
        elif command == b'C\n':
            log(b'close')
            reply(b'E5\nsimulated close failure\n' if mode == 'bad-close' else b'A0\n')
            break
        else:
            raise AssertionError(command)
"#,
    )
    .unwrap();
    let run = |exe, mode| {
        fs::write(root.join("wire"), []).unwrap();
        let mut args = vec![
            "--rsh-command=./tape-transport",
            "--rmt-command",
            mode,
            "-xOM",
            "-b4",
            "-f",
            "localhost:part1",
            "-f",
            "localhost:part2",
            "--checkpoint=1",
            "--checkpoint-action=echo=%s %u %T",
            "--totals",
        ];
        if mode == "fragmented" {
            args.push("-B");
        }
        let output = cmd(root, exe, &args, None);
        (output, fs::read_to_string(root.join("wire")).unwrap())
    };
    let (output, wire) = run(XCT, "end");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        checkpoint_totals_without_rates(&output.stderr),
        "read 1 R: 0\nread 2 R: 2048\nTotal bytes read: 2048"
    );
    assert_eq!(output.stdout, payload);
    assert_eq!(
        wire,
        "open part1\nE28 part1\nclose part1\nopen part2\nclose part2\n"
    );
    if gnu_tar(root) {
        let (reference, reference_wire) = run("tar", "end");
        assert!(reference.status.success(), "{reference:?}");
        assert_eq!(reference.stdout, payload);
        assert_eq!(
            checkpoint_totals_without_rates(&reference.stderr),
            checkpoint_totals_without_rates(&output.stderr)
        );
        assert_eq!(reference_wire, wire);
    }
    let (fragmented, fragmented_wire) = run(XCT, "fragmented");
    assert!(fragmented.status.success(), "{fragmented:?}");
    assert_eq!(fragmented.stdout, payload);
    assert_eq!(fragmented_wire, wire);
    assert_eq!(
        checkpoint_totals_without_rates(&fragmented.stderr),
        "read 1 R: 0\nread 2 R: 2048\nTotal bytes read: 4096",
    );
    if gnu_tar(root) {
        let (reference, _) = run("tar", "fragmented");
        assert!(reference.status.success(), "{reference:?}");
        assert_eq!(
            checkpoint_totals_without_rates(&fragmented.stderr),
            checkpoint_totals_without_rates(&reference.stderr),
        );
    }
    for (mode, code) in [("fatal", "F28"), ("io-error", "E5")] {
        let (output, wire) = run(XCT, mode);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(wire, format!("open part1\n{code} part1\n"));
    }
    let (output, wire) = run(XCT, "bad-close");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("simulated close failure"));
    assert_eq!(wire, "open part1\nE28 part1\nclose part1\n");
}

#[test]
fn gnu_tar_volume_backups_skip_remote_media_in_a_mixed_set() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    fs::write(root.join("source"), [64; 4000]).unwrap();
    let media = [
        "-b2",
        "--rsh-command=./transport",
        "--rmt-command",
        &server,
        "-f",
        "archiver@localhost:one",
        "-f",
        "two",
        "-f",
        "archiver@localhost:three",
        "-f",
        "four",
    ];
    for (writer, reader) in [("tar", XCT), (XCT, "tar")] {
        for name in ["one", "two", "three", "four"] {
            fs::write(root.join(name), name).unwrap();
        }
        let create = ["-cM", "-L2", "--backup=numbered"]
            .into_iter()
            .chain(media)
            .chain(["source"])
            .collect::<Vec<_>>();
        ok(root, writer, &create, None);
        assert!(!root.join("one.~1~").exists());
        assert!(!root.join("three.~1~").exists());
        assert_eq!(fs::read(root.join("two.~1~")).unwrap(), b"two");
        assert_eq!(fs::read(root.join("four.~1~")).unwrap(), b"four");
        let extract = ["-xOM"].into_iter().chain(media).collect::<Vec<_>>();
        assert_eq!(ok(root, reader, &extract, None).stdout, [64; 4000]);
        for path in ["two.~1~", "four.~1~"] {
            fs::remove_file(root.join(path)).unwrap();
        }
    }
}

#[test]
fn gnu_tar_remote_volumes_interoperate_with_mixed_media_and_scripts() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    fs::create_dir(root.join("media")).unwrap();
    let payload: Vec<u8> = (0..=255).cycle().take(25_621).collect();
    fs::write(root.join("source"), &payload).unwrap();
    fs::write(root.join("tail"), b"last member\n").unwrap();
    fs::write(
        root.join("rotate.sh"),
        br#"#!/bin/sh
printf '%s:%s:%s\n' "$TAR_VOLUME" "$TAR_SUBCOMMAND" "$TAR_ARCHIVE" >> rotation-log
case $((TAR_VOLUME % 2)) in
    0) target="media/$1.$TAR_VOLUME" ;;
    1) target="archiver@localhost:media/$1.$TAR_VOLUME" ;;
esac
printf '%s\n' "$target" >&"$TAR_FD"
"#,
    )
    .unwrap();
    let transport = ["--rsh-command=./transport", "--rmt-command", &server];
    for (style, block, length) in [("gnu", "-b4", "-L2"), ("pax", "-b8", "-L4")] {
        for (i, (writer, reader)) in [("tar", XCT), (XCT, "tar")].into_iter().enumerate() {
            let stem = format!("{style}-{i}");
            let first = format!("archiver@localhost:media/{stem}.1");
            let script = format!("sh rotate.sh {stem}");
            let media = ["-f", first.as_str(), "-F", script.as_str(), block];
            let mut args = transport.to_vec();
            args.extend(["-c", "-H", style, length, "-V", "remote-volume"]);
            args.extend(media);
            args.extend(["source", "tail"]);
            fs::write(root.join("rotation-log"), []).unwrap();
            ok(root, writer, &args, None);
            let log = fs::read_to_string(root.join("rotation-log")).unwrap();
            assert!(
                log.starts_with(&format!("2:-c:{first}\n3:-c:media/{stem}.2\n")),
                "{log}"
            );

            let first_path = root.join(format!("media/{stem}.1"));
            let capacity = if style == "gnu" { 2048 } else { 4096 };
            assert_eq!(fs::metadata(first_path).unwrap().len(), capacity);
            let mut args = transport.to_vec();
            args.extend(media);
            args.extend(["-xO", "source"]);
            assert_eq!(ok(root, reader, &args, None).stdout, payload);
            let mut args = transport.to_vec();
            args.extend(media);
            args.extend(["-d", "source", "tail"]);
            ok(root, reader, &args, None);
            let mut args = transport.to_vec();
            args.extend(["-M", "--test-label", "-f", &first, "remote-volume"]);
            ok(root, reader, &args, None);

            // The same volumes can also be addressed wholly over RMT.
            let files = (1..)
                .take_while(|n| root.join(format!("media/{stem}.{n}")).exists())
                .map(|n| format!("archiver@localhost:media/{stem}.{n}"))
                .collect::<Vec<_>>();
            assert!(files.len() >= 3);
            let mut list = transport.to_vec();
            list.extend(["-tM", block]);
            list.extend(files.iter().flat_map(|file| ["-f", file.as_str()]));
            same_tar_result(root, &list);

            if reader == XCT {
                let mut scrambled = transport.to_vec();
                scrambled.extend(["-tM", block, "-f", &files[0], "-f", &files[2]]);
                let failed = cmd(root, XCT, &scrambled, None);
                assert_eq!(failed.status.code(), Some(2));
                assert!(String::from_utf8_lossy(&failed.stderr).contains("out of sequence"));

                let mut args = transport.to_vec();
                args.extend([
                    "-xOM",
                    block,
                    "-f",
                    &files[0],
                    "-f",
                    "archiver@localhost:media/missing",
                ]);
                args.extend(files[2..].iter().flat_map(|file| ["-f", file.as_str()]));
                args.push("source");
                let answers = format!("n {}\n", files[1]);
                let want = cmd(root, "tar", &args, Some(answers.as_bytes()));
                let got = cmd(root, XCT, &args, Some(answers.as_bytes()));
                assert_same_tar_output(&want, &got, &args);
                assert_eq!(got.stdout, payload);
                assert!(got.status.success());
            }
        }
    }
}

#[test]
fn gnu_tar_remote_multi_volume_append_reuses_the_last_connection() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let Some(server) = remote_test_transport(root) else {
        return;
    };
    let payload = vec![0xa5; 14101];
    let tail = vec![0xb7; 6201];
    fs::write(root.join("old"), &payload).unwrap();
    fs::write(root.join("new"), &tail).unwrap();
    fs::create_dir(root.join("media")).unwrap();
    fs::write(
        root.join("transport"),
        br#"#!/bin/sh
printf '%s\n' "$4" >> connections
exec "$4"
"#,
    )
    .unwrap();
    let mut local = vec!["-b4", "-L6"];
    let names = (1..=8).map(|n| format!("media/{n}")).collect::<Vec<_>>();
    local.extend(names.iter().flat_map(|name| ["-f", name.as_str()]));
    let mut create = vec!["-cM"];
    create.extend(&local);
    create.push("old");
    ok(root, "tar", &create, None);
    let first = fs::read(root.join("media/1")).unwrap();
    let names = names
        .iter()
        .map(|name| format!("archiver@localhost:{name}"))
        .collect::<Vec<_>>();
    let mut media = vec!["-b4", "--rsh-command=./transport", "--rmt-command", &server];
    media.extend(names.iter().flat_map(|name| ["-f", name.as_str()]));
    let mut append = vec!["-rM", "-L6", "--volno-file=count"];
    append.extend(&media);
    append.push("new");
    ok(root, XCT, &append, None);
    let opened = fs::read_to_string(root.join("connections"))
        .unwrap()
        .lines()
        .count();
    let count: usize = fs::read_to_string(root.join("count"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(opened, count);
    assert_eq!(fs::read(root.join("media/1")).unwrap(), first);
    for reader in ["tar", XCT] {
        for (member, bytes) in [("old", &payload), ("new", &tail)] {
            let mut read = vec!["-xOM"];
            read.extend(&media);
            read.push(member);
            assert_eq!(&ok(root, reader, &read, None).stdout, bytes);
        }
    }
}

#[test]
fn xct_remote_volume_close_failure_does_not_open_next_output() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let payload = b"data".repeat(1400);
    fs::write(root.join("source"), &payload).unwrap();
    fs::write(
        root.join("peer"),
        br#"#!/bin/sh
IFS= read -r open || exit 92
IFS= read -r flags || exit 93
printf '%s\n' "$open" >> writes
printf 'A0\n'
while IFS= read -r command; do
    printf '%s\n' "$command" >> writes
    case $command in
        W*)
            n=${command#W}
            dd bs="$n" iflag=fullblock count=1 of=/dev/null 2>/dev/null || exit 94
            printf 'A%s\n' "$n"
            ;;
        C)
            printf 'E5\nfixture remote close failed\n'
            exit 0
            ;;
        *) exit 95 ;;
    esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(root.join("peer"), fs::Permissions::from_mode(0o700)).unwrap();
    let out = cmd(
        root,
        XCT,
        &[
            "--rsh-command=./peer",
            "-c",
            "--remove-files",
            "-b4",
            "-L2",
            "-f",
            "localhost:first",
            "-f",
            "localhost:second",
            "source",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("fixture remote close failed"));
    assert_eq!(
        fs::read(root.join("writes")).unwrap(),
        b"Ofirst\nW2048\nC\n"
    );
    assert_eq!(fs::read(root.join("source")).unwrap(), payload);
}

#[test]
fn xct_remote_transport_rejects_bad_frames() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("peer"),
        br#"#!/bin/sh
IFS= read -r open
IFS= read -r flags
if [ "$2" = bad-open ]; then
    printf 'A1\n'
    exit
fi
printf 'A0\n'
IFS= read -r req
case "$2" in
    overlong) printf 'A%5000s\n' 1 ;;
    bad-count) printf 'A99999999\n' ;;
    short-data) printf 'A4\nabc' ;;
    bad-kind) printf 'X0\n' ;;
    server-error) printf 'F5\nfixture remote I/O failure\n' ;;
    bad-write)
        dd bs=512 count=1 iflag=fullblock of=/dev/null 2>/dev/null
        printf 'A511\n'
        ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(root.join("peer"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("source"), b"content").unwrap();
    for (response, message) in [
        ("bad-open", "invalid remote open response"),
        ("overlong", "invalid or overlong remote archive response"),
        ("bad-count", "remote archive read exceeds requested size"),
        ("short-data", "failed to fill whole buffer"),
        ("bad-kind", "invalid remote archive response type"),
        ("server-error", "fixture remote I/O failure"),
        ("bad-write", "remote archive write did not complete"),
    ] {
        let mut args = ["--rsh-command=./peer", "--rmt-command", response, "-b1"].to_vec();
        if response == "bad-write" {
            args.extend(["-cf", "localhost:dummy", "--remove-files", "source"]);
        } else {
            args.extend(["-tf", "localhost:dummy"]);
        }
        let out = cmd(root, XCT, &args, None);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(message), "{response}: {err}");
    }
    assert_eq!(fs::read(root.join("source")).unwrap(), b"content");
    let filtered = cmd(
        root,
        XCT,
        &[
            "--rsh-command=./peer",
            "--rmt-command=server-error",
            "-I",
            "sh -c 'cat'",
            "-tf",
            "localhost:dummy",
        ],
        None,
    );
    assert_eq!(filtered.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&filtered.stderr).contains("fixture remote I/O failure"));
    let invalid = cmd(
        root,
        XCT,
        &["--rsh-command=./peer", "-tf", "localhost:file\nC"],
        None,
    );
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("protocol delimiter"));
}

#[test]
fn gnu_tar_volume_menu_retries_opening_and_prompts_after_wrapping() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        return;
    }
    let bytes = vec![0x51; 2600];
    fs::write(root.join("source"), &bytes).unwrap();
    let create = [
        "-c",
        "-b3",
        "-L1536c",
        "-f",
        "one",
        "-f",
        "two",
        "--restrict",
        "source",
    ];
    let read = ["-xOM", "-b3", "-f", "one", "-f", "missing", "--restrict"];
    let write_answers = b"n absent/three\nn three\nn four\n";
    let read_answers = b"n two\nn absent/three\nn three\nn four\n";
    for (args, answers) in [
        (create.as_slice(), write_answers.as_slice()),
        (read.as_slice(), read_answers.as_slice()),
    ] {
        let want = cmd(root, "tar", args, Some(answers));
        let got = cmd(root, XCT, args, Some(answers));
        assert_same_tar_output(&want, &got, args);
        assert!(got.status.success(), "{got:?}");
        let stderr = String::from_utf8_lossy(&got.stderr);
        assert!(stderr.contains("Prepare volume #4 for 'two'"), "{stderr}");
        assert!(
            stderr.contains("absent/three: Warning: Cannot open:"),
            "{stderr}"
        );
        if args == read {
            assert_eq!(got.stdout, bytes);
            assert!(
                stderr.contains("missing: Warning: Cannot open:"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn gnu_tar_named_patterns_preserve_local_matching_flags() {
    use std::ffi::OsStr;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar pattern matching");
        return;
    }
    for member in [
        "tree/Top.txt",
        "tree/sub/readme",
        "tree/sub/README",
        "tree/sub/deep/leaf",
        "tree/sub/chunks.txt",
        "tree/leaf",
        "tree/.git/index",
        "tree/editor~",
        "tree/#auto#",
        "tree/.#lock",
        "tree/*literal",
    ] {
        let file = root.join(member);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"data").unwrap();
    }
    let raw = OsStr::from_bytes(b"tree/sub/non-utf8-\xff");
    fs::write(root.join(raw), b"bytes").unwrap();
    ok(
        root,
        "tar",
        &["-cf", "source.tar", "--sort=name", "tree"],
        None,
    );
    for flags in [
        &["--wildcards", "*leaf"][..],
        &[
            "--wildcards",
            "--no-wildcards-match-slash",
            "*leaf",
            "--wildcards-match-slash",
            "tree/*/leaf",
        ],
        &["--no-anchored", "leaf", "--anchored", "tree/Top.txt"],
        &[
            "--ignore-case",
            "tree/top.txt",
            "--no-ignore-case",
            "tree/sub/README",
        ],
        &[
            "--ignore-case",
            "--exclude=readme",
            "--no-ignore-case",
            "--exclude=top.txt",
        ],
        &[
            "--anchored",
            "--exclude=tree/sub",
            "--no-anchored",
            "--exclude=Top.txt",
        ],
        &[
            "--no-recursion",
            "--exclude=sub",
            "--recursion",
            "--exclude=leaf",
        ],
        &["--exclude=tree/sub/"],
        &["--exclude-vcs", "--exclude-backups"],
        &["--no-wildcards", "--exclude=tree/*literal"],
        &["tree/sub/", "./tree/Top.txt"],
        &[
            "--wildcards",
            "--no-wildcards-match-slash",
            "--no-recursion",
            "tree/sub/?eadme",
        ],
        &["--wildcards", "tree/sub/non-utf8-?"],
    ] {
        let args = ["-tf", "source.tar"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect::<Vec<_>>();
        let want = cmd(root, "tar", &args, None);
        let got = cmd(root, XCT, &args, None);
        assert_eq!(got.status.code(), want.status.code(), "{args:?}");
        assert_eq!(got.stdout, want.stdout, "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&got.stderr),
            String::from_utf8_lossy(&want.stderr).replace("tar: ", "xct: "),
            "{args:?}"
        );
    }
    let patterns = b"non-utf8-\xff\nTop.txt \r\n";
    fs::write(root.join("ignore-list"), patterns).unwrap();
    for (file, input) in [("ignore-list", None), ("-", Some(patterns.as_slice()))] {
        let opts = ["-tf", "source.tar", "-X", file];
        let want = ok(root, "tar", &opts, input).stdout;
        assert_eq!(ok(root, XCT, &opts, input).stdout, want);
        assert!(!String::from_utf8_lossy(&want).contains("non-utf8"));
        assert!(!String::from_utf8_lossy(&want).contains("Top.txt"));
    }
}

#[test]
fn gnu_tar_exclusion_tags_and_cache_signatures_filter_directory_trees() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar cache and tag exclusions");
        return;
    }
    for (member, contents) in [
        (
            "tree/cache/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\nignored",
        ),
        ("tree/not-cache/CACHEDIR.TAG", "Signature: invalid"),
        ("tree/cache/payload", "cached"),
        ("tree/not-cache/payload", "keep"),
        ("tree/tagged/sub/note", "tag"),
        ("tree/tagged/should-skip", "skip"),
        ("tree/plain/file", "ordinary"),
    ] {
        let path = root.join(member);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    for flags in [
        &["--exclude-caches"][..],
        &["--exclude-caches-under"],
        &["--exclude-caches-all"],
        &["--exclude-tag=sub/note"],
        &["--exclude-tag-under=sub/note"],
        &["--exclude-tag-all=sub/note"],
        &[
            "--exclude-caches",
            "--exclude-caches-under",
            "--exclude-tag=sub/note",
        ],
        &["--no-recursion", "--exclude-tag-all=sub/note"],
    ] {
        for (writer, archive) in [("tar", "reference.tar"), (XCT, "ours.tar")] {
            let args = ["-cf", archive, "--sort=name"]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["tree", "tree/tagged"])
                .collect::<Vec<_>>();
            ok(root, writer, &args, None);
        }
        let expected = ok(root, "tar", &["-tf", "reference.tar"], None).stdout;
        assert_eq!(
            ok(root, "tar", &["-tf", "ours.tar"], None).stdout,
            expected,
            "{flags:?}"
        );
        if !flags.contains(&"--no-recursion") {
            assert!(String::from_utf8_lossy(&expected).contains("tree/not-cache/payload"));
        }
    }
}

#[test]
fn gnu_tar_directory_ignore_files_and_file_list_directives() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar directory ignore rules");
        return;
    }
    for (member, contents) in [
        ("tree/.exclude", " # a comment\ncompiled\n\\#literal\n"),
        ("tree/compiled", "skip"),
        ("tree/#literal", "skip"),
        ("tree/a/compiled", "skip recursively"),
        ("tree/a/.gitignore", " drop.*\n#comment\n!drop.txt\n"),
        (
            "tree/a/drop.txt",
            "GNU Git-ignore compatibility ignores this",
        ),
        ("tree/a/keep.txt", "keep"),
        ("tree/b/.cvsignore", "ghost hidden\n"),
        ("tree/b/ghost", "skip"),
        ("tree/b/deep/ghost", "nested"),
        ("tree/c/.bzrignore", "*.o\n!keep.o\nRE:^tree/c/log[0-9]+$\n"),
        ("tree/c/keep.o", "include"),
        ("tree/c/drop.o", "exclude"),
        ("tree/c/log42", "exclude"),
        (
            "tree/d/.hgignore",
            "^tree/d/build[0-9]$\nsyntax: glob\nscratch*\n",
        ),
        ("tree/d/build2", "skip"),
        ("tree/d/scratch.bin", "skip"),
        ("tree/d/note", "keep"),
        ("tree/e/.gitignore", "nested\n"),
        ("tree/e/nested", "skip"),
    ] {
        let path = root.join(member);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    for opts in [
        &["--exclude-ignore=.exclude"][..],
        &["--exclude-ignore-recursive=.exclude"],
        &["--exclude-ignore=.cvsignore"],
        &["--exclude-ignore-recursive=.cvsignore"],
        &["--exclude-vcs-ignores"],
        &[
            "--exclude-vcs-ignores",
            "--exclude-ignore=.exclude",
            "--exclude-vcs",
        ],
    ] {
        for (writer, archive) in [("tar", "reference.tar"), (XCT, "ours.tar")] {
            let args = ["-cf", archive, "--sort=name"]
                .into_iter()
                .chain(opts.iter().copied())
                .chain(["tree"])
                .collect::<Vec<_>>();
            ok(root, writer, &args, None);
        }
        let expected = ok(root, "tar", &["-tf", "reference.tar"], None).stdout;
        assert_eq!(
            ok(root, "tar", &["-tf", "ours.tar"], None).stdout,
            expected,
            "{opts:?}"
        );
    }
    fs::write(
        root.join("outer-list"),
        b"--no-recursion\ntree/a\n--recursion\n-T inner-list\n",
    )
    .unwrap();
    fs::write(root.join("inner-list"), b"--exclude=build2\ntree/d\n").unwrap();
    for (writer, archive) in [("tar", "reference.tar"), (XCT, "ours.tar")] {
        let result = cmd(
            root,
            writer,
            &[
                "-cf",
                archive,
                "--sort=name",
                "-T",
                "outer-list",
                "-T",
                "inner-list",
            ],
            None,
        );
        assert_eq!(result.status.code(), Some(2));
        let tool = if writer == XCT { "xct" } else { "tar" };
        assert_eq!(
            String::from_utf8_lossy(&result.stderr),
            format!(
                "{tool}: inner-list: file list requested from command line already read from outer-list\n{tool}: Exiting with failure status due to previous errors\n"
            )
        );
    }
    let expected = ok(root, "tar", &["-tf", "reference.tar"], None).stdout;
    assert_eq!(ok(root, "tar", &["-tf", "ours.tar"], None).stdout, expected);
    assert_eq!(
        expected,
        b"tree/a/\ntree/d/\ntree/d/.hgignore\ntree/d/note\ntree/d/scratch.bin\n"
    );
}

#[test]
fn gnu_tar_directory_order_and_link_options() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar sort and symlink checks");
        return;
    }
    fs::create_dir(root.join("tree")).unwrap();
    for name in ["z.txt", "m.txt", "a.txt"] {
        fs::write(root.join("tree").join(name), name).unwrap();
    }
    fs::hard_link(root.join("tree/z.txt"), root.join("outside-hardlink")).unwrap();
    symlink("tree", root.join("follow")).unwrap();
    for options in [
        &["--sort=none"][..],
        &["--sort=name"],
        &["--sort=inode"],
        &["--sort=name", "-h"],
        &["--sort=inode", "--dereference", "--hard-dereference"],
        &["--sort=name", "--hard-dereference", "--check-links"],
        &["--sort=name", "-l"],
    ] {
        for (writer, archive) in [("tar", "reference.tar"), (XCT, "ours.tar")] {
            let args = ["-cf", archive]
                .into_iter()
                .chain(options.iter().copied())
                .chain(["tree", "follow"])
                .collect::<Vec<_>>();
            let output = ok(root, writer, &args, None);
            let expected_error = if options.contains(&"-l") {
                format!(
                    "{}: Missing links to 'tree/z.txt'.\n",
                    if writer == XCT { "xct" } else { "tar" }
                )
            } else {
                String::new()
            };
            assert_eq!(output.stderr, expected_error.as_bytes());
        }
        let expected = ok(root, "tar", &["-tvf", "reference.tar"], None).stdout;
        let actual = ok(root, "tar", &["-tvf", "ours.tar"], None).stdout;
        assert_eq!(
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected),
            "{options:?}"
        );
    }
    symlink(".", root.join("tree/loop")).unwrap();
    let looped = cmd(root, XCT, &["-chf", "loop.tar", "tree"], None);
    assert_eq!(looped.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&looped.stderr).contains("recursive symbolic link"));
}

#[test]
fn one_file_system_keeps_the_mount_entry_without_its_contents() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar one-file-system check");
        return;
    }
    let Ok(mounted) = tempfile::tempdir_in("/dev/shm") else {
        eprintln!("skipping device boundary check without a writable /dev/shm");
        return;
    };
    if fs::metadata(root).unwrap().dev() == fs::metadata(mounted.path()).unwrap().dev() {
        eprintln!("skipping device boundary check because both temp directories share a device");
        return;
    }
    fs::write(mounted.path().join("off-device"), b"unrelated").unwrap();
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/local"), b"local").unwrap();
    symlink(mounted.path(), root.join("tree/mount")).unwrap();
    for (writer, archive) in [("tar", "reference.tar"), (XCT, "ours.tar")] {
        ok(
            root,
            writer,
            &["-chf", archive, "--one-file-system", "--sort=name", "tree"],
            None,
        );
    }
    let expected = ok(root, "tar", &["-tf", "reference.tar"], None).stdout;
    assert_eq!(ok(root, "tar", &["-tf", "ours.tar"], None).stdout, expected);
    assert_eq!(expected, b"tree/\ntree/local\ntree/mount/\n");
    // A separately named root is traversed even when it lives on another device.
    ok(
        root,
        XCT,
        &["-chf", "named.tar", "--one-file-system", "tree/mount"],
        None,
    );
    assert_eq!(
        ok(root, XCT, &["-tf", "named.tar"], None).stdout,
        b"tree/mount/\ntree/mount/off-device\n"
    );
}

fn make_restore_archive(path: &Path, entries: &[(&str, bool)]) {
    let mut tar = tar::Builder::new(fs::File::create(path).unwrap());
    for &(name, directory) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).unwrap();
        header.set_mode(if directory { 0o755 } else { 0o644 });
        header.set_mtime(100);
        header.set_uid(unsafe { libc::geteuid() }.into());
        header.set_gid(unsafe { libc::getegid() }.into());
        if directory {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_cksum();
            tar.append(&header, io::empty()).unwrap();
        } else {
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(7);
            header.set_cksum();
            tar.append(&header, &b"archive"[..]).unwrap();
        }
    }
    tar.finish().unwrap();
}

#[test]
fn gnu_tar_restore_conflicts_continue_with_later_members() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar existing-file policies");
        return;
    }
    make_restore_archive(
        &root.join("archive.tar"),
        &[
            ("f", false),
            ("old", false),
            ("d", true),
            ("d/new", false),
            ("last", false),
        ],
    );
    for (i, flags) in [
        &[][..],
        &["-k"],
        &["--skip-old-files"],
        &["--keep-newer-files"],
        &["--no-overwrite-dir"],
        &["--overwrite-dir"],
        &["--unlink-first"],
        &["--recursive-unlink"],
        &["--overwrite"],
        &["--backup=simple", "-k"],
        &["--overwrite", "--no-overwrite-dir"],
    ]
    .into_iter()
    .enumerate()
    {
        let mut states = [("tar", "gnu"), (XCT, "rust")].map(|(tool, tag)| {
            let out = root.join(format!("{tag}-{i}"));
            fs::create_dir_all(out.join("d")).unwrap();
            for (name, bytes, time) in [("f", b"local", 100), ("old", b"older", 50)] {
                let path = out.join(name);
                fs::write(&path, bytes).unwrap();
                xc_core::times::set_file_mtime(&path, filetime::FileTime::from_unix_time(time, 0))
                    .unwrap();
            }
            let directory = out.join("d");
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(directory.join("local"), b"preserve").unwrap();
            xc_core::times::set_file_mtime(&directory, filetime::FileTime::from_unix_time(150, 0))
                .unwrap();

            let args = ["-xf", "../archive.tar"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            let outcome = cmd(&out, tool, &args, None);
            let err = String::from_utf8(outcome.stderr)
                .unwrap()
                .replace("xct", "tar");
            let files = ["f", "old", "f~", "old~", "last", "d/local", "d/new"]
                .map(|file| fs::read(out.join(file)).ok());
            let meta = fs::metadata(directory).unwrap();
            // Some policies leave the directory time at the kernel time of
            // creating its child. Compare whether it used the archived time.
            (
                outcome.status.code(),
                err,
                files,
                meta.mode() & 0o777,
                meta.mtime() == 100,
            )
        });
        if flags == ["--no-overwrite-dir"] {
            assert!(
                !states[1].4,
                "xct restored the archived time of an existing directory"
            );
            if states[0].4 {
                eprintln!(
                    "GNU tar reference restored an existing directory time; xct follows the patched behavior"
                );
                states[0].4 = false;
            }
        }
        assert_eq!(states[0], states[1], "{flags:?}");
        if !flags.contains(&"--overwrite") || flags.len() == 1 {
            assert_eq!(
                states[1].2[4].as_deref(),
                Some(b"archive".as_slice()),
                "{flags:?}"
            );
        }
        if flags == ["--skip-old-files"] {
            assert_eq!(states[1].0, Some(0));
            assert_eq!(states[1].2[0].as_deref(), Some(b"local".as_slice()));
        }
    }
}

#[test]
fn xct_no_overwrite_dir_leaves_existing_attributes_in_place() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    make_restore_archive(
        &root.join("archive.tar"),
        &[
            ("existing", true),
            ("implicit/file", false),
            ("implicit", true),
        ],
    );
    fs::create_dir(root.join("existing")).unwrap();
    let directory = root.join("existing");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
    xc_core::times::set_file_mtime(&directory, filetime::FileTime::from_unix_time(150, 0)).unwrap();

    ok(
        root,
        XCT,
        &["-xpf", "archive.tar", "--no-overwrite-dir"],
        None,
    );
    let existing = fs::metadata(directory).unwrap();
    assert_eq!(existing.mode() & 0o777, 0o500);
    assert_eq!(existing.mtime(), 150);
    let created = fs::metadata(root.join("implicit")).unwrap();
    assert_eq!(created.mode() & 0o777, 0o755);
    assert_eq!(created.mtime(), 100);
    assert_eq!(fs::read(root.join("implicit/file")).unwrap(), b"archive");
}

#[test]
fn gnu_tar_replacement_policy_controls_inode_and_directory_symlink() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar inode replacement comparison");
        return;
    }
    make_restore_archive(
        &root.join("archive.tar"),
        &[("d", true), ("d/f", false), ("existing", false)],
    );
    for (i, flags) in [
        &[][..],
        &["--overwrite"],
        &["--keep-directory-symlink"],
        &["--recursive-unlink"],
    ]
    .into_iter()
    .enumerate()
    {
        let states = [("tar", "gnu"), (XCT, "rust")].map(|(tool, tag)| {
            let out = root.join(format!("{tag}-{i}"));
            fs::create_dir_all(out.join("peer")).unwrap();
            symlink("peer", out.join("d")).unwrap();
            fs::write(out.join("existing"), b"before").unwrap();
            fs::hard_link(out.join("existing"), out.join("alias")).unwrap();
            let opts = ["-xf", "../archive.tar"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            ok(&out, tool, &opts, None);
            let dir_link = fs::symlink_metadata(out.join("d")).unwrap().is_symlink();
            let same_inode = fs::metadata(out.join("existing")).unwrap().ino()
                == fs::metadata(out.join("alias")).unwrap().ino();
            let alias_contents = fs::read(out.join("alias")).unwrap();
            (
                dir_link,
                same_inode,
                alias_contents,
                out.join("peer/f").exists(),
            )
        });
        assert_eq!(states[0], states[1], "{flags:?}");
    }

    fs::create_dir_all(root.join("outside")).unwrap();
    fs::create_dir_all(root.join("confined")).unwrap();
    symlink("../outside", root.join("confined/d")).unwrap();
    let rejected = cmd(
        &root.join("confined"),
        XCT,
        &["-xf", "../archive.tar", "--keep-directory-symlink"],
        None,
    );
    assert_eq!(rejected.status.code(), Some(2));
    assert!(!root.join("outside/f").exists());
    assert!(root.join("confined/d").is_symlink());

    fs::create_dir_all(root.join("recursive/existing")).unwrap();
    symlink("../../outside", root.join("recursive/existing/link")).unwrap();
    fs::write(root.join("outside/protected"), "do not remove").unwrap();
    ok(
        &root.join("recursive"),
        XCT,
        &["-xf", "../archive.tar", "--recursive-unlink"],
        None,
    );
    assert_eq!(
        fs::read(root.join("outside/protected")).unwrap(),
        b"do not remove"
    );
}

#[test]
fn gnu_tar_top_level_and_delayed_directory_metadata() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar top-level and delayed directory restoration");
        return;
    }
    make_restore_archive(
        &root.join("box.tar"),
        &[
            ("box", true),
            ("box/first", false),
            ("other", false),
            ("box/last", false),
        ],
    );
    for (i, flags) in [
        &["--one-top-level"][..],
        &["--one-top-level=nested/stage"],
        &["--one-top-level", "--strip-components=1"],
        &["--no-delay-directory-restore"],
        &["--delay-directory-restore"],
        &["--delay-directory-restore", "--no-delay-directory-restore"],
    ]
    .into_iter()
    .enumerate()
    {
        let outcomes = [("tar", "gnu"), (XCT, "rust")].map(|(tool, tag)| {
            let out = root.join(format!("{tag}-{i}"));
            fs::create_dir(&out).unwrap();
            let args = ["-xf", "../box.tar"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            let output = cmd(&out, tool, &args, None);
            let files = [
                "box/first",
                "box/other",
                "box/last",
                "other",
                "nested/stage/box/first",
                "nested/stage/box/last",
                "nested/stage/other",
            ]
            .map(|path| fs::read(out.join(path)).ok());
            let directory_time = fs::metadata(out.join("box")).is_ok_and(|m| m.mtime() == 100);
            (
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).replace("xct:", "tar:"),
                files,
                directory_time,
            )
        });
        assert_eq!(outcomes[0], outcomes[1], "{flags:?}");
    }

    // An explicit destination is user-selected just like -C. An archive
    // member must not be able to escape that destination afterward.
    fs::create_dir(root.join("base")).unwrap();
    ok(
        &root.join("base"),
        XCT,
        &["-xf", "../box.tar", "--one-top-level=../explicit"],
        None,
    );
    assert_eq!(fs::read(root.join("explicit/other")).unwrap(), b"archive");
    let unnamed = cmd(
        root,
        XCT,
        &["-xf", "-", "--one-top-level"],
        Some(&fs::read(root.join("box.tar")).unwrap()),
    );
    assert_eq!(unnamed.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&unnamed.stderr).contains("Cannot deduce top-level directory name")
    );
}

#[test]
fn gnu_tar_simple_and_numbered_backups_and_failure_rollback() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    if !gnu_tar(root) {
        eprintln!("skipping GNU tar backup naming");
        return;
    }
    make_restore_archive(&root.join("archive.tar"), &[("file", false)]);
    for (i, flags) in [
        &["--backup=simple", "--suffix=.old"][..],
        &["--backup=numbered"],
        &["--backup=existing"],
        &["--backup=none"],
    ]
    .into_iter()
    .enumerate()
    {
        let states = [("tar", "gnu"), (XCT, "rust")].map(|(tool, tag)| {
            let dir = root.join(format!("{tag}-{i}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("file"), b"prior").unwrap();
            fs::write(dir.join("file.~2~"), b"previous version").unwrap();
            let args = ["-xf", "../archive.tar"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            ok(&dir, tool, &args, None);
            ["file", "file.old", "file.~2~", "file.~3~"].map(|file| fs::read(dir.join(file)).ok())
        });
        assert_eq!(states[0], states[1], "{flags:?}");
    }

    fs::write(root.join("old-xct.tar"), b"keep this original archive").unwrap();
    let failure = cmd(
        root,
        XCT,
        &[
            "-c",
            "-I",
            "exit 1",
            "-f",
            "old-xct.tar",
            "--backup=numbered",
            "archive.tar",
        ],
        None,
    );
    assert!(!failure.status.success());
    assert_eq!(
        fs::read(root.join("old-xct.tar")).unwrap(),
        b"keep this original archive"
    );
    assert!(!root.join("old-xct.tar.~1~").exists());
    ok(
        root,
        XCT,
        &["-cf", "old-xct.tar", "--backup=numbered", "archive.tar"],
        None,
    );
    assert_eq!(
        fs::read(root.join("old-xct.tar.~1~")).unwrap(),
        b"keep this original archive"
    );
    assert_eq!(
        ok(root, "tar", &["-tf", "old-xct.tar"], None).stdout,
        b"archive.tar\n"
    );

    fs::create_dir(root.join("damaged")).unwrap();
    fs::write(root.join("damaged/file"), b"previous file").unwrap();
    let mut broken = fs::read(root.join("archive.tar")).unwrap();
    broken.truncate(515);
    fs::write(root.join("truncated.tar"), broken).unwrap();
    let failed = cmd(
        &root.join("damaged"),
        XCT,
        &["-xf", "../truncated.tar", "--backup=simple"],
        None,
    );
    assert!(!failed.status.success());
    assert_eq!(
        fs::read(root.join("damaged/file")).unwrap(),
        b"previous file"
    );
    assert!(!root.join("damaged/file~").exists());
}

#[test]
fn info_describes_every_format() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/sub")).unwrap();
    fs::write(root.join("src/a.txt"), vec![b'a'; 30_000]).unwrap();
    fs::write(root.join("src/sub/b.txt"), b"bee").unwrap();
    for (name, format) in [
        ("x.tar", "tar"),
        ("x.tar.zst", "tar.zst, seekable (1 frame)"),
        ("x.zip", "ZIP"),
        ("x.7z", "7z, solid"),
    ] {
        ok(root, XC, &["create", name, "src"], None);
        let text = String::from_utf8(ok(root, XC, &["info", name], None).stdout).unwrap();
        assert!(
            text.contains(&format!("Format:       {format}\n")),
            "{text}"
        );
        assert!(
            text.contains("Entries:      4 (2 files, 2 directories)\n"),
            "{text}"
        );
        assert!(
            text.contains("Unpacked:     30003 bytes (29.3 KiB)\n"),
            "{text}"
        );
        assert!(text.contains("Encrypted:    no\n"), "{text}");
        assert_eq!(text.contains("Packed:"), name == "x.zip", "{text}");

        let json = ok(root, XC, &["info", "--json", name], None).stdout;
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(value["files"], 2);
        assert_eq!(value["unpacked_size"], 30_003);
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for (name, format, encrypted) in [
        ("rar4.rar", "RAR", "no"),
        ("rar5.rar", "RAR5", "no"),
        ("rar4-encrypted.rar", "RAR", "2 entries"),
    ] {
        let path = fixtures.join(name);
        let text = String::from_utf8(ok(root, XC, &["info", path.to_str().unwrap()], None).stdout)
            .unwrap();
        assert!(
            text.contains(&format!("Format:       {format}\n")),
            "{text}"
        );
        assert!(
            text.contains(&format!("Encrypted:    {encrypted}\n")),
            "{text}"
        );
    }
    let missing = cmd(root, XC, &["info", "missing.zip"], None);
    assert!(!missing.status.success());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A ZIP of stored files with exactly these name bytes and flags.
fn raw_zip(members: &[(&[u8], u16, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, flags, data) in members {
        let offset = out.len() as u32;
        let fields = |out: &mut Vec<u8>| {
            out.extend(20u16.to_le_bytes());
            out.extend(flags.to_le_bytes());
            out.extend([0; 6]); // stored, time, date
            out.extend(crc32(data).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
        };
        out.extend(0x0403_4b50u32.to_le_bytes());
        fields(&mut out);
        out.extend(name);
        out.extend(data);
        central.extend(0x0201_4b50u32.to_le_bytes());
        central.extend(20u16.to_le_bytes()); // made by MS-DOS
        fields(&mut central);
        central.extend([0; 6]); // comment length, disk, internal attributes
        central.extend(0u32.to_le_bytes());
        central.extend(offset.to_le_bytes());
        central.extend(name);
    }
    let directory = out.len() as u32;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0; 4]);
    out.extend((members.len() as u16).to_le_bytes());
    out.extend((members.len() as u16).to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(directory.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

#[test]
fn legacy_zip_names_list_and_extract_correctly_in_the_c_locale() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    type Names<'a> = [(&'a [u8], &'a str); 2];
    let fixtures: [(&str, Names); 5] = [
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
        (
            "utf8-flagged",
            [
                ("naïve café.txt".as_bytes(), "naïve café.txt"),
                ("日本/写真.jpg".as_bytes(), "日本/写真.jpg"),
            ],
        ),
    ];
    for (label, names) in fixtures {
        let flags = if label == "utf8-flagged" { 0x800 } else { 0 };
        let archive = format!("{label}.zip");
        let members: Vec<_> = names
            .iter()
            .map(|&(raw, _)| (raw, flags, label.as_bytes()))
            .collect();
        fs::write(root.join(&archive), raw_zip(&members)).unwrap();

        let listed = ok(root, XC, &["list", &archive], None).stdout;
        let listed = String::from_utf8(listed).unwrap_or_else(|error| panic!("{label}: {error}"));
        for (_, name) in names {
            assert!(listed.lines().any(|line| line == name), "{label}: {listed}");
        }

        let into = format!("out-{label}");
        ok(root, XC, &["extract", &archive, "-C", &into], None);
        for (_, name) in names {
            let path = root.join(&into).join(name);
            assert_eq!(
                fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display())),
                label.as_bytes()
            );
        }
    }
}

#[test]
fn cat_writes_one_member_of_any_archive() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/sub")).unwrap();
    let big: Vec<u8> = (0..6_000_000u32)
        .flat_map(|n| (n % 977).to_le_bytes())
        .collect();
    fs::write(root.join("src/big.bin"), &big).unwrap();
    fs::write(root.join("src/sub/small.txt"), b"small\n").unwrap();
    let cache = root.join("cache");
    let cat = |archive: &str, members: &[&str]| {
        let mut command = Command::new(XC);
        command
            .arg("cat")
            .arg(archive)
            .args(members)
            .env("LC_ALL", "C")
            .env("XDG_CACHE_HOME", &cache)
            .current_dir(root);
        run_command(command, None)
    };
    for name in ["x.tar", "x.tar.zst", "x.tar.gz", "x.zip"] {
        ok(root, XC, &["create", name, "src"], None);
        // Twice: the second answers from the index cache.
        for _ in 0..2 {
            let out = cat(name, &["src/sub/small.txt", "./src/big.bin"]);
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout.len(), 6 + big.len(), "{name}");
            assert_eq!(&out.stdout[..6], b"small\n", "{name}");
            assert!(out.stdout[6..] == big[..], "{name}");
        }
        let missing = cat(name, &["src/nothing"]);
        assert!(!missing.status.success(), "{name}");
        assert!(
            String::from_utf8_lossy(&missing.stderr).contains("no member named src/nothing"),
            "{name}: {}",
            String::from_utf8_lossy(&missing.stderr)
        );
        assert!(!cat(name, &["src/sub"]).status.success(), "{name}");
    }
    assert!(cache.join("xc/index").is_dir());

    // The seekable tar.zst is still an ordinary one for zstd and GNU tar.
    let info = String::from_utf8(ok(root, XC, &["info", "x.tar.zst"], None).stdout).unwrap();
    assert!(
        info.contains("Format:       tar.zst, seekable (2 frames)\n"),
        "{info}"
    );
    if present("zstd") {
        ok(root, "zstd", &["-q", "-t", "x.tar.zst"], None);
    }
    if present("tar") && present("zstd") {
        let listed = ok(root, "tar", &["--zstd", "-tf", "x.tar.zst"], None).stdout;
        assert_eq!(
            String::from_utf8(listed).unwrap(),
            "src/\nsrc/sub/\nsrc/sub/small.txt\nsrc/big.bin\n"
        );
        let out = ok(
            root,
            "tar",
            &["--zstd", "-xOf", "x.tar.zst", "src/big.bin"],
            None,
        );
        assert!(out.stdout == big);
    }
}
