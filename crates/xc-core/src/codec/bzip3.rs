//! Streaming BZ3v1 file format (the upstream CLI's 9-byte header, without a block count).

use super::{BZIP3_MAGIC, BZIP3_MAX_BLOCK_MIB};
use std::ffi::{CStr, c_char, c_void};
use std::io::{self, Read, Write};
use std::ptr::NonNull;

const MIB: usize = 1024 * 1024;
const MIN_BLOCK: usize = 65 * 1024;
const MAX_BLOCK: usize = BZIP3_MAX_BLOCK_MIB as usize * MIB;

// libbz3.h. The state is opaque and each Block owns one allocation.
unsafe extern "C" {
    fn bz3_new(block_size: i32) -> *mut c_void;
    fn bz3_free(state: *mut c_void);
    fn bz3_bound(input_size: usize) -> usize;
    fn bz3_strerror(state: *mut c_void) -> *const c_char;
    fn bz3_encode_block(state: *mut c_void, buffer: *mut u8, size: i32) -> i32;
    fn bz3_decode_block(
        state: *mut c_void,
        buffer: *mut u8,
        buffer_size: usize,
        compressed_size: i32,
        original_size: i32,
    ) -> i32;
}

struct Block {
    state: NonNull<c_void>,
    bytes: Vec<u8>,
}

fn bound(block_size: usize) -> usize {
    // SAFETY: bz3_bound is pure arithmetic and block_size is at most MAX_BLOCK.
    unsafe { bz3_bound(block_size) }
}

impl Block {
    fn new(block_size: usize) -> io::Result<Self> {
        let capacity = bound(block_size);
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(io::Error::other)?;
        bytes.resize(capacity, 0);
        // SAFETY: block_size was validated and fits in a positive i32.
        let state = NonNull::new(unsafe { bz3_new(block_size as i32) }).ok_or_else(|| {
            io::Error::new(io::ErrorKind::OutOfMemory, "allocating bzip3 codec state")
        })?;
        Ok(Self { state, bytes })
    }

    fn error(&self, kind: io::ErrorKind) -> io::Error {
        // SAFETY: the state is live and bz3_strerror returns a static C string.
        let detail = unsafe { CStr::from_ptr(bz3_strerror(self.state.as_ptr())) };
        io::Error::new(kind, format!("bzip3: {}", detail.to_string_lossy()))
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: this Block owns the state returned by bz3_new and frees it once.
        unsafe { bz3_free(self.state.as_ptr()) };
    }
}

pub struct Writer<W> {
    output: W,
    block: Block,
    block_size: usize,
    pending: usize,
    failed: bool,
}

impl<W: Write> Writer<W> {
    pub(super) fn new(mut output: W, block_mib: u32) -> io::Result<Self> {
        let block_size = block_mib as usize * MIB;
        let block = Block::new(block_size)?;
        output.write_all(BZIP3_MAGIC)?;
        output.write_all(&(block_size as u32).to_le_bytes())?;
        Ok(Self {
            output,
            block,
            block_size,
            pending: 0,
            failed: false,
        })
    }

    fn write_block(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("bzip3 writer failed"));
        }
        if self.pending == 0 {
            return Ok(());
        }
        crate::check_interrupt()?;
        let block = &mut self.block;
        // SAFETY: pending initialized bytes are within block_size, and the buffer holds
        // bz3_bound(block_size) bytes. The state and buffer are exclusively borrowed.
        let encoded = unsafe {
            bz3_encode_block(
                block.state.as_ptr(),
                block.bytes.as_mut_ptr(),
                self.pending as i32,
            )
        };
        let result = if encoded < 0 || encoded as usize > block.bytes.len() {
            Err(block.error(io::ErrorKind::Other))
        } else {
            self.output
                .write_all(&encoded.to_le_bytes())
                .and_then(|()| self.output.write_all(&(self.pending as u32).to_le_bytes()))
                .and_then(|()| self.output.write_all(&block.bytes[..encoded as usize]))
        };
        self.failed = result.is_err();
        self.pending = 0;
        result
    }

    pub(super) fn finish(mut self) -> io::Result<W> {
        self.write_block()?;
        Ok(self.output)
    }
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.failed || self.pending == self.block_size {
            self.write_block()?;
        }
        let len = bytes.len().min(self.block_size - self.pending);
        self.block.bytes[self.pending..self.pending + len].copy_from_slice(&bytes[..len]);
        self.pending += len;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write_block()?;
        self.output.flush()
    }
}

pub(super) struct Reader<R> {
    input: R,
    block_size: usize,
    block: Option<Block>,
    next: usize,
    end: usize,
}

impl<R: Read> Reader<R> {
    pub(super) fn new(mut input: R) -> io::Result<Self> {
        let mut header = [0; 9];
        read_part(&mut input, &mut header, "file header")?;
        if !header.starts_with(BZIP3_MAGIC) {
            return Err(invalid("invalid bzip3 magic"));
        }
        let block_size = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
        if block_size > MAX_BLOCK {
            return Err(invalid("bzip3 block size exceeds the 32 MiB decoder limit"));
        }
        if block_size < MIN_BLOCK {
            return Err(invalid("invalid bzip3 block size"));
        }
        Ok(Self {
            input,
            block_size,
            block: None,
            next: 0,
            end: 0,
        })
    }

    fn read_block(&mut self) -> io::Result<bool> {
        crate::check_interrupt()?;
        let mut header = [0; 8];
        // Clean EOF is legal between blocks, but not partway through a header.
        if self.input.read(&mut header[..1])? == 0 {
            return Ok(false);
        }
        read_part(&mut self.input, &mut header[1..], "block header")?;
        let encoded = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let decoded = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        if !(8..=bound(self.block_size)).contains(&encoded) || decoded > self.block_size {
            return Err(invalid("invalid bzip3 block lengths"));
        }
        if self.block.is_none() {
            self.block = Some(Block::new(self.block_size)?);
        }
        let block = self.block.as_mut().unwrap();
        read_part(
            &mut self.input,
            &mut block.bytes[..encoded],
            "block payload",
        )?;
        // SAFETY: both lengths were checked against the state size and the initialized
        // buffer holds bz3_bound(block_size) bytes. The state is exclusively borrowed.
        let result = unsafe {
            bz3_decode_block(
                block.state.as_ptr(),
                block.bytes.as_mut_ptr(),
                block.bytes.len(),
                encoded as i32,
                decoded as i32,
            )
        };
        if result < 0 {
            return Err(block.error(io::ErrorKind::InvalidData));
        }
        if result as usize != decoded {
            return Err(invalid(
                "bzip3 decoded length does not match the block header",
            ));
        }
        self.next = 0;
        self.end = decoded;
        Ok(true)
    }
}

impl<R: Read> Read for Reader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.next == self.end {
            if !self.read_block()? {
                return Ok(0);
            }
        }
        let len = output.len().min(self.end - self.next);
        let block = self.block.as_ref().unwrap();
        output[..len].copy_from_slice(&block.bytes[self.next..self.next + len]);
        self.next += len;
        Ok(len)
    }
}

fn read_part(input: &mut impl Read, bytes: &mut [u8], part: &str) -> io::Result<()> {
    input.read_exact(bytes).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(err.kind(), format!("truncated bzip3 {part}"))
        } else {
            err
        }
    })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bzip3_flushes_a_partial_block_and_handles_fragmented_input() -> io::Result<()> {
        struct ByteReader<'a>(&'a [u8]);

        impl Read for ByteReader<'_> {
            fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
                let len = dest.len().min(1);
                self.0.read(&mut dest[..len])
            }
        }

        let mut writer = Writer::new(Vec::new(), 1)?;
        writer.write_all(b"first")?;
        writer.flush()?;
        let boundary = writer.output.len();
        writer.flush()?;
        assert_eq!(writer.output.len(), boundary);
        writer.write_all(b"second")?;
        let stream = writer.finish()?;
        let mut reader = Reader::new(ByteReader(&stream))?;
        assert_eq!(reader.read(&mut [])?, 0);
        let mut first = [0; 5];
        reader.read_exact(&mut first)?;
        assert_eq!(&first, b"first");
        assert_eq!(reader.input.0, &stream[boundary..]);
        let mut second = Vec::new();
        reader.read_to_end(&mut second)?;
        assert_eq!(second, b"second");
        Ok(())
    }
}
