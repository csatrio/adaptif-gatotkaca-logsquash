//! LEB128 variable-length integers.

use crate::error::{Error, Result};
use bytes::BufMut;

/// Appends `v` to `out` as a LEB128 varint (1 to 10 bytes).
pub fn put(out: &mut impl BufMut, mut v: u64) {
    while v >= 0x80 {
        out.put_u8((v as u8) | 0x80);
        v >>= 7;
    }
    out.put_u8(v as u8);
}

/// Reads a varint from `buf` at `*pos` and advances `*pos` past it.
///
/// Always inlined: it is the innermost step of every decode loop (a posting list, a symbol stream). Left to the
/// compiler, whether it was inlined changed with unrelated code, and an indexed search then took 2.6 times as long;
/// `#[inline]` alone did not change that (DESIGN.md decision 187).
#[inline(always)]
pub fn get(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(*pos).ok_or_else(|| Error::Corrupt("varint: unexpected end"))?;
        *pos += 1;
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(Error::Corrupt("varint: overflow"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}
