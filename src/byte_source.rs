use crate::error::ParseError;

pub struct BufferByteSource<'a> {
    buf: &'a [u8],
    pos: usize,
    offset: usize,
}

impl<'a> BufferByteSource<'a> {
    #[inline]
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self::with_offset(buf, 0)
    }

    /// Borrow a slice whose first byte is at `offset` in the logical stream.
    /// All reported positions (including callbacks) use that coordinate system.
    /// The caller must ensure `offset + buf.len()` fits in `usize`.
    #[must_use]
    pub const fn with_offset(buf: &'a [u8], offset: usize) -> Self {
        Self {
            buf,
            pos: 0,
            offset,
        }
    }

    /// Bytes consumed within this slice, independent of its logical offset.
    #[must_use]
    pub const fn consumed(&self) -> usize {
        self.pos
    }

    #[inline]
    #[must_use]
    pub const fn pos(&self) -> usize {
        self.offset + self.pos
    }

    #[inline]
    #[must_use]
    pub const fn end_pos(&self) -> usize {
        self.offset + self.buf.len()
    }

    /// Return the next byte without consuming it, or `None` at end of input.
    #[inline]
    #[must_use]
    pub fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    /// Return the not-yet-consumed bytes without advancing. Useful for
    /// non-consuming inspection such as header/magic detection.
    #[inline]
    #[must_use]
    pub const fn remaining(&self) -> &'a [u8] {
        // `self.pos <= self.buf.len()` always holds, so this never panics.
        let (_, rest) = self.buf.split_at(self.pos);
        rest
    }

    /// Consume and return the next byte, or `None` at end of input.
    #[inline]
    pub fn next_byte(&mut self) -> Option<u8> {
        let b = self.buf.get(self.pos).copied()?;
        self.pos += 1;
        Some(b)
    }

    #[inline]
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], ParseError> {
        // `self.pos <= self.buf.len()` always holds, so this slice never panics.
        let remaining = &self.buf[self.pos..];
        let slice = remaining
            .get(..len)
            .ok_or_else(|| short_read(len, remaining))?;
        self.pos += len;
        Ok(slice)
    }

    #[inline]
    pub fn skip(&mut self, len: usize) -> Result<(), ParseError> {
        if len > self.buf.len() - self.pos {
            return Err(short_skip());
        }
        self.pos += len;
        Ok(())
    }
}

#[cold]
fn short_read(len: usize, remaining: &[u8]) -> ParseError {
    ParseError::incomplete(format!(
        "read_bytes: not enough data, need {} more bytes",
        len - remaining.len()
    ))
}

#[cold]
fn short_skip() -> ParseError {
    ParseError::incomplete("skip: not enough data")
}
