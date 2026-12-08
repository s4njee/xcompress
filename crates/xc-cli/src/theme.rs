//! Colours and glyphs for xc's terminal output, after later pip and the
//! xs record: crimson for work in progress and for errors, green for what
//! is done, greys for secondary text, and heavy-line bars.
//!
//! Colour only on a terminal, never with `NO_COLOR` or `TERM=dumb`: 24-bit
//! where `COLORTERM` says so, 256 colours otherwise. Glyphs fall back to
//! ASCII outside a UTF-8 locale.

use console::measure_text_width;

/// How many colours the terminal takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    None,
    Ansi256,
    TrueColor,
}

/// What a piece of text is, which decides its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Work in progress and errors: crimson.
    Accent,
    /// Finished work: green.
    Done,
    /// The unfilled part of a bar.
    Track,
    /// Secondary text: labels, separators, the ratio.
    Muted,
    /// Byte counts, green as pip shows them.
    Size,
    /// Times: elapsed and remaining.
    Time,
    /// Bold, in the text colour.
    Strong,
}

impl Role {
    /// 24-bit colour and its nearest of the 256.
    fn colour(self) -> Option<((u8, u8, u8), u8)> {
        Some(match self {
            Self::Accent => ((220, 20, 60), 161),
            Self::Done | Self::Size => ((81, 189, 96), 71),
            Self::Track => ((58, 58, 58), 237),
            Self::Muted => ((124, 124, 124), 243),
            Self::Time => ((34, 211, 238), 44),
            Self::Strong => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub depth: Depth,
    pub unicode: bool,
}

/// Whether the locale's character set is UTF-8.
fn utf8_locale() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .is_some_and(|value| {
            let value = value.to_string_lossy().to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

impl Theme {
    /// No colour, with the locale's glyphs: for logs and pipes.
    pub fn plain() -> Self {
        Self {
            depth: Depth::None,
            unicode: utf8_locale(),
        }
    }

    /// What a stream that is (`tty`) or is not a terminal can show.
    pub fn detect(tty: bool) -> Self {
        let env = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        let coloured =
            tty && env("NO_COLOR").is_none() && env("TERM").is_none_or(|term| term != "dumb");
        let depth = if !coloured {
            Depth::None
        } else if env("COLORTERM").is_some_and(|value| {
            let value = value.to_string_lossy();
            value == "truecolor" || value == "24bit"
        }) {
            Depth::TrueColor
        } else {
            Depth::Ansi256
        };
        Self {
            depth,
            unicode: utf8_locale(),
        }
    }

    fn start(&self, role: Role, bold: bool) -> Option<String> {
        if self.depth == Depth::None {
            return None;
        }
        let colour = role.colour().map(|((r, g, b), index)| match self.depth {
            Depth::TrueColor => format!("38;2;{r};{g};{b}"),
            _ => format!("38;5;{index}"),
        });
        let codes = match (bold || role == Role::Strong, colour) {
            (true, Some(colour)) => format!("1;{colour}"),
            (true, None) => "1".to_owned(),
            (false, Some(colour)) => colour,
            (false, None) => return None,
        };
        Some(format!("\x1b[{codes}m"))
    }

    /// `text` in `role`'s colour.
    pub fn paint(&self, role: Role, text: &str) -> String {
        self.style(role, false, text)
    }

    /// `text` in `role`'s colour, bold.
    pub fn bold(&self, role: Role, text: &str) -> String {
        self.style(role, true, text)
    }

    fn style(&self, role: Role, bold: bool, text: &str) -> String {
        match self.start(role, bold) {
            Some(start) if !text.is_empty() => format!("{start}{text}\x1b[0m"),
            _ => text.to_owned(),
        }
    }

    fn glyph(&self, unicode: &'static str, ascii: &'static str) -> &'static str {
        if self.unicode { unicode } else { ascii }
    }

    /// Joins fields: ` · `.
    pub fn separator(&self) -> String {
        format!(" {} ", self.paint(Role::Muted, self.glyph("·", "|")))
    }

    pub fn arrow(&self) -> &'static str {
        self.glyph("→", "->")
    }

    pub fn check(&self) -> &'static str {
        self.glyph("✓", "+")
    }

    pub fn ellipsis(&self) -> &'static str {
        self.glyph("…", "~")
    }

    /// Frame `n` of the spinner.
    pub fn spinner(&self, n: usize) -> &'static str {
        const BRAILLE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        const ASCII: [&str; 4] = ["|", "/", "-", "\\"];
        if self.unicode {
            BRAILLE[n % BRAILLE.len()]
        } else {
            ASCII[n % ASCII.len()]
        }
    }

    /// A bar `width` cells wide, `fraction` of it filled in `fill`: heavy
    /// lines, a half cell at the edge, and a track in grey. Without colour
    /// the track is a thin line, so the two parts still differ.
    pub fn bar(&self, fraction: f64, width: usize, fill: Role) -> String {
        let cells = fraction.clamp(0.0, 1.0) * width as f64;
        let full = (cells as usize).min(width);
        let half = full < width && cells - full as f64 >= 0.5;
        let rest = width - full - usize::from(half);
        let mut done = self.glyph("━", "#").repeat(full);
        if half {
            done.push_str(self.glyph("╸", ">"));
        }
        let track = if self.depth == Depth::None {
            self.glyph("─", "-")
        } else {
            self.glyph("━", "-")
        };
        format!(
            "{}{}",
            self.paint(fill, &done),
            self.paint(Role::Track, &track.repeat(rest))
        )
    }

    /// The tail of `text` that fits in `width` columns, after an ellipsis
    /// when it is cut, so that a path keeps its file name.
    pub fn fit_left(&self, text: &str, width: usize) -> String {
        if measure_text_width(text) <= width {
            return text.to_owned();
        }
        if width == 0 {
            return String::new();
        }
        let ellipsis = self.ellipsis();
        let room = width.saturating_sub(measure_text_width(ellipsis));
        let mut tail: Vec<char> = Vec::new();
        let mut used = 0;
        for c in text.chars().rev() {
            let w = measure_text_width(c.encode_utf8(&mut [0; 4]));
            if used + w > room {
                break;
            }
            used += w;
            tail.push(c);
        }
        let tail: String = tail.into_iter().rev().collect();
        format!("{ellipsis}{tail}")
    }

    /// An error in pip's layout: `error: code`, then the message with its
    /// causes under `×`, `│` and `╰─>`.
    pub fn error(&self, code: &str, layers: &[String]) -> String {
        let accent = |text: &str| self.paint(Role::Accent, text);
        let mut out = format!(
            "{} {}\n",
            self.bold(Role::Accent, "error:"),
            self.bold(Role::Strong, code)
        );
        let Some((first, rest)) = layers.split_first() else {
            return out;
        };
        out.push('\n');
        let indent = |text: &str, by: &str| text.replace('\n', &format!("\n{by}"));
        out.push_str(&format!(
            "{} {}\n",
            accent(self.glyph("×", "x")),
            indent(first, "  ")
        ));
        if let Some((last, middle)) = rest.split_last() {
            for layer in middle {
                out.push_str(&format!(
                    "{} {}\n",
                    accent(self.glyph("│", "|")),
                    indent(layer, "  ")
                ));
            }
            out.push_str(&format!(
                "{} {}\n",
                accent(self.glyph("╰─>", "`->")),
                indent(last, "    ")
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(depth: Depth, unicode: bool) -> Theme {
        Theme { depth, unicode }
    }

    #[test]
    fn bars_fill_in_half_cells_and_keep_their_width() {
        let plain = theme(Depth::None, true);
        assert_eq!(plain.bar(0.0, 4, Role::Accent), "────");
        assert_eq!(plain.bar(0.5, 4, Role::Accent), "━━──");
        assert_eq!(plain.bar(0.625, 4, Role::Accent), "━━╸─");
        assert_eq!(plain.bar(1.0, 4, Role::Accent), "━━━━");
        assert_eq!(plain.bar(7.0, 4, Role::Accent), "━━━━");
        assert_eq!(
            theme(Depth::None, false).bar(0.625, 4, Role::Accent),
            "##>-"
        );
        let colour = theme(Depth::TrueColor, true).bar(0.5, 4, Role::Accent);
        assert_eq!(
            colour,
            "\x1b[38;2;220;20;60m━━\x1b[0m\x1b[38;2;58;58;58m━━\x1b[0m"
        );
        assert_eq!(measure_text_width(&colour), 4);
        assert!(
            theme(Depth::Ansi256, true)
                .bar(1.0, 2, Role::Done)
                .contains("38;5;71")
        );
    }

    #[test]
    fn long_paths_keep_their_end() {
        let t = theme(Depth::None, true);
        assert_eq!(
            t.fit_left("project/data/server.log", 40),
            "project/data/server.log"
        );
        assert_eq!(t.fit_left("project/data/server.log", 12), "…/server.log");
        assert_eq!(measure_text_width(&t.fit_left("漢字漢字漢字.txt", 7)), 7);
        assert_eq!(theme(Depth::None, false).fit_left("abcdef", 4), "~def");
    }

    #[test]
    fn errors_read_like_pip() {
        let t = theme(Depth::None, true);
        assert_eq!(
            t.error("io", &["opening x.zip".into(), "No such file".into()]),
            "error: io\n\n× opening x.zip\n╰─> No such file\n"
        );
        assert_eq!(
            t.error("corrupt", &["a".into(), "b".into(), "c\nd".into()]),
            "error: corrupt\n\n× a\n│ b\n╰─> c\n    d\n"
        );
        assert_eq!(
            t.error("conflict", &["exists".into()]),
            "error: conflict\n\n× exists\n"
        );
        let coloured = theme(Depth::Ansi256, true).error("io", &["x".into()]);
        assert!(coloured.starts_with("\x1b[1;38;5;161merror:\x1b[0m \x1b[1mio\x1b[0m"));
    }
}
