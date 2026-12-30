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
    for (level, len) in [(19, WIDE_FROM), (19, 4096), (WIDE_FROM_LEVEL - 1, text.len()), (3, text.len()), (0, text.len()), (-5, text.len())]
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
        let _ = r.u8().and_then(|_| r.u32()).and_then(|_| r.u64()).and_then(|_| r.varint()).and_then(|_| r.str()).and_then(|_| r.bytes());
    }
    assert!(Reader::new(&[5, b'a']).str().is_err());
}
