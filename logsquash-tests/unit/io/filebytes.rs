use super::*;

#[test]
fn reads_files_including_empty_ones() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"hello").unwrap();
    std::fs::write(dir.path().join("b"), b"").unwrap();
    assert_eq!(&*FileBytes::open(&dir.path().join("a")).unwrap(), b"hello");
    assert!(FileBytes::open(&dir.path().join("b")).unwrap().is_empty());
    assert!(FileBytes::open(&dir.path().join("missing")).is_err());
}

#[test]
fn a_range_is_read_at_any_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pack");
    let bytes: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &bytes).unwrap();
    // on both sides of a page boundary: a map starts at the page before and the slice at the offset
    for offset in [0usize, 1, 4095, 4096, 4097] {
        for len in [1usize, 100, bytes.len() - offset] {
            let range = FileBytes::open_range(&path, offset as u64, len as u64).unwrap();
            assert_eq!(&*range, &bytes[offset..offset + len], "offset {offset}, length {len}");
        }
    }
    assert!(FileBytes::open_range(&path, 5, 0).unwrap().is_empty());
    assert!(FileBytes::open_range(&path, bytes.len() as u64, 0).unwrap().is_empty());
    // a range the file does not hold: refused, not mapped
    for (offset, len) in [(0, bytes.len() as u64 + 1), (9_999, 2), (10_001, 0), (u64::MAX, 2)] {
        let refused = FileBytes::open_range(&path, offset, len);
        assert!(matches!(refused, Err(crate::error::Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof), "{offset}, {len}");
    }
    assert!(FileBytes::open_range(&dir.path().join("missing"), 0, 1).is_err());
}
