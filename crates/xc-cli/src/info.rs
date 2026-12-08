//! `xc info`: facts about a whole archive (backlog BRW-5).

use crate::stdout;
use crate::theme::{Role, Theme};
use std::io::{IsTerminal, Write};
use std::path::Path;
use xc_core::Result;
use xc_core::browse::{ArchiveIndex, ArchiveInfo};

pub fn run(archive: &Path, json: bool) -> Result<()> {
    let info = ArchiveIndex::open(archive)?.info();
    let mut out = stdout::stdout();
    if json {
        serde_json::to_writer_pretty(&mut out, &info).map_err(std::io::Error::from)?;
        writeln!(out)?;
    } else {
        let theme = Theme::detect(std::io::stdout().is_terminal());
        out.write_all(paint(&render(&info), &theme).as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

/// `report` with its labels muted.
fn paint(report: &str, theme: &Theme) -> String {
    report
        .lines()
        .map(|line| match line.split_once(": ") {
            Some((label, value)) if !line.starts_with(' ') => {
                let spaces = value.len() - value.trim_start().len();
                format!(
                    "{}{}{}\n",
                    theme.paint(Role::Muted, &format!("{label}:")),
                    " ".repeat(spaces + 1),
                    value.trim_start()
                )
            }
            _ => format!("{line}\n"),
        })
        .collect()
}

/// A byte count, exact and then in binary units.
fn bytes(n: u64) -> String {
    let exact = if n == 1 {
        "1 byte".to_owned()
    } else {
        format!("{n} bytes")
    };
    if n < 1024 {
        return exact;
    }
    let mut value = n as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!("{exact} ({value:.1} {unit})")
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The report, one `Label: value` line per fact.
pub fn render(info: &ArchiveInfo) -> String {
    let mut lines: Vec<(&str, String)> = vec![("Archive", info.path.display().to_string())];
    let solid = match info.solid {
        Some(true) => ", solid",
        Some(false) => "",
        None => ", solid or not: unknown",
    };
    let seekable = info
        .frames
        .map(|frames| format!(", seekable ({})", plural(frames, "frame", "frames")))
        .unwrap_or_default();
    lines.push(("Format", format!("{}{solid}{seekable}", info.format_name)));
    lines.push((
        "Entries",
        format!(
            "{} ({}, {})",
            info.entries,
            plural(info.files, "file", "files"),
            plural(info.directories, "directory", "directories")
        ),
    ));
    lines.push(("Unpacked", bytes(info.unpacked_size)));
    if let Some(packed) = info.packed_size {
        lines.push(("Packed", bytes(packed)));
    }
    let ratio = info
        .ratio
        .map(|ratio| format!(", {:.1}% of unpacked", ratio * 100.0))
        .unwrap_or_default();
    lines.push((
        "Archive size",
        format!("{}{ratio}", bytes(info.archive_size)),
    ));
    let encrypted = match (info.encrypted_headers, info.encrypted_entries) {
        (false, 0) => "no".to_owned(),
        (true, 0) => "the list of entries".to_owned(),
        (headers, n) => format!(
            "{}{}",
            plural(n, "entry", "entries"),
            if headers {
                " and the list of entries"
            } else {
                ""
            }
        ),
    };
    lines.push(("Encrypted", encrypted));
    if info.multi_volume {
        lines.push(("Volumes", "one volume of several".to_owned()));
    }
    if info.prefix > 0 {
        lines.push((
            "Prefix",
            format!("{} before the archive", bytes(info.prefix)),
        ));
    }
    if let Some(creator) = &info.creator {
        lines.push(("Created by", creator.clone()));
    }
    if let Some(comment) = &info.comment {
        // Keep the report one line per fact: indent a comment's later lines.
        let comment = comment
            .chars()
            .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
            .collect::<String>()
            .replace('\n', "\n              ");
        lines.push(("Comment", comment));
    }
    let mut out = String::new();
    for (label, value) in lines {
        out.push_str(&format!("{:<14}{value}\n", format!("{label}:")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_exactly_then_in_units() {
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(1023), "1023 bytes");
        assert_eq!(bytes(1536), "1536 bytes (1.5 KiB)");
        assert_eq!(bytes(10 << 30), "10737418240 bytes (10.0 GiB)");
    }
}
