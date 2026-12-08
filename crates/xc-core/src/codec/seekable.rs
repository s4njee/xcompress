//! Writing the zstd seekable format: a `.zst` made of independent frames,
//! ending with a table of their sizes in a skippable frame, so that a
//! reader can decode any part of the stream without what comes before it.
//! Plain zstd decoders read it as one stream and skip the table.
//!
//! The format is zstd's own
//! (`contrib/seekable_format/zstd_seekable_compression_format.md`); `t2sz`
//! and zstd's contrib tools write and read it too. The reader is in
//! `browse::framed`.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// The magic number of the skippable frame that holds the seek table.
pub(crate) const SKIPPABLE_MAGIC: u32 = 0x184D_2A5E;
/// The magic number that ends the seek table, and the file.
pub(crate) const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;
/// The seek table's footer: frame count, descriptor and magic number.
pub(crate) const FOOTER_LEN: usize = 9;
/// The largest frame the writer cuts, and the reader decodes into memory.
pub(crate) const MAX_FRAME_SIZE: usize = 1 << 30;

/// One frame's sizes in the seek table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameSizes {
    pub compressed: u32,
    pub decompressed: u32,
}

/// The seek table for `frames`, as a skippable frame, without checksums.
pub(crate) fn seek_table(frames: &[FrameSizes]) -> Vec<u8> {
    let content = frames.len() * 8 + FOOTER_LEN;
    let mut table = Vec::with_capacity(8 + content);
    table.extend_from_slice(&SKIPPABLE_MAGIC.to_le_bytes());
    table.extend_from_slice(&(content as u32).to_le_bytes());
    for frame in frames {
        table.extend_from_slice(&frame.compressed.to_le_bytes());
        table.extend_from_slice(&frame.decompressed.to_le_bytes());
    }
    table.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    table.push(0);
    table.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());
    table
}

/// A zstd compressor for one frame, with the content checksum on, so that
/// every frame checks itself when decoded.
fn compressor(level: i32) -> io::Result<zstd::bulk::Compressor<'static>> {
    let mut compressor = zstd::bulk::Compressor::new(level)?;
    compressor.set_parameter(zstd::stream::raw::CParameter::ChecksumFlag(true))?;
    Ok(compressor)
}

/// A frame's input, numbered in order.
type Job = (u64, Vec<u8>);
/// A frame, compressed, with its number and the size of its input.
type Done = (u64, io::Result<Vec<u8>>, usize);

/// Threads compressing frames, which come back in any order.
struct Pool {
    jobs: Option<SyncSender<Job>>,
    done: Receiver<Done>,
    workers: Vec<JoinHandle<()>>,
    /// Frames sent, and frames written.
    sent: u64,
    written: u64,
    /// Compressed frames that wait for an earlier one.
    waiting: BTreeMap<u64, (Vec<u8>, usize)>,
    /// The most frames in flight at once.
    limit: u64,
}

impl Pool {
    fn new(threads: usize, level: i32) -> io::Result<Self> {
        let (jobs, queue) = sync_channel::<Job>(threads);
        let (finished, done) = channel::<Done>();
        let queue = Arc::new(Mutex::new(queue));
        let mut workers = Vec::with_capacity(threads);
        for _ in 0..threads {
            let queue = Arc::clone(&queue);
            let finished = finished.clone();
            let mut local = compressor(level)?;
            let worker = thread::Builder::new()
                .name("xc-zstd-frame".into())
                .spawn(move || {
                    loop {
                        let job = queue.lock().map(|queue| queue.recv());
                        let Ok(Ok((number, input))) = job else {
                            return;
                        };
                        let compressed = local.compress(&input);
                        if finished.send((number, compressed, input.len())).is_err() {
                            return;
                        }
                    }
                })?;
            workers.push(worker);
        }
        Ok(Self {
            jobs: Some(jobs),
            done,
            workers,
            sent: 0,
            written: 0,
            waiting: BTreeMap::new(),
            // Every thread busy, and two frames ready for the next free one:
            // input held is about (threads + 2) frames.
            limit: threads as u64 + 2,
        })
    }

    /// Wait for one more frame to come back.
    fn receive(&mut self) -> io::Result<()> {
        let (number, compressed, input) = self
            .done
            .recv()
            .map_err(|_| io::Error::other("a zstd compression thread stopped unexpectedly"))?;
        self.waiting.insert(number, (compressed?, input));
        Ok(())
    }

    fn stop(&mut self) {
        self.jobs = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How frames are compressed: here, or on threads.
enum Compress {
    Here(Box<zstd::bulk::Compressor<'static>>),
    Threads(Pool),
}

/// Writes the zstd seekable format: input is cut into frames of
/// `frame_size` bytes, compressed independently (on `threads` threads),
/// written in order, and followed by the seek table on [`finish`].
/// The output is the same for any number of threads.
///
/// [`finish`]: Writer::finish
pub(crate) struct Writer<W: Write> {
    output: W,
    frame_size: usize,
    input: Vec<u8>,
    frames: Vec<FrameSizes>,
    compress: Compress,
}

impl<W: Write> Writer<W> {
    pub(crate) fn new(
        output: W,
        level: i32,
        frame_size: usize,
        threads: usize,
    ) -> io::Result<Self> {
        if frame_size == 0 || frame_size > MAX_FRAME_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a zstd frame size must be between 1 byte and {MAX_FRAME_SIZE} bytes"),
            ));
        }
        let compress = if threads > 1 {
            Compress::Threads(Pool::new(threads, level)?)
        } else {
            Compress::Here(Box::new(compressor(level)?))
        };
        Ok(Self {
            output,
            frame_size,
            input: Vec::with_capacity(frame_size),
            frames: Vec::new(),
            compress,
        })
    }

    /// Write one compressed frame, and note its sizes.
    fn put(
        output: &mut W,
        frames: &mut Vec<FrameSizes>,
        compressed: &[u8],
        input: usize,
    ) -> io::Result<()> {
        let size = |n: usize| {
            u32::try_from(n).map_err(|_| io::Error::other("a zstd frame is too large to list"))
        };
        output.write_all(compressed)?;
        frames.push(FrameSizes {
            compressed: size(compressed.len())?,
            decompressed: size(input)?,
        });
        Ok(())
    }

    /// Write the frames that are next in order and ready.
    fn drain(pool: &mut Pool, output: &mut W, frames: &mut Vec<FrameSizes>) -> io::Result<()> {
        while let Some((compressed, input)) = pool.waiting.remove(&pool.written) {
            Self::put(output, frames, &compressed, input)?;
            pool.written += 1;
        }
        Ok(())
    }

    /// Compress the frame `input`.
    fn cut(&mut self, input: Vec<u8>) -> io::Result<()> {
        match &mut self.compress {
            Compress::Here(compressor) => {
                let compressed = compressor.compress(&input)?;
                Self::put(&mut self.output, &mut self.frames, &compressed, input.len())
            }
            Compress::Threads(pool) => {
                while pool.sent - pool.written >= pool.limit {
                    pool.receive()?;
                    Self::drain(pool, &mut self.output, &mut self.frames)?;
                }
                let jobs = pool.jobs.as_ref().expect("jobs are open until finish");
                jobs.send((pool.sent, input))
                    .map_err(|_| io::Error::other("the zstd compression threads stopped"))?;
                pool.sent += 1;
                Ok(())
            }
        }
    }

    /// Compress what is left, write the seek table, and return the output.
    pub(crate) fn finish(mut self) -> io::Result<W> {
        // An empty input still gets one frame, so the output starts like
        // any other zstd file.
        if !self.input.is_empty() || self.sent() == 0 {
            let last = std::mem::take(&mut self.input);
            self.cut(last)?;
        }
        if let Compress::Threads(pool) = &mut self.compress {
            pool.jobs = None;
            while pool.written < pool.sent {
                pool.receive()?;
                Self::drain(pool, &mut self.output, &mut self.frames)?;
            }
            pool.stop();
        }
        self.output.write_all(&seek_table(&self.frames))?;
        Ok(self.output)
    }

    fn sent(&self) -> u64 {
        match &self.compress {
            Compress::Here(_) => self.frames.len() as u64,
            Compress::Threads(pool) => pool.sent,
        }
    }
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let room = self.frame_size - self.input.len();
        let n = room.min(buf.len());
        self.input.extend_from_slice(&buf[..n]);
        if self.input.len() == self.frame_size {
            let full = std::mem::replace(&mut self.input, Vec::with_capacity(self.frame_size));
            self.cut(full)?;
        }
        Ok(n)
    }

    /// Flushes what is written so far; it does not end a frame early.
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Input bytes per frame at zstd `level`.
///
/// Each frame starts without history, which costs ratio, and more so at
/// higher levels with their larger windows. Measured on 2 GiB of a source
/// tree, against one `zstd -T0` stream of the same level: at level 3,
/// 4 MiB frames were 3.0% larger and 16 MiB frames 0.25%; at level 9,
/// 16 MiB frames 1.9% and 32 MiB 0.8%; at level 19, 32 MiB frames 2.7% and
/// 64 MiB 1.4% (docs/performance.md). Reading a member decodes the frames
/// that hold it, so larger frames make small reads cost more.
pub(crate) fn frame_size_for(level: u32) -> usize {
    #[cfg(test)]
    if let Some(size) = TEST_FRAME_SIZE.with(std::cell::Cell::get) {
        return size;
    }
    match level {
        0..=5 => 16 << 20,
        6..=12 => 32 << 20,
        _ => 64 << 20,
    }
}

#[cfg(test)]
thread_local! {
    /// A frame size for archives created on this thread, so that tests
    /// can make many frames from little data.
    pub(crate) static TEST_FRAME_SIZE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Memory for compressing, across all threads. Each thread holds about
/// three frames' worth of input, output and compressor tables.
const MEMORY_BUDGET: usize = 2 << 30;

/// Threads to compress `frame_size` frames with: one per processor, but
/// fewer for large frames, to stay near [`MEMORY_BUDGET`].
pub(crate) fn threads_for(frame_size: usize) -> usize {
    let processors = thread::available_parallelism().map_or(1, usize::from);
    processors.min(MEMORY_BUDGET / (3 * frame_size)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample(len: usize) -> Vec<u8> {
        // Compressible but not trivial: words from a small vocabulary.
        let words = ["alpha ", "beta ", "gamma ", "delta\n", "epsilon ", "zeta "];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(words[(state % words.len() as u64) as usize].as_bytes());
        }
        out.truncate(len);
        out
    }

    fn write(input: &[u8], frame_size: usize, threads: usize, chunk: usize) -> Vec<u8> {
        let mut writer = Writer::new(Vec::new(), 3, frame_size, threads).unwrap();
        for piece in input.chunks(chunk.max(1)) {
            writer.write_all(piece).unwrap();
        }
        writer.finish().unwrap()
    }

    /// The frames a seekable file lists, read back from its footer.
    fn listed(file: &[u8]) -> Vec<FrameSizes> {
        let footer = &file[file.len() - FOOTER_LEN..];
        let count = u32::from_le_bytes(footer[..4].try_into().unwrap()) as usize;
        assert_eq!(footer[4], 0);
        assert_eq!(
            u32::from_le_bytes(footer[5..].try_into().unwrap()),
            SEEKABLE_MAGIC
        );
        let start = file.len() - FOOTER_LEN - count * 8;
        (0..count)
            .map(|at| {
                let entry = &file[start + at * 8..start + at * 8 + 8];
                FrameSizes {
                    compressed: u32::from_le_bytes(entry[..4].try_into().unwrap()),
                    decompressed: u32::from_le_bytes(entry[4..].try_into().unwrap()),
                }
            })
            .collect()
    }

    #[test]
    fn plain_zstd_decoders_read_it_as_one_stream() {
        let input = sample(300_000);
        let file = write(&input, 64 * 1024, 1, 7_000);
        let mut decoded = Vec::new();
        zstd::stream::read::Decoder::new(&file[..])
            .unwrap()
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, input);
    }

    #[test]
    fn frames_are_cut_every_frame_size_bytes_and_listed() {
        let input = sample(300_000);
        let file = write(&input, 64 * 1024, 1, 1_000);
        let frames = listed(&file);
        let sizes: Vec<u32> = frames.iter().map(|frame| frame.decompressed).collect();
        assert_eq!(sizes, [65_536, 65_536, 65_536, 65_536, 37_856]);
        // Each listed frame is exactly one zstd frame, which decodes alone.
        let mut at = 0usize;
        for frame in &frames {
            let bytes = &file[at..at + frame.compressed as usize];
            assert_eq!(
                zstd::zstd_safe::find_frame_compressed_size(bytes).unwrap(),
                bytes.len()
            );
            let decoded = zstd::bulk::decompress(bytes, frame.decompressed as usize).unwrap();
            assert_eq!(decoded.len(), frame.decompressed as usize);
            at += frame.compressed as usize;
        }
        let table = 8 + frames.len() * 8 + FOOTER_LEN;
        assert_eq!(at + table, file.len());
    }

    #[test]
    fn the_output_does_not_depend_on_threads_or_write_sizes() {
        let input = sample(1_000_000);
        let one = write(&input, 50_000, 1, 4_096);
        for (threads, chunk) in [(2, 1), (3, 65_536), (8, 999_999), (16, 50_000)] {
            assert_eq!(
                write(&input, 50_000, threads, chunk),
                one,
                "{threads} threads"
            );
        }
    }

    #[test]
    fn empty_input_is_one_empty_frame() {
        let file = write(&[], 1024, 4, 1);
        assert_eq!(
            listed(&file),
            [FrameSizes {
                compressed: listed(&file)[0].compressed,
                decompressed: 0
            }]
        );
        let mut decoded = Vec::new();
        zstd::stream::read::Decoder::new(&file[..])
            .unwrap()
            .read_to_end(&mut decoded)
            .unwrap();
        assert!(decoded.is_empty());
        assert_eq!(
            crate::codec::Filter::detect(&file),
            crate::codec::Filter::Zstd
        );
    }

    #[test]
    fn larger_frames_use_fewer_threads() {
        assert_eq!(frame_size_for(3), 16 << 20);
        assert_eq!(frame_size_for(9), 32 << 20);
        assert_eq!(frame_size_for(19), 64 << 20);
        assert!(threads_for(64 << 20) <= 10);
        assert!(threads_for(16 << 20) >= threads_for(64 << 20));
        assert_eq!(threads_for(MAX_FRAME_SIZE), 1);
    }

    #[test]
    fn frame_sizes_out_of_range_are_refused() {
        assert!(Writer::new(Vec::new(), 3, 0, 1).is_err());
        assert!(Writer::new(Vec::new(), 3, MAX_FRAME_SIZE + 1, 1).is_err());
    }
}
