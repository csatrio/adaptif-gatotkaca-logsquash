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

    /// Bytes of memory the zstd context holds now (its tables, sized by the largest input it has compressed).
    #[cfg(test)]
    pub(crate) fn context_bytes(&mut self) -> usize {
        self.0.context_mut().sizeof()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "zstd is foreign code")]
    fn a_raw_length_above_the_cap_is_refused() {
        let raw = vec![7u8; 1000];
        let comp = Compressor::new(3).unwrap().compress(&raw).unwrap();
        assert_eq!(decompress_exact(&comp, 1000, 1000, "x").unwrap(), raw);
        assert!(matches!(decompress_exact(&comp, 1000, 999, "x"), Err(Error::Corrupt("x"))));
    }

    #[test]
    #[cfg_attr(miri, ignore = "zstd is foreign code")]
    fn a_damaged_raw_length_is_corrupt_before_any_allocation() {
        let raw: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let comp = Compressor::new(3).unwrap().compress(&raw).unwrap();
        assert_eq!(decompress_exact(&comp, raw.len() as u64, 1 << 20, "x").unwrap(), raw);
        // a high bit flipped in a header no checksum covers: would ask zstd for 4 GiB
        for wrong in [raw.len() as u64 | 0x8000_0000, raw.len() as u64 - 1, raw.len() as u64 + 1, 0, u64::MAX] {
            assert!(matches!(decompress_exact(&comp, wrong, u64::MAX, "x"), Err(Error::Corrupt("x"))), "{wrong}");
        }
        assert!(matches!(decompress_exact(b"not zstd", 8, 1 << 20, "x"), Err(Error::Corrupt("x"))));
        let empty = Compressor::new(3).unwrap().compress(&[]).unwrap();
        assert_eq!(decompress_exact(&empty, 0, 1 << 20, "x").unwrap(), Vec::<u8>::new());
    }

    #[test]
    #[cfg_attr(miri, ignore = "zstd is foreign code")]
    fn a_kept_compressor_writes_the_same_bytes() {
        let mut seed = 7u64;
        let mut random = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as u8
        };
        let inputs: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![9],
            vec![3; 4096],
            (0..64 * 1024u32).flat_map(|n| n.to_le_bytes()).collect(),
            (0..1 << 20).map(|_| random()).collect(),
            "request 17 from host-3 finished with status 200\n".repeat(20_000).into_bytes(),
        ];
        for level in [1, 3, 19] {
            let expected: Vec<Vec<u8>> = inputs.iter().map(|raw| zstd::bulk::compress(raw, level).unwrap()).collect();
            // in order and in reverse order: what a context compressed before does not show in a frame
            let mut forward = Compressor::new(level).unwrap();
            let mut backward = Compressor::new(level).unwrap();
            for (raw, frame) in inputs.iter().zip(&expected) {
                assert_eq!(&forward.compress(raw).unwrap(), frame, "level {level}, {} bytes", raw.len());
            }
            for (raw, frame) in inputs.iter().zip(&expected).rev() {
                assert_eq!(&backward.compress(raw).unwrap(), frame, "level {level}, {} bytes, reversed", raw.len());
            }
        }
    }

    /// A wide compressor holds two tables of 8 MiB whatever the input, where the plain one of a high level holds
    /// tables sized by the input (85 MiB at level 19 for this one); its window is the whole input, so it finds a
    /// repeat that is farther than the window of its level; and its frame is one every reader reads.
    #[test]
    #[cfg_attr(miri, ignore = "zstd is foreign code")]
    fn a_wide_compressor_keeps_its_tables_small_and_its_window_whole() {
        // 18 MiB as an index has them: a megabyte of numbers that do not compress (a directory of hashes), and far
        // behind it the same megabyte again (the lists of a word and of its folded form), with text between
        let mut seed = 11u64;
        let noise: Vec<u8> = (0..1 << 20)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 33) as u8
            })
            .collect();
        let text = "request 17 from host-3 finished with status 200\n".repeat((16 << 20) / 48).into_bytes();
        let raw = [noise.as_slice(), text.as_slice(), noise.as_slice()].concat();
        let mut wide = Compressor::wide(19, raw.len()).unwrap();
        let frame = wide.compress(&raw).unwrap();
        assert!(wide.context_bytes() <= 20 << 20, "the wide context holds {} bytes", wide.context_bytes());
        // the second megabyte of noise is 17 MiB after the first: a window of 8 MiB writes it out again
        assert!(frame.len() < (1 << 20) + (1 << 19), "the far repeat was not found: {} bytes", frame.len());
        assert!(decompress_exact(&frame, raw.len() as u64, MAX_INDEX_RAW_BYTES, "x").unwrap() == raw);
    }

    #[test]
    #[cfg_attr(miri, ignore = "zstd is foreign code")]
    fn a_wide_compressor_of_a_small_input_or_a_low_level_is_the_plain_one() {
        let text = "request 17 from host-3 finished with status 200\n".repeat(60_000).into_bytes();
        assert!(text.len() > WIDE_FROM);
        for (level, len) in
            [(19, WIDE_FROM), (19, 4096), (WIDE_FROM_LEVEL - 1, text.len()), (3, text.len()), (0, text.len()), (-5, text.len())]
        {
            let raw = &text[..len];
            let frame = Compressor::wide(level, len).unwrap().compress(raw).unwrap();
            assert!(frame == zstd::bulk::compress(raw, level).unwrap(), "level {level}, {len} bytes");
        }
        // above both: its own frame, which reads back
        let frame = Compressor::wide(WIDE_FROM_LEVEL, text.len()).unwrap().compress(&text).unwrap();
        assert!(decompress_exact(&frame, text.len() as u64, MAX_INDEX_RAW_BYTES, "x").unwrap() == text);
    }

    #[test]
    fn round_trip_and_truncation() {
        let mut w = Writer::new();
        w.u8(7);
        w.u32(0xdead_beef);
        w.u64(u64::MAX - 1);
        w.varint(300);
        w.str("héllo");
        w.bytes(&[1, 2, 3]);
        let mut r = Reader::new(&w.buf);
        assert_eq!((r.u8().unwrap(), r.u32().unwrap(), r.u64().unwrap(), r.varint().unwrap()), (7, 0xdead_beef, u64::MAX - 1, 300));
        assert_eq!((r.str().unwrap(), r.bytes().unwrap()), ("héllo".to_string(), &[1u8, 2, 3][..]));
        assert!(r.is_empty());
        for cut in 0..w.buf.len() {
            let mut r = Reader::new(&w.buf[..cut]);
            let _ =
                r.u8().and_then(|_| r.u32()).and_then(|_| r.u64()).and_then(|_| r.varint()).and_then(|_| r.str()).and_then(|_| r.bytes());
        }
        assert!(Reader::new(&[5, b'a']).str().is_err());
    }
}
