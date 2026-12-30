//! Small binary reader and writer used by the file formats (little-endian, varints, length-prefixed strings), and the
//! zstd calls of the crate.
//!
//! **zstd contexts are kept.** `zstd::bulk::compress` and `decompress` make and free a context for every call. A file
//! is encoded with one [`Compressor`] for all its blocks, which gives the bytes the one-shot call gives.

use crate::error::{Error, Result};
use crate::varint;

/// A zstd compressor that is kept for the blocks of one file: its context is made once.
pub(crate) struct Compressor(zstd::bulk::Compressor<'static>);

impl Compressor {
    /// A compressor for `level` (0 is zstd's default, as for `zstd::bulk::compress`).
    pub(crate) fn new(level: i32) -> std::io::Result<Self> {
        zstd::bulk::Compressor::new(level).map(Self)
    }

    /// A compressor for one large input of `len` bytes: an index file.
    ///
    /// Below level [`WIDE_FROM_LEVEL`], or up to [`WIDE_FROM`] bytes, it is [`Compressor::new`] and writes the same
    /// bytes: there the tables zstd makes are small. Above, zstd sizes its two search tables by the input (85 MiB of
    /// context at level 19 for 18 MiB, measured) and looks back as far as the window of its level (8 MiB at 19, 4 MiB
    /// from 10 to 16). Here each table has at most 2^[`WIDE_TABLE_LOG`] entries (17 MiB of context at level 19,
    /// 10 MiB at 12, whatever the input), and the window is the whole input, which costs a one-shot compression no
    /// memory. Measured on index files of 1.5 to 17 MiB at levels 12 and 19: never slower (0.70 to 0.95 of the time),
    /// the same size up to 3 MiB, 0.2% larger at 7 MiB, 15% smaller at 17 MiB, where the lists of a word and of its
    /// folded form are farther apart than the window was (DESIGN.md decision 215). zstd's long-distance matcher was
    /// tried with it: 1 to 3% smaller above 7 MiB, and 0.15 to 0.2 s slower at every size, which a commit of 20,000
    /// rows shows. The frame is an ordinary one.
    pub(crate) fn wide(level: i32, len: usize) -> std::io::Result<Self> {
        use zstd::zstd_safe::CParameter;
        let mut compressor = zstd::bulk::Compressor::new(level)?;
        if level >= WIDE_FROM_LEVEL && len > WIDE_FROM {
            let window = len.next_power_of_two().trailing_zeros().clamp(WIDE_TABLE_LOG, WIDE_WINDOW_LOG_MAX);
            compressor.set_parameter(CParameter::WindowLog(window))?;
            compressor.set_parameter(CParameter::ChainLog(WIDE_TABLE_LOG))?;
            compressor.set_parameter(CParameter::HashLog(WIDE_TABLE_LOG))?;
        }
        Ok(Self(compressor))
    }

    /// One frame holding `raw`: the bytes `zstd::bulk::compress(raw, level)` gives, whatever was compressed before.
    pub(crate) fn compress(&mut self, raw: &[u8]) -> std::io::Result<Vec<u8>> {
        self.0.compress(raw)
    }
}

/// The input size above which [`Compressor::wide`] sets its own search tables.
pub(crate) const WIDE_FROM: usize = 1 << 20;
/// log2 of the entries of each of the two search tables of [`Compressor::wide`] (4 bytes an entry: 8 MiB each). With
/// 2^20 an index of 7 MiB was 0.8% larger at level 19 and 11% larger at level 12.
const WIDE_TABLE_LOG: u32 = 21;
/// The first level at which zstd's own tables for a large input are larger than those of [`Compressor::wide`] (zstd
/// 1.5.7: level 9 has tables of 2^20 and 2^21 entries, 11 MiB of context; level 10, 2^21 and 2^22, 21 MiB; level
/// 12, 40 MiB; level 19, 85 MiB). The levels below keep their own tables, their strategies and their bytes.
const WIDE_FROM_LEVEL: i32 = 10;
/// The largest window zstd takes on every platform (2^30; an index is at most [`MAX_INDEX_RAW_BYTES`], the same).
const WIDE_WINDOW_LOG_MAX: u32 = 30;

/// The largest value (a string as it is stored, or a blob with its length) that a row takes. A bigger one is refused when the
/// row is pushed, so that no block of the row heap exceeds [`MAX_BLOCK_RAW_BYTES`]. Also the largest target size of a block.
pub(crate) const MAX_ENTRY_BYTES: usize = 64 << 20;

/// The largest raw size of a block of the row heap, of a segment or of the word heap: a block closes once it has reached its
/// target size (at most [`MAX_ENTRY_BYTES`]) and holds at most one entry beyond it. A reader refuses a block that states more,
/// so that a crafted file cannot make it reserve gigabytes.
pub(crate) const MAX_BLOCK_RAW_BYTES: u64 = 2 * MAX_ENTRY_BYTES as u64;

/// The largest raw size of an index (the segment index of a footer, or an index file): far above any real one, and a quarter of
/// what the 32-bit length of the formats could state.
pub(crate) const MAX_INDEX_RAW_BYTES: u64 = 1 << 30;

/// Decompresses the zstd frame `comp`, whose content is `raw_len` bytes as a file says, or fails with
/// `Error::Corrupt(what)`. A `raw_len` above `max_raw` fails the same way.
///
/// `raw_len` comes from a header that no checksum may cover, and zstd allocates it before it decompresses: so it is
/// compared first with the cap and with the size the frame states (every frame the crate writes states it), and a
/// damaged length fails without the allocation, which could abort the process.
pub(crate) fn decompress_exact(comp: &[u8], raw_len: u64, max_raw: u64, what: &'static str) -> Result<Vec<u8>> {
    if raw_len > max_raw {
        return Err(Error::Corrupt(what));
    }
    match zstd::zstd_safe::get_frame_content_size(comp) {
        Ok(Some(stated)) if stated == raw_len => {}
        _ => return Err(Error::Corrupt(what)),
    }
    let raw_len = usize::try_from(raw_len).map_err(|_| Error::Corrupt(what))?;
    let raw = zstd::bulk::decompress(comp, raw_len).map_err(|_| Error::Corrupt(what))?;
    if raw.len() != raw_len {
        return Err(Error::Corrupt(what));
    }
    Ok(raw)
}

/// Appends binary values to a buffer.
#[derive(Default)]
pub(crate) struct Writer {
    pub(crate) buf: Vec<u8>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn varint(&mut self, v: u64) {
        varint::put(&mut self.buf, v);
    }

    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.varint(v.len() as u64);
        self.buf.extend_from_slice(v);
    }

    pub(crate) fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
}

/// Reads binary values from a slice; every read can fail with [`Error::Corrupt`].
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).filter(|&end| end <= self.buf.len()).ok_or_else(|| Error::Corrupt("unexpected end of data"))?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    pub(crate) fn varint(&mut self) -> Result<u64> {
        varint::get(self.buf, &mut self.pos)
    }

    pub(crate) fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = usize::try_from(self.varint()?).map_err(|_| Error::Corrupt("length"))?;
        self.take(len)
    }

    pub(crate) fn str(&mut self) -> Result<String> {
        crate::utf8::string_of(self.bytes()?, "text is not UTF-8")
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }
}
