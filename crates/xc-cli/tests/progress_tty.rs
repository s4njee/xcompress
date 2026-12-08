#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const XC: &str = env!("CARGO_BIN_EXE_xc");
const XCT: &str = env!("CARGO_BIN_EXE_xct");

fn pty(columns: u16) -> (File, File) {
    let size = libc::winsize {
        ws_row: 24,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes these two descriptors; no terminal name or mode change is requested.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    };
    assert_eq!(result, 0, "openpty: {}", io::Error::last_os_error());
    // SAFETY: openpty succeeded and each descriptor is now owned by exactly one File.
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    (master, slave)
}

fn attach_terminal(child: &mut Command, master: &File, slave: &File) {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: these are exclusively owned test descriptors.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    let fd = slave.as_raw_fd();
    // SAFETY: the child uses only system calls before exec. The slave
    // remains open in the parent while spawn runs its pre_exec hook.
    unsafe {
        child.pre_exec(move || {
            if libc::setsid() == -1 || libc::ioctl(fd, libc::TIOCSCTTY, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn read_prompt(input: &mut (impl Read + std::os::fd::AsRawFd), expected: &[u8]) {
    let mut actual = Vec::with_capacity(expected.len());
    while actual.len() < expected.len() {
        let mut poll = libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll points to one initialized descriptor record.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1, "{actual:?}");
        let mut buffer = [0; 64];
        let want = (expected.len() - actual.len()).min(buffer.len());
        let count = input.read(&mut buffer[..want]).unwrap();
        assert!(count > 0, "child closed after {actual:?}");
        actual.extend_from_slice(&buffer[..count]);
    }
    assert_eq!(actual, expected);
}

#[test]
fn xct_interactive_reads_controlling_tty_for_archive_stdin() {
    use std::io::Write;
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("first"), b"approved").unwrap();
    fs::write(root.join("second"), b"declined").unwrap();
    let archive = Command::new(XCT)
        .current_dir(root)
        .env_remove("TAR_OPTIONS")
        .args(["-cf", "archive", "first", "second"])
        .output()
        .unwrap();
    assert!(archive.status.success());
    let (mut master, slave) = pty(80);
    let mut child = Command::new(XCT);
    child
        .current_dir(root)
        .env("LC_ALL", "C")
        .env_remove("TAR_OPTIONS")
        .args(["-xwOf", "-"])
        .stdin(Stdio::from(File::open(root.join("archive")).unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    attach_terminal(&mut child, &master, &slave);
    let mut child = child.spawn().unwrap();
    drop(slave);
    let mut prompts = child.stderr.take().unwrap();
    for (expected, reply) in [
        (b"extract 'first'?".as_slice(), b"yes\n".as_slice()),
        (b"extract 'second'?".as_slice(), b"no\n".as_slice()),
    ] {
        read_prompt(&mut prompts, expected);
        master.write_all(reply).unwrap();
    }
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success());
    assert_eq!(done.stdout, b"approved");

    let mut detached = Command::new(XCT);
    detached
        .current_dir(root)
        .env("LC_ALL", "C")
        .env_remove("TAR_OPTIONS")
        .args(["-xwf", "-"])
        .stdin(Stdio::from(File::open(root.join("archive")).unwrap()));
    // SAFETY: setsid is the only operation before exec.
    unsafe {
        detached.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let rejected = detached.output().unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("/dev/tty: Cannot open"));
}

#[test]
fn xct_interactive_volume_script_keeps_file_list_stdin_separate_from_tty_replies() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("large"), [72; 4600]).unwrap();
    fs::write(root.join("skip"), b"declined").unwrap();
    fs::write(root.join("files"), b"large\nskip\n").unwrap();
    let chooser = "printf 'part%s\n' \"$TAR_VOLUME\" >&\"$TAR_FD\"";
    let (mut master, slave) = pty(80);
    let mut command = Command::new(XCT);
    command
        .current_dir(root)
        .env("LC_ALL", "C")
        .env_remove("TAR_OPTIONS")
        .args([
            "-cwM", "-b2", "-L2", "-f", "part1", "-F", chooser, "-T", "-",
        ])
        .stdin(Stdio::from(File::open(root.join("files")).unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    attach_terminal(&mut command, &master, &slave);
    let mut child = command.spawn().unwrap();
    drop(slave);
    let mut prompts = child.stdout.take().unwrap();
    read_prompt(&mut prompts, b"add 'large'?");
    master.write_all(b"yes\n").unwrap();
    read_prompt(&mut prompts, b"add 'skip'?");
    assert_eq!(fs::metadata(root.join("part2")).unwrap().len(), 2048);
    master.write_all(b"no\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let restored = Command::new(XCT)
        .current_dir(root)
        .env_remove("TAR_OPTIONS")
        .args(["-xOM", "-b2", "-f", "part1", "-F", chooser])
        .output()
        .unwrap();
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(restored.stdout, [72; 4600]);
}

fn capture(root: &Path, columns: u16, mode: &str, throttle: bool) -> (Vec<u8>, String) {
    use std::os::fd::AsRawFd;
    let (mut master, slave) = pty(columns);
    // SAFETY: F_SETFD only changes this test descriptor. The master must not be inherited by xc.
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
        0
    );
    let mut child = Command::new(XC)
        .current_dir(root)
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .env_remove("COLUMNS")
        .args([
            "create",
            "-",
            "--format=tar.gz",
            "--level=0",
            "--progress",
            mode,
            "one-漢字-and-a-long-filename",
            "two-another-long-filename",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave))
        .spawn()
        .unwrap();
    let terminal = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut block = [0; 4096];
        loop {
            match master.read(&mut block) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&block[..n]),
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("reading progress PTY: {error}"),
            }
        }
        String::from_utf8(bytes).unwrap()
    });
    let mut output = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    loop {
        if (&mut stdout)
            .take(64 * 1024)
            .read_to_end(&mut output)
            .unwrap()
            == 0
        {
            break;
        }
        if throttle {
            thread::sleep(Duration::from_millis(4));
        }
    }
    let status = child.wait().unwrap();
    let terminal = terminal.join().unwrap();
    assert!(status.success(), "{terminal}");
    (output, terminal)
}

/// `text` cut into rows of `width` columns, as a terminal wraps it.
fn rows_of(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = console::measure_text_width(c.encode_utf8(&mut [0; 4]));
        if used + w > width {
            rows.push(String::new());
            used = 0;
        }
        rows.last_mut().unwrap().push(c);
        used += w;
    }
    rows
}

fn positive_rate(frame: &str) -> bool {
    let mut previous = "";
    for field in frame.split_whitespace() {
        if let Some(prefix) = field.strip_suffix("MiB/s") {
            let number = if prefix.is_empty() { previous } else { prefix };
            if number.parse::<f64>().is_ok_and(|rate| rate > 0.0) {
                return true;
            }
        }
        previous = field;
    }
    false
}

#[test]
fn wide_and_narrow_terminals_show_two_live_rows_and_keep_stdout_valid() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = ["one-漢字-and-a-long-filename", "two-another-long-filename"];
    const SIZE: u64 = 3 * 1024 * 1024;
    for name in inputs {
        File::create(dir.path().join(name))
            .unwrap()
            .set_len(SIZE)
            .unwrap();
    }
    for width in [36, 104] {
        let (archive, rendered) = capture(dir.path(), width, "auto", true);
        let text = console::strip_ansi_codes(&rendered);
        assert!(
            text.starts_with(
                "Creating standard output from one-漢字-and-a-long-filename \
                 and two-another-long-filename"
            ),
            "{text}"
        );
        assert!(text.contains("one-") && text.contains("two-"), "{text}");
        assert!(
            text.contains("Finalizing archive") && text.contains("Finishing compression"),
            "{text}"
        );
        // indicatif pads each row to the terminal's width and lets it wrap,
        // so cut what it wrote into rows. Every row leaves the last column
        // blank, and an entry's row puts its size just before it.
        let rows: Vec<String> = text
            .split(['\n', '\r'])
            .flat_map(|segment| rows_of(segment, usize::from(width)))
            .collect();
        let entries = rows
            .iter()
            .filter(|row| row.starts_with("  ") && !row.starts_with("    "))
            .filter(|row| row.contains("-filename"))
            .inspect(|row| {
                assert!(row.ends_with("MiB ") || row.ends_with(" B "), "{row:?}");
            })
            .count();
        let totals = rows
            .iter()
            .filter(|row| row.starts_with("    ") && row.contains("MiB/s"))
            .inspect(|row| {
                assert!(row.ends_with(' '), "{row:?}");
                assert!(row.contains("ratio "), "{row}");
            })
            .count();
        assert!(entries > 2 && totals > 2, "{text}");
        if width >= 80 {
            assert!(text.contains('━') && text.contains('─'), "{text}");
        }
        // The final line contains an average. Require a real live sample in a frame too.
        assert!(
            rows.iter()
                .filter(|row| row.starts_with("    "))
                .any(|row| positive_rate(row)),
            "{text}"
        );
        let ratio = format!(
            "ratio {:.1}%",
            archive.len() as f64 * 100.0 / (SIZE * 2) as f64
        );
        assert!(text.lines().last().unwrap().ends_with(&ratio), "{text}");

        let mut tar = tar::Archive::new(flate2::read::MultiGzDecoder::new(archive.as_slice()));
        let mut unpacked = Vec::new();
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().into_owned();
            assert_eq!(io::copy(&mut entry, &mut io::sink()).unwrap(), SIZE);
            unpacked.push(name);
        }
        assert_eq!(unpacked, inputs.map(std::path::PathBuf::from));
    }

    let (_, hidden) = capture(dir.path(), 80, "never", false);
    assert!(hidden.is_empty(), "{hidden}");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
