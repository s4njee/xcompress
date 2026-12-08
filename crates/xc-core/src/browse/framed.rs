//! Reading a zstd file in the seekable format: the seek table at its end,
//! and a reader of the decoded stream that decodes only the frames it
//! touches. The writer is `codec::seekable`.
//!
//! The table is untrusted. One that does not add up to the file is
//! ignored, so the archive is read from its start as plain zstd. A frame
//! that is not what the table says fails the read with `Corrupt`; it
//! never gives wrong bytes.

use super::source::{Source, read_at_most};
use crate::Error;
use crate::codec::seekable::{FOOTER_LEN, MAX_FRAME_SIZE, SEEKABLE_MAGIC, SKIPPABLE_MAGIC};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The most frames a table may list: 4 Mi frames is 16 TiB at 4 MiB each.
const MAX_FRAMES: u64 = 1 << 22;

/// Where each frame of a seekable zstd file starts, compressed and decoded.
#[derive(Debug)]
pub(crate) struct SeekTable {
    /// The compressed start of each frame, then the end of the last.
    compressed: Vec<u64>,
    /// The decoded start of each frame, then the end of the last.
    decoded: Vec<u64>,
    /// Frames decoded through this table, for tests of what a read costs.
    decodes: AtomicU64,
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().expect("four bytes"))
}

impl SeekTable {
    /// The table at the end of `source`. None when there is none, or when
    /// it does not describe the file exactly: frames from offset zero up
    /// to the table, each of a sane size.
    pub fn read(source: &dyn Source) -> io::Result<Option<Self>> {
        let len = source.len();
        if len < (8 + FOOTER_LEN) as u64 {
            return Ok(None);
        }
        let mut footer = [0u8; FOOTER_LEN];
        if read_at_most(source, &mut footer, len - FOOTER_LEN as u64)? < FOOTER_LEN {
            return Ok(None);
        }
        let count = u64::from(le32(&footer[..4]));
        let descriptor = footer[4];
        if le32(&footer[5..]) != SEEKABLE_MAGIC || descriptor & 0b0111_1100 != 0 {
            return Ok(None);
        }
        let entry = if descriptor & 0x80 != 0 { 12 } else { 8 };
        if count == 0 || count > MAX_FRAMES {
            return Ok(None);
        }
        let content = count * entry + FOOTER_LEN as u64;
        let Some(frames_end) = len.checked_sub(8 + content) else {
            return Ok(None);
        };
        let mut table = vec![0u8; (8 + content) as usize - FOOTER_LEN];
        if read_at_most(source, &mut table, frames_end)? < table.len() {
            return Ok(None);
        }
        if le32(&table[..4]) != SKIPPABLE_MAGIC || u64::from(le32(&table[4..8])) != content {
            return Ok(None);
        }
        let mut compressed = Vec::with_capacity(count as usize + 1);
        let mut decoded = Vec::with_capacity(count as usize + 1);
        let (mut at, mut out) = (0u64, 0u64);
        for entry in table[8..].chunks_exact(entry as usize) {
            let packed = u64::from(le32(&entry[..4]));
            let size = u64::from(le32(&entry[4..8]));
            if packed == 0 || size > MAX_FRAME_SIZE as u64 {
                return Ok(None);
            }
            compressed.push(at);
            decoded.push(out);
            at += packed;
            out += size;
        }
        compressed.push(at);
        decoded.push(out);
        if at != frames_end {
            return Ok(None);
        }
        Ok(Some(Self {
            compressed,
            decoded,
            decodes: AtomicU64::new(0),
        }))
    }

    /// The number of frames.
    pub fn frames(&self) -> usize {
        self.compressed.len() - 1
    }

    /// The decoded stream's length.
    pub fn decoded_len(&self) -> u64 {
        *self.decoded.last().expect("an end entry")
    }

    /// The frame holding decoded offset `at`, which is before the end.
    fn frame_at(&self, at: u64) -> usize {
        self.decoded.partition_point(|&start| start <= at) - 1
    }

    /// Where the frame holding decoded offset `at` starts in the file,
    /// for progress.
    pub fn compressed_at(&self, at: u64) -> u64 {
        if at >= self.decoded_len() {
            return self.compressed[self.frames()];
        }
        self.compressed[self.frame_at(at)]
    }

    /// The frames holding decoded bytes `start..start + len`, as a range
    /// of frame numbers, and their decoded size.
    pub fn span(&self, start: u64, len: u64) -> (std::ops::Range<usize>, u64) {
        let end = start.saturating_add(len).min(self.decoded_len());
        if start >= end {
            return (0..0, 0);
        }
        let first = self.frame_at(start);
        let last = self.frame_at(end - 1);
        (
            first..last + 1,
            self.decoded[last + 1] - self.decoded[first],
        )
    }

    /// Frames decoded so far through this table.
    #[cfg(test)]
    pub fn decodes(&self) -> u64 {
        self.decodes.load(Ordering::Relaxed)
    }
}

/// The decoded stream of a seekable zstd file, read and seeked anywhere.
/// It keeps the last frame it decoded.
pub(crate) struct FramedReader {
    source: Arc<dyn Source>,
    table: Arc<SeekTable>,
    position: u64,
    /// The frame `frame` holds, decoded.
    frame: Option<usize>,
    decoded: Vec<u8>,
    compressed: Vec<u8>,
    decoder: zstd::bulk::Decompressor<'static>,
}

impl FramedReader {
    pub fn new(source: Arc<dyn Source>, table: Arc<SeekTable>) -> io::Result<Self> {
        Ok(Self {
            source,
            table,
            position: 0,
            frame: None,
            decoded: Vec::new(),
            compressed: Vec::new(),
            decoder: zstd::bulk::Decompressor::new()?,
        })
    }

    fn corrupt(what: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, Error::corrupt(what.to_owned()))
    }

    /// Decode frame `at` into `decoded`.
    fn decode(&mut self, at: usize) -> io::Result<()> {
        crate::check_interrupt()?;
        self.frame = None;
        let table = &self.table;
        let start = table.compressed[at];
        let packed = (table.compressed[at + 1] - start) as usize;
        let size = (table.decoded[at + 1] - table.decoded[at]) as usize;
        self.compressed.resize(packed, 0);
        if read_at_most(&*self.source, &mut self.compressed, start)? < packed {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive ends inside a zstd frame",
            ));
        }
        // Exactly one frame, so a lying table cannot decode several.
        if zstd::zstd_safe::find_frame_compressed_size(&self.compressed) != Ok(packed) {
            return Err(Self::corrupt(
                "a zstd frame is not the size its seek table says",
            ));
        }
        let stated = zstd::zstd_safe::get_frame_content_size(&self.compressed);
        if matches!(stated, Ok(Some(stated)) if stated != size as u64) {
            return Err(Self::corrupt(
                "a zstd frame decodes to a size other than its seek table says",
            ));
        }
        self.decoded.clear();
        self.decoded.reserve_exact(size);
        let made = self
            .decoder
            .decompress_to_buffer(&self.compressed[..], &mut self.decoded)
            .map_err(|error| Self::corrupt(&format!("a zstd frame does not decode: {error}")))?;
        if made != size {
            return Err(Self::corrupt(
                "a zstd frame decodes to a size other than its seek table says",
            ));
        }
        self.table.decodes.fetch_add(1, Ordering::Relaxed);
        self.frame = Some(at);
        Ok(())
    }
}

impl Read for FramedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position >= self.table.decoded_len() {
            return Ok(0);
        }
        let at = self.table.frame_at(self.position);
        if self.frame != Some(at) {
            self.decode(at)?;
        }
        let offset = (self.position - self.table.decoded[at]) as usize;
        let n = buf.len().min(self.decoded.len() - offset);
        buf[..n].copy_from_slice(&self.decoded[offset..offset + n]);
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for FramedReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.table.decoded_len().checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.position = target;
        Ok(target)
    }
}

/// `len` bytes of a [`FramedReader`] from `start`: one member's data.
/// Positions count from `start`.
pub(crate) struct Window {
    inner: FramedReader,
    start: u64,
    len: u64,
    position: u64,
}

impl Window {
    pub fn new(mut inner: FramedReader, start: u64, len: u64) -> Self {
        inner.position = start;
        Self {
            inner,
            start,
            len,
            position: 0,
        }
    }
}

impl Read for Window {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let room = self.len.saturating_sub(self.position);
        let want = buf.len().min(usize::try_from(room).unwrap_or(usize::MAX));
        if want == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..want])?;
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for Window {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.position = target;
        self.inner.position = self.start.saturating_add(target);
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::source::recording::Recording;
    use crate::codec::seekable::{FrameSizes, seek_table};
    use std::io::Write;

    fn file(input: &[u8], frame: usize) -> Vec<u8> {
        let mut writer = crate::codec::seekable::Writer::new(Vec::new(), 3, frame, 1).unwrap();
        writer.write_all(input).unwrap();
        writer.finish().unwrap()
    }

    fn input() -> Vec<u8> {
        (0..200_000u32)
            .flat_map(|n| format!("{n:08}\n").into_bytes())
            .collect()
    }

    fn table_of(bytes: Vec<u8>) -> (Arc<Recording>, Option<SeekTable>) {
        let source = Recording::new(bytes);
        let table = SeekTable::read(&*source).unwrap();
        (source, table)
    }

    #[test]
    fn reads_any_range_decoding_only_the_frames_it_spans() {
        let input = input();
        let (source, table) = table_of(file(&input, 100_000));
        let table = Arc::new(table.expect("a seek table"));
        assert_eq!(table.frames(), 18);
        assert_eq!(table.decoded_len(), input.len() as u64);
        for (start, len) in [(0, 10), (99_990, 20), (1_234_567, 300_000), (1_799_999, 1)] {
            let before = table.decodes();
            let mut reader = Window::new(
                FramedReader::new(source.clone(), table.clone()).unwrap(),
                start,
                len,
            );
            let mut out = Vec::new();
            reader.read_to_end(&mut out).unwrap();
            assert_eq!(out, input[start as usize..(start + len) as usize]);
            let (frames, _) = table.span(start, len);
            assert_eq!(
                table.decodes() - before,
                frames.len() as u64,
                "{start}+{len}"
            );
        }
        // Back and forth within a member.
        let mut reader = Window::new(
            FramedReader::new(source.clone(), table.clone()).unwrap(),
            500_000,
            1_000_000,
        );
        let mut tail = [0u8; 9];
        reader.seek(SeekFrom::End(-9)).unwrap();
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(tail, input[1_499_991..1_500_000]);
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(tail, input[500_000..500_009]);
    }

    #[test]
    fn plain_zstd_has_no_table() {
        let plain = zstd::encode_all(&input()[..], 3).unwrap();
        assert!(table_of(plain).1.is_none());
        assert!(table_of(Vec::new()).1.is_none());
    }

    #[test]
    fn a_table_that_does_not_add_up_is_ignored() {
        let input = input();
        let good = file(&input, 100_000);
        let table_len = 8 + 18 * 8 + FOOTER_LEN;
        let frames_end = good.len() - table_len;
        // A byte more or less in one frame's listed size.
        for delta in [1i64, -1] {
            let mut bad = good.clone();
            let at = frames_end + 8 + 3 * 8;
            let size = le32(&bad[at..]) as i64 + delta;
            bad[at..at + 4].copy_from_slice(&(size as u32).to_le_bytes());
            assert!(table_of(bad).1.is_none(), "{delta}");
        }
        // Reserved descriptor bits, a wrong count, a wrong skippable size.
        for (at, value) in [
            (good.len() - 5, 0x04u8),
            (good.len() - FOOTER_LEN, 17),
            (frames_end + 4, 0),
        ] {
            let mut bad = good.clone();
            bad[at] = value;
            assert!(table_of(bad).1.is_none(), "byte {at}");
        }
        // Frames that are not where the file starts: something before them.
        let mut prefixed = vec![0u8; 3];
        prefixed.extend_from_slice(&good);
        assert!(table_of(prefixed).1.is_none());
    }

    #[test]
    fn a_frame_that_lies_about_its_decoded_size_fails_the_read() {
        let input = input();
        let good = file(&input, 100_000);
        let frames_end = good.len() - (8 + 18 * 8 + FOOTER_LEN);
        let mut frames = Vec::new();
        for entry in good[frames_end + 8..good.len() - FOOTER_LEN].chunks_exact(8) {
            frames.push(FrameSizes {
                compressed: le32(entry),
                decompressed: le32(&entry[4..]),
            });
        }
        // Move 10 decoded bytes from frame 2 to frame 3: sizes still sum.
        frames[2].decompressed -= 10;
        frames[3].decompressed += 10;
        let mut bad = good[..frames_end].to_vec();
        bad.extend_from_slice(&seek_table(&frames));
        let (source, table) = table_of(bad);
        let table = Arc::new(table.expect("it adds up"));
        let mut reader = FramedReader::new(source, table).unwrap();
        reader.seek(SeekFrom::Start(250_000)).unwrap();
        let error = reader.read(&mut [0u8; 16]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("seek table"), "{error}");
    }

    #[test]
    fn tables_with_checksums_are_read() {
        // As zstd's contrib tool writes them: 12-byte entries, bit 7 set.
        let input = input();
        let good = file(&input, 1_000_000);
        let frames_end = good.len() - (8 + 2 * 8 + FOOTER_LEN);
        let mut with = good[..frames_end].to_vec();
        with.extend_from_slice(&SKIPPABLE_MAGIC.to_le_bytes());
        with.extend_from_slice(&((2 * 12 + FOOTER_LEN) as u32).to_le_bytes());
        for entry in good[frames_end + 8..good.len() - FOOTER_LEN].chunks_exact(8) {
            with.extend_from_slice(entry);
            with.extend_from_slice(&[0xaa; 4]);
        }
        with.extend_from_slice(&2u32.to_le_bytes());
        with.push(0x80);
        with.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());
        let (source, table) = table_of(with);
        let table = Arc::new(table.expect("a table with checksums"));
        let mut all = Vec::new();
        FramedReader::new(source, table)
            .unwrap()
            .read_to_end(&mut all)
            .unwrap();
        assert_eq!(all, input);
    }
}
