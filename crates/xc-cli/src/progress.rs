//! Terminal rendering of the engine's progress reports, in the manner of
//! later pip: a header naming the job, a spinner row for the current
//! entry, and a heavy-line bar for the total, crimson while it runs. When
//! the job ends, the bar stays, filled and green, above a summary. Not on
//! a terminal, it prints a pair of log lines now and then instead.

use crate::theme::{Role, Theme};
use console::{Term, measure_text_width, truncate_str};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xc_core::progress::{Event, Meter, Observer, Phase, Progress};

const FRAME: Duration = Duration::from_millis(80);
const LOG_INTERVAL: Duration = Duration::from_millis(750);
/// The bar's widest and narrowest; pip's is 40.
const MAX_BAR: usize = 40;
const MIN_BAR: usize = 10;
/// The total row starts under the entry's name.
const INDENT: &str = "    ";
/// Columns that a log line's entry and total rows may use.
const LOG_WIDTH: usize = 100;

#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum Mode {
    #[default]
    Auto,
    Always,
    Never,
}

/// What the job is, for its header and summary.
pub struct Job {
    /// Shown while it runs, such as "Creating".
    pub doing: &'static str,
    /// Shown when it is done, such as "Created".
    pub done: &'static str,
    /// What it writes: a path, or "standard output".
    pub target: String,
    /// Where it reads from, shown after the target.
    pub from: Option<String>,
}

/// Renders progress on standard error. Dropping the last handle clears the
/// live rows.
struct Terminal(Mutex<State>);

struct Bars {
    terminal: Term,
    multi: MultiProgress,
    entry: ProgressBar,
    total: ProgressBar,
}

impl Bars {
    fn new(terminal: Term) -> Self {
        let multi = MultiProgress::with_draw_target(ProgressDrawTarget::stderr_with_hz(15));
        let entry = multi.add(ProgressBar::new_spinner());
        let total = multi.add(ProgressBar::new_spinner());
        // Each row is one pre-sized message, so a redraw never shows half
        // of an update, even on a narrow terminal.
        for bar in [&entry, &total] {
            bar.set_style(ProgressStyle::with_template("{msg}").expect("static progress style"));
        }
        Self {
            terminal,
            multi,
            entry,
            total,
        }
    }

    fn draw(&self, entry: String, total: String, force: bool) {
        self.entry.set_message(entry);
        self.total.set_message(total);
        if force {
            self.total.force_draw();
        }
    }

    fn clear(self) {
        let _ = self.multi.clear();
        self.multi.set_draw_target(ProgressDrawTarget::hidden());
    }
}

struct State {
    bars: Option<Bars>,
    meter: Meter,
    drawn_at: Instant,
    theme: Theme,
    job: Job,
}

impl Drop for State {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Start rendering progress for `job` on standard error, as `mode` and the
/// terminal allow. Returns an inactive handle when nothing should be shown.
pub fn terminal(mode: Mode, job: Job) -> Progress {
    let tty = io::stderr().is_terminal();
    if matches!(mode, Mode::Never) || matches!(mode, Mode::Auto) && !tty {
        return Progress::default();
    }
    let live = tty && std::env::var_os("TERM").is_none_or(|term| term != "dumb");
    let bars = live.then(|| Bars::new(Term::stderr()));
    let theme = if live {
        Theme::detect(true)
    } else {
        Theme::plain()
    };
    let _ = writeln!(io::stderr().lock(), "{}", header(&job, &theme));
    let now = Instant::now();
    let mut state = State {
        bars,
        meter: Meter::new(now),
        drawn_at: now,
        theme,
        job,
    };
    state.draw(true);
    Progress::new(Arc::new(Terminal(Mutex::new(state))))
}

/// "Creating backup.tar.zst from project/".
fn header(job: &Job, theme: &Theme) -> String {
    let from = job.from.as_ref().map_or_else(String::new, |from| {
        format!(" {} {from}", theme.paint(Role::Muted, "from"))
    });
    format!(
        "{} {}{from}",
        theme.bold(Role::Accent, job.doing),
        job.target
    )
}

impl Terminal {
    fn with(&self, f: impl FnOnce(&mut State)) {
        // A panic while drawing must not silence later progress.
        f(&mut self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()));
    }
}

impl Observer for Terminal {
    fn event(&self, event: Event) {
        self.with(|s| {
            let first_entry = s.meter.entry.is_none();
            let input = s.meter.input;
            s.meter.apply(&event, Instant::now());
            match event {
                Event::EntryStarted { .. } => s.draw(first_entry),
                Event::EntryFinished { .. } => s.draw(false),
                // Output alone and an external helper's final count wait for
                // the next frame.
                Event::Bytes { .. } if s.meter.input != input && !s.meter.external => {
                    s.draw(false);
                }
                // Reading starts right after the totals; the first entry draws.
                Event::Phase(Phase::Compressing) => {}
                Event::Phase(_) => s.draw(true),
                Event::Finished(_) => s.summary(),
                _ => {}
            }
        });
    }
}

impl State {
    fn summary(&mut self) {
        let now = Instant::now();
        let meter = &self.meter;
        let theme = self.theme;
        let rate = meter.average_rate(now);
        let elapsed = now.duration_since(meter.started);
        let (input, output) = (meter.input, meter.output);
        let width = self.bars.as_ref().map(|bars| columns(&bars.terminal));
        self.clear();
        let mut stderr = io::stderr().lock();

        if let Some(width) = width {
            // The bar stays, finished, as pip leaves it.
            let tail = format!(
                "{} {}",
                theme.paint(Role::Size, &amount(input)),
                theme.paint(Role::Time, &format!("in {}", seconds(elapsed)))
            );
            let room = width.saturating_sub(INDENT.len() + 1 + measure_text_width(&tail));
            if room >= MIN_BAR {
                let bar = theme.bar(1.0, room.min(MAX_BAR), Role::Done);
                let _ = writeln!(stderr, "{INDENT}{bar} {tail}");
            }
        }

        let fields = [
            format!(
                "{} {}",
                theme.bold(Role::Done, self.job.done),
                self.job.target
            ),
            format!(
                "{} {} {}",
                theme.paint(Role::Size, &amount(input)),
                theme.paint(Role::Muted, theme.arrow()),
                theme.paint(Role::Size, &amount(output))
            ),
            theme.paint(Role::Accent, &rate_text(rate, false)),
            theme.paint(Role::Muted, &format!("ratio {}", ratio(input, output))),
        ];
        // Never cut the final numbers: start a new line instead.
        let width = width.filter(|&width| width >= 16).unwrap_or(usize::MAX);
        let separator = theme.separator();
        let mut line = String::new();
        for field in fields {
            if !line.is_empty()
                && measure_text_width(&line)
                    + measure_text_width(&separator)
                    + measure_text_width(&field)
                    > width
            {
                let _ = writeln!(stderr, "{line}");
                line.clear();
            }
            if !line.is_empty() {
                line.push_str(&separator);
            }
            line.push_str(&field);
        }
        let _ = writeln!(stderr, "{line}");
    }

    fn clear(&mut self) {
        if let Some(bars) = self.bars.take() {
            bars.clear();
        }
    }

    fn draw(&mut self, force: bool) {
        let now = Instant::now();
        let interval = if self.bars.is_some() {
            FRAME
        } else {
            LOG_INTERVAL
        };
        if !force && now.duration_since(self.drawn_at) < interval {
            return;
        }
        self.drawn_at = now;
        self.meter.sample(now);
        let frame =
            (now.duration_since(self.meter.started).as_millis() / FRAME.as_millis()) as usize;

        if let Some(bars) = &self.bars {
            let width = columns(&bars.terminal);
            let entry = entry_row(&self.meter, &self.theme, width, frame);
            let total = total_row(&self.meter, &self.theme, width, true);
            bars.draw(entry, total, force);
        } else {
            // A log has no spinner: "File name  size", as before.
            let entry = match &self.meter.entry {
                Some(file) => format!(
                    "{}  {}",
                    file.path.to_string_lossy().escape_debug(),
                    size_progress(file.read, file.expected)
                ),
                None => self.meter.phase.label().to_owned(),
            };
            let total = total_row(&self.meter, &self.theme, LOG_WIDTH, false);
            let _ = writeln!(
                io::stderr().lock(),
                "File {}\nTotal {}  {}",
                theme_fit(&self.theme, &entry),
                self.meter.phase.label(),
                total.trim_start()
            );
        }
    }
}

/// A log line's entry, cut to [`LOG_WIDTH`] from the left.
fn theme_fit(theme: &Theme, entry: &str) -> String {
    theme.fit_left(entry, LOG_WIDTH)
}

fn columns(terminal: &Term) -> usize {
    // Avoid the terminal's right-margin autowrap when indicatif rewinds lines.
    usize::from(terminal.size().1).saturating_sub(1)
}

/// The current entry: a spinner, or a check once it is done, its path, and
/// its bytes at the right edge. Between entries, the phase.
fn entry_row(meter: &Meter, theme: &Theme, width: usize, frame: usize) -> String {
    let spinner = theme.paint(Role::Accent, theme.spinner(frame));
    let Some(file) = &meter.entry else {
        let row = format!("  {spinner} {}", meter.phase.label());
        return truncate_str(&row, width, theme.ellipsis()).into_owned();
    };
    let mark = if file.done {
        theme.paint(Role::Done, theme.check())
    } else {
        spinner
    };
    let full = size_progress(file.read, file.expected);
    let compact = compact_progress(file.read, file.expected);
    let name: String = file
        .path
        .to_string_lossy()
        .chars()
        .flat_map(char::escape_debug)
        .collect();
    // Indent, mark and a space before the name; two spaces after it.
    for size in [&full, &compact] {
        let fixed = 2 + 1 + 1 + 2 + measure_text_width(size);
        if fixed + 4 <= width {
            let name = theme.fit_left(&name, width - fixed);
            let pad = " ".repeat(width - fixed - measure_text_width(&name));
            return format!("  {mark} {name}{pad}  {}", theme.paint(Role::Size, size));
        }
    }
    let row = format!("  {mark} {}", theme.paint(Role::Size, &compact));
    truncate_str(&row, width, theme.ellipsis()).into_owned()
}

/// The total: a bar when it fits, then the percentage, bytes, rate, time
/// left and the live ratio, dropping the least needed first. The rate and
/// ratio stay longest.
fn total_row(meter: &Meter, theme: &Theme, width: usize, bar: bool) -> String {
    if meter.external {
        let message = if width >= 36 {
            "live rate and ratio unavailable"
        } else {
            "rate —  ratio —"
        };
        let row = format!("{INDENT}{}", theme.paint(Role::Muted, message));
        return truncate_str(&row, width, theme.ellipsis()).into_owned();
    }

    let percent = meter.percent().map(|p| (Role::Strong, format!("{p}%")));
    let bytes = (Role::Size, size_progress(meter.input, meter.expected));
    let compact_bytes = (Role::Size, compact_progress(meter.input, meter.expected));
    let rate = (Role::Accent, rate_text(meter.rate, false));
    let compact_rate = (Role::Accent, rate_text(meter.rate, true));
    let eta = meter
        .eta()
        .filter(|_| meter.rate.is_some())
        .map(|left| (Role::Time, format!("eta {}", clock(left))));
    let ratio = (Role::Muted, format!("ratio {}", live_ratio(meter)));

    let with = |fields: &[Option<&(Role, String)>]| -> Vec<(Role, String)> {
        fields
            .iter()
            .flatten()
            .map(|&field| field.clone())
            .collect()
    };
    let p = percent.as_ref();
    let candidates = [
        with(&[p, Some(&bytes), Some(&rate), eta.as_ref(), Some(&ratio)]),
        with(&[p, Some(&bytes), Some(&rate), Some(&ratio)]),
        with(&[p, Some(&compact_bytes), Some(&rate), Some(&ratio)]),
        with(&[p, Some(&rate), Some(&ratio)]),
        with(&[p, Some(&compact_rate), Some(&ratio)]),
        with(&[Some(&compact_rate), Some(&ratio)]),
    ];
    let text_width = |fields: &[(Role, String)]| {
        fields
            .iter()
            .map(|(_, text)| measure_text_width(text))
            .sum::<usize>()
            + fields.len().saturating_sub(1)
    };
    let paint = |fields: &[(Role, String)]| {
        fields
            .iter()
            .map(|(role, text)| theme.paint(*role, text))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let fraction = match (meter.expected, meter.percent()) {
        (Some(expected), _) if expected > 0 => meter.input as f64 / expected as f64,
        (_, Some(percent)) => percent as f64 / 100.0,
        _ => 0.0,
    };
    if bar && meter.expected.is_some() {
        for fields in &candidates {
            let room = width.saturating_sub(INDENT.len() + 1 + text_width(fields));
            if room >= MIN_BAR {
                let bar = theme.bar(fraction, room.min(MAX_BAR), Role::Accent);
                return format!("{INDENT}{bar} {}", paint(fields));
            }
        }
    }
    for fields in &candidates {
        if INDENT.len() + text_width(fields) <= width {
            return format!("{INDENT}{}", paint(fields));
        }
    }
    let essentials = &candidates[candidates.len() - 1];
    truncate_str(&paint(essentials), width, theme.ellipsis()).into_owned()
}

/// The unit for `bytes`: its divisor and name.
fn unit(bytes: u64) -> (f64, &'static str) {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let power = (bytes.max(1).ilog2() / 10) as usize;
    ((1u64 << (10 * power)) as f64, UNITS[power])
}

/// "42.1 MiB", or "512 B".
fn amount(bytes: u64) -> String {
    match unit(bytes) {
        (_, "B") => format!("{bytes} B"),
        (scale, name) => format!("{:.1} {name}", bytes as f64 / scale),
    }
}

/// "101.8/213.2 MiB", in the unit of the larger.
fn size_progress(bytes: u64, limit: Option<u64>) -> String {
    let Some(limit) = limit else {
        return amount(bytes);
    };
    match unit(bytes.max(limit)) {
        (_, "B") => format!("{bytes}/{limit} B"),
        (scale, name) => format!(
            "{:.1}/{:.1} {name}",
            bytes as f64 / scale,
            limit as f64 / scale
        ),
    }
}

/// "3/6M": the narrowest form.
fn compact_progress(bytes: u64, limit: Option<u64>) -> String {
    let largest = bytes.max(limit.unwrap_or(0));
    let units = ['B', 'K', 'M', 'G', 'T', 'P', 'E'];
    let unit = usize::try_from(largest.max(1).ilog2() / 10).unwrap();
    let scale = (1u64 << (10 * unit)) as f64;
    let number = |value: u64| {
        if unit == 0 {
            value.to_string()
        } else {
            let number = format!("{:.1}", value as f64 / scale);
            number.strip_suffix(".0").unwrap_or(&number).to_owned()
        }
    };
    let unit = units[unit];
    match limit {
        Some(limit) => format!("{}/{}{unit}", number(bytes), number(limit)),
        None => format!("{}{unit}", number(bytes)),
    }
}

fn rate_text(bytes: Option<f64>, compact: bool) -> String {
    let value = bytes.map_or_else(
        || "—".to_owned(),
        |bytes| format!("{:.1}", bytes / (1024.0 * 1024.0)),
    );
    if compact {
        format!("{value}MiB/s")
    } else {
        format!("{value} MiB/s")
    }
}

/// pip's clock: "0:00:03".
fn clock(time: Duration) -> String {
    let s = time.as_secs_f64().round() as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// "0.42 s", "5.2 s" or "2:31".
fn seconds(time: Duration) -> String {
    let s = time.as_secs_f64();
    if s < 1.0 {
        format!("{s:.2} s")
    } else if s < 60.0 {
        format!("{s:.1} s")
    } else {
        let s = s.round() as u64;
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The provisional ratio while encoders may still buffer output.
fn live_ratio(meter: &Meter) -> String {
    if meter.live_ratio().is_some() {
        format!("~{}", ratio(meter.input, meter.output))
    } else {
        "—".into()
    }
}

fn ratio(input: u64, output: u64) -> String {
    if input == 0 {
        "—".into()
    } else {
        format!("{:.1}%", 100.0 * output as f64 / input as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Depth;
    use std::path::PathBuf;
    use xc_core::progress::{EntryOutcome, SAMPLE};

    const PLAIN: Theme = Theme {
        depth: Depth::None,
        unicode: true,
    };

    fn meter(events: &[Event]) -> Meter {
        let start = Instant::now();
        let mut meter = Meter::new(start);
        for event in events {
            meter.apply(event, start);
        }
        meter
    }

    fn entry(id: u64, path: &str, size: u64) -> Event {
        Event::EntryStarted {
            id,
            path: PathBuf::from(path),
            size: Some(size),
        }
    }

    #[test]
    fn percent_and_ratios_render_as_before() {
        let totals = Event::Totals {
            entries: None,
            bytes: Some(1_000),
        };
        let mut meter = meter(&[totals, entry(1, "empty", 0)]);
        assert!(total_row(&meter, &PLAIN, 100, true).contains("0%"));
        assert_eq!(live_ratio(&meter), "—");
        let now = meter.started;
        meter.apply(&entry(2, "last", 1_000), now);
        meter.apply(
            &Event::Bytes {
                input: 1_000,
                output: 55,
            },
            now,
        );
        meter.sample(now + SAMPLE);
        assert_eq!(live_ratio(&meter), "~5.5%");
        let row = total_row(&meter, &PLAIN, 100, true);
        assert!(row.contains("100%") && row.contains("MiB/s"), "{row}");
        assert!(row.contains("━━━━━━━━━━"), "{row}");
        meter.apply(
            &Event::EntryFinished {
                id: 2,
                outcome: EntryOutcome::Done,
                entries_done: 2,
            },
            now,
        );
        let row = entry_row(&meter, &PLAIN, 60, 0);
        assert!(row.starts_with("  ✓ last "), "{row}");
        assert!(row.ends_with("  1000/1000 B"), "{row}");
        assert_eq!(ratio(1_000, 60), "6.0%");
    }

    #[test]
    fn sizes_share_a_unit_like_pip() {
        assert_eq!(amount(512), "512 B");
        assert_eq!(amount(44_150_000), "42.1 MiB");
        assert_eq!(
            size_progress(106_745_036, Some(223_502_131)),
            "101.8/213.1 MiB"
        );
        assert_eq!(size_progress(900, Some(4096)), "0.9/4.0 KiB");
        assert_eq!(clock(Duration::from_secs(3)), "0:00:03");
        assert_eq!(clock(Duration::from_secs(3725)), "1:02:05");
        assert_eq!(seconds(Duration::from_millis(420)), "0.42 s");
        assert_eq!(seconds(Duration::from_secs(151)), "2:31");
    }

    #[test]
    fn narrow_frames_preserve_rate_and_ratio_without_wrapping() {
        let expected = 6 * 1024 * 1024;
        let mut meter = meter(&[
            Event::Totals {
                entries: None,
                bytes: Some(expected),
            },
            entry(1, "nesting/deep/nested/漢字-emoji-👋-payload", expected),
            Event::Bytes {
                input: 3 * 1024 * 1024,
                output: 2 * 1024 * 1024,
            },
        ]);
        meter.rate = Some(24.7 * 1024.0 * 1024.0);
        for theme in [
            PLAIN,
            Theme {
                depth: Depth::TrueColor,
                unicode: true,
            },
            Theme {
                depth: Depth::None,
                unicode: false,
            },
        ] {
            for columns in [24, 36, 50, 80, 104] {
                let width = columns - 1;
                let one = entry_row(&meter, &theme, width, 3);
                let two = total_row(&meter, &theme, width, true);
                assert!(measure_text_width(&one) <= width, "{columns}: {one}");
                assert!(measure_text_width(&two) <= width, "{columns}: {two}");
                let text = console::strip_ansi_codes(&two);
                assert!(
                    text.contains("MiB/s") && text.contains("~66.7%"),
                    "{columns}: {text}"
                );
                if columns >= 36 {
                    assert!(text.contains("50%"), "{columns}: {text}");
                }
                if columns >= 50 {
                    // The entry keeps the end of its path.
                    assert!(console::strip_ansi_codes(&one).contains("payload"), "{one}");
                }
                if columns >= 80 {
                    assert!(
                        text.contains(if theme.unicode { "━" } else { "#" }),
                        "{text}"
                    );
                    assert!(text.contains("eta 0:00:00"), "{text}");
                }
            }
        }
    }
}
