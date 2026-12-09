//! Date options shared by the GNU tar command-line emulation.
use super::{format_date, usage};
use anyhow::Result;
use filetime::FileTime;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(super) const MIN_TIME: FileTime = FileTime::from_unix_time(i64::MIN, 0);

pub(super) fn report_timestamp<const UTC: bool>(path: &Path, stamp: FileTime) {
    if stamp.unix_seconds() < 0 {
        eprintln!(
            "xct: {}: implausibly old time stamp {}",
            path.display(),
            format_date(Some(stamp), true, UTC)
        );
    } else {
        let now = FileTime::now();
        if stamp <= now {
            return;
        }
        let nanos = |time: FileTime| {
            i128::from(time.unix_seconds()) * 1_000_000_000 + i128::from(time.nanoseconds())
        };
        let difference = nanos(stamp) - nanos(now);
        let seconds = difference / 1_000_000_000;
        let fraction = format!("{:09}", difference % 1_000_000_000);
        let fraction = fraction.trim_end_matches('0');
        let duration = if fraction.is_empty() {
            seconds.to_string()
        } else {
            format!("{seconds}.{fraction}")
        };
        eprintln!(
            "xct: {}: time stamp {} is {duration} s in the future",
            path.display(),
            format_date(Some(stamp), true, UTC)
        );
    }
}

#[derive(Clone, Copy)]
pub(super) struct Threshold {
    pub time: FileTime,
    pub ctime: bool,
    pub in_env: bool,
}

impl Threshold {
    pub fn retains(self, metadata: &Metadata) -> bool {
        xc_core::times::modified(metadata) >= self.time
            || (self.ctime
                && FileTime::from_unix_time(metadata.ctime(), metadata.ctime_nsec() as u32)
                    >= self.time)
    }
}

#[derive(Default)]
pub(super) struct Report(Vec<(&'static str, OsString, FileTime)>);

impl Report {
    pub fn resolve(
        &mut self,
        option: &'static str,
        arg: &OsStr,
        fallback: FileTime,
        utc: bool,
    ) -> Result<Option<FileTime>> {
        // GNU treats only arguments starting with a slash or dot as sample
        // paths. In particular, `-C` doesn't change the directory for these.
        if matches!(arg.as_bytes().first(), Some(b'/' | b'.')) {
            let path = Path::new(arg);
            let meta = path.metadata().map_err(|error| {
                let description = error.to_string();
                let suffix = error.raw_os_error().map(|n| format!(" (os error {n})"));
                let description = suffix
                    .as_deref()
                    .and_then(|suffix| description.strip_suffix(suffix))
                    .unwrap_or(&description);
                usage(
                    2,
                    format!(
                        "{}: Cannot stat: {description}\nxct: Date sample file not found",
                        path.display()
                    ),
                )
            })?;
            return Ok(Some(xc_core::times::modified(&meta)));
        }
        let stamp = arg
            .as_bytes()
            .strip_prefix(b"@")
            .and_then(|seconds| xc_core::tarball::parse_time(seconds).ok())
            .or_else(|| {
                let parsed = parse_datetime::parse_datetime(arg.to_str()?).ok()?;
                Some(FileTime::from_unix_time(
                    parsed.unix_epoch_second(),
                    parsed.subsec_nanosecond() as u32,
                ))
            });
        if let Some(stamp) = stamp {
            self.0.push((option, arg.to_owned(), stamp));
        } else {
            let stamp = if fallback == MIN_TIME {
                // GNU's uninitialized timespec is i64::MIN with tv_nsec=-1.
                "-9223372036854775807".to_owned()
            } else {
                format_date(Some(fallback), false, utc)
            };
            eprintln!(
                "xct: Substituting {stamp} for unknown date format '{}'",
                arg.to_string_lossy()
            );
        }
        Ok(stamp)
    }

    pub fn print(&self, utc: bool) {
        for (option, arg, stamp) in self.0.iter().rev() {
            let rendered = format_date(Some(*stamp), true, utc);
            if arg != OsStr::new(&rendered) {
                eprintln!(
                    "xct: Option {option}: Treating date '{}' as {rendered}",
                    arg.to_string_lossy()
                );
            }
        }
    }
}
