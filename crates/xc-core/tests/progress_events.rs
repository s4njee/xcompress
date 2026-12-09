//! The progress guarantees (PROG-1..3 in plan.md) hold as properties of the
//! event stream, for every format, and a slow consumer never slows a job
//! (backlog API-4).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use xc_core::Sink;
use xc_core::archive::Format;
use xc_core::codec::Filter;
use xc_core::progress::{self, Event, Observer, Phase, Progress};

fn formats() -> Vec<(Format, &'static str)> {
    let mut formats = vec![
        (Format::Tar(Filter::None), "tar"),
        (Format::Tar(Filter::Gzip), "tar.gz"),
        (Format::Tar(Filter::Bzip2), "tar.bz2"),
        (Format::Tar(Filter::Xz), "tar.xz"),
        (Format::Tar(Filter::Zstd), "tar.zst"),
    ];
    if cfg!(feature = "libarchive") {
        formats.extend([(Format::Zip, "zip"), (Format::SevenZip, "7z")]);
    }
    formats
}

/// Files of several sizes, including an empty one, and their total size.
fn tree(root: &Path) -> (PathBuf, u64) {
    let tree = root.join("tree");
    fs::create_dir_all(tree.join("nested/deeper")).unwrap();
    let mut total = 0;
    for (name, size) in [
        ("empty", 0),
        ("small", 5),
        ("nested/medium", 70_000),
        ("nested/deeper/large", 300_000),
    ] {
        let contents: Vec<u8> = (0..size).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(tree.join(name), contents).unwrap();
        total += size as u64;
    }
    (tree, total)
}

fn create(format: Format, tree: &Path, destination: &Path, progress: &Progress) {
    format
        .create(
            Sink::File(destination),
            None,
            [(tree.to_owned(), PathBuf::from("tree"))],
            true,
            progress,
        )
        .unwrap();
}

fn collect(format: Format, tree: &Path, destination: &Path) -> Vec<Event> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let progress = Progress::new(Arc::new(move |event: Event| {
        sink.lock().unwrap().push(event);
    }));
    create(format, tree, destination, &progress);
    events.lock().unwrap().clone()
}

/// Every property a consumer may rely on, checked on one stream. `complete`
/// is false for a coalesced stream, which may skip entry events.
fn check_stream(name: &str, events: &[Event], total: u64, complete: bool) {
    assert_eq!(
        events.first(),
        Some(&Event::Totals {
            entries: None,
            bytes: Some(total)
        }),
        "{name}: totals come first and are exact"
    );
    assert_eq!(
        events.get(1),
        Some(&Event::Phase(Phase::Compressing)),
        "{name}"
    );
    let Some(Event::Finished(summary)) = events.last() else {
        panic!("{name}: the stream must end with Finished: {events:?}");
    };
    assert_eq!(summary.input, total, "{name}: every input byte is counted");
    assert_eq!(summary.entries, 4, "{name}");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Finished(_)))
            .count(),
        1,
        "{name}"
    );

    let (mut input, mut output) = (0, 0);
    let mut open: Option<u64> = None;
    let mut last_id = 0;
    let mut last_entry_at = 0;
    for (index, event) in events.iter().enumerate() {
        match event {
            Event::Totals { .. } if index > 0 => panic!("{name}: totals changed"),
            Event::Bytes {
                input: now_in,
                output: now_out,
            } => {
                assert!(
                    *now_in >= input && *now_out >= output,
                    "{name}: counters fell"
                );
                assert!(*now_in <= total, "{name}: more input than the total");
                (input, output) = (*now_in, *now_out);
            }
            Event::EntryStarted { id, .. } => {
                if complete {
                    assert_eq!(open, None, "{name}: entry {id} started inside another");
                    assert_eq!(*id, last_id + 1, "{name}: entry ids count up");
                }
                assert!(*id > last_id, "{name}: entry ids count up");
                (open, last_id) = (Some(*id), *id);
            }
            Event::EntryFinished {
                id, entries_done, ..
            } => {
                if complete {
                    assert_eq!(open, Some(*id), "{name}: finished an entry never started");
                    assert_eq!(entries_done, id, "{name}");
                }
                open = None;
                last_entry_at = index;
            }
            _ => {}
        }
    }
    assert_eq!(input, total, "{name}");
    // Reading all input is not completion: the archive still has to be
    // finished and published, and the stream says so before Finished.
    assert!(
        events[last_entry_at..].contains(&Event::Phase(Phase::FinalizingArchive)),
        "{name}: no finalizing phase after the last entry: {:?}",
        &events[last_entry_at..]
    );
}

#[test]
fn every_format_reports_a_truthful_event_stream() {
    let scratch = tempfile::tempdir().unwrap();
    let (tree, total) = tree(scratch.path());
    for (format, suffix) in formats() {
        let destination = scratch.path().join(format!("out.{suffix}"));
        let events = collect(format, &tree, &destination);
        check_stream(suffix, &events, total, true);
        let Some(Event::Finished(summary)) = events.last() else {
            unreachable!()
        };
        assert_eq!(
            summary.output,
            fs::metadata(&destination).unwrap().len(),
            "{suffix}: the final output count is the archive's size"
        );
        if format == Format::SevenZip {
            // A solid encoder buffers: it must not invent output (and so a
            // ratio) before it really writes, during finalization.
            let finalizing = events
                .iter()
                .position(|event| *event == Event::Phase(Phase::FinalizingArchive))
                .unwrap();
            assert!(
                events[..finalizing]
                    .iter()
                    .all(|event| !matches!(event, Event::Bytes { output, .. } if *output > 0)),
                "7z reported output before finalizing"
            );
        }
    }
}

#[test]
fn a_stalled_consumer_gets_a_coalesced_but_consistent_stream() {
    let scratch = tempfile::tempdir().unwrap();
    let (tree, total) = tree(scratch.path());
    for (format, suffix) in formats() {
        let (sender, receiver) = progress::channel();
        create(
            format,
            &tree,
            &scratch.path().join(format!("out.{suffix}")),
            &Progress::new(Arc::new(sender)),
        );
        // Nothing was read while the job ran.
        let events: Vec<Event> = receiver.collect();
        check_stream(suffix, &events, total, false);
    }
}

/// Wraps an observer and measures the time the job spends handing it events.
struct Timed<O> {
    inner: O,
    spent: Mutex<Duration>,
}

impl<O: Observer> Observer for Timed<O> {
    fn event(&self, event: Event) {
        let start = Instant::now();
        self.inner.event(event);
        *self.spent.lock().unwrap() += start.elapsed();
    }
}

#[test]
fn a_slow_consumer_never_blocks_the_job() {
    let scratch = tempfile::tempdir().unwrap();
    let tree = scratch.path().join("many");
    fs::create_dir(&tree).unwrap();
    for index in 0..2_000 {
        fs::write(tree.join(format!("{index}")), vec![index as u8; 4096]).unwrap();
    }
    let (sender, receiver) = progress::channel();
    let observer = Arc::new(Timed {
        inner: sender,
        spent: Mutex::new(Duration::ZERO),
    });
    // A consumer that takes far longer per event than the job does.
    let consumer = thread::spawn(move || {
        let mut received = 0u64;
        while let Some(_event) = receiver.recv() {
            received += 1;
            thread::sleep(Duration::from_millis(2));
        }
        (received, receiver.dropped())
    });
    let started = Instant::now();
    create(
        Format::Tar(Filter::Zstd),
        &tree,
        &scratch.path().join("many.tar.zst"),
        &Progress::new(observer.clone()),
    );
    let job = started.elapsed();
    let spent = *observer.spent.lock().unwrap();
    drop(observer);
    let (received, dropped) = consumer.join().unwrap();
    assert!(dropped > 0, "the consumer should have lagged");
    assert!(received > 0);
    // Waiting for this consumer would cost 2 ms for each event it took.
    // The hand-off costs a fixed fraction of a microsecond per event, so
    // its share of the job depends on how fast the job is: about 0.2% on a
    // workstation and 1.3% on a fast CI runner. Check what does not vary.
    let sent = received + dropped;
    let per_event = spent / u32::try_from(sent).unwrap();
    assert!(
        per_event < Duration::from_micros(5),
        "handing out {sent} events took {spent:?} ({per_event:?} each) in a {job:?} job"
    );
    assert!(
        spent < Duration::from_millis(2) * u32::try_from(received).unwrap() / 100,
        "the job waited for its consumer: {spent:?} for {received} events received"
    );
}
