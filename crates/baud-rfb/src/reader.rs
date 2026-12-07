//! A bounds-checked big-endian cursor over buffered input. Running out of bytes is not an
//! error: the parser rewinds and waits for more (sans-IO partial input).

use crate::RfbError;

/// Why a parse step stopped.
#[derive(Debug)]
pub(crate) enum Stop {
    /// Not enough bytes buffered yet; nothing was consumed.
    More,
    Fail(RfbError),
}

impl From<RfbError> for Stop {
    fn from(e: RfbError) -> Self {
        Stop::Fail(e)
    }
}

pub(crate) type Step<T> = Result<T, Stop>;

pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn take(&mut self, n: usize) -> Step<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Stop::More)?;
        if end > self.buf.len() {
            return Err(Stop::More);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub(crate) fn u8(&mut self) -> Step<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Step<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Step<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn i32(&mut self) -> Step<i32> {
        Ok(self.u32()? as i32)
    }

    /// Tight's "compact length": 1–3 bytes, 7 bits each, least significant group first.
    pub(crate) fn compact_len(&mut self) -> Step<usize> {
        let a = self.u8()? as usize;
        if a & 0x80 == 0 {
            return Ok(a);
        }
        let b = self.u8()? as usize;
        if b & 0x80 == 0 {
            return Ok((a & 0x7f) | (b << 7));
        }
        let c = self.u8()? as usize;
        Ok((a & 0x7f) | ((b & 0x7f) << 7) | (c << 14))
    }
}
