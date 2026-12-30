use super::*;

#[test]
#[cfg(feature = "mmap")]
fn allocate_grows_reserves_and_never_shortens() {
    use std::os::unix::fs::MetadataExt;
    let file = tempfile::tempfile().unwrap();
    let len = 1 << 20;
    allocate(&file, len).unwrap();
    assert_eq!(file.metadata().unwrap().len(), len);
    allocate(&file, 4096).unwrap();
    assert_eq!(file.metadata().unwrap().len(), len);
    // the space stays after a truncation that keeps it, and the length comes back
    file.set_len(len - 1).unwrap();
    allocate(&file, len).unwrap();
    assert_eq!(file.metadata().unwrap().len(), len);
    // a sparse file gets its blocks
    let sparse = tempfile::tempfile().unwrap();
    sparse.set_len(len).unwrap();
    allocate(&sparse, len).unwrap();
    #[cfg(target_os = "linux")]
    assert!(sparse.metadata().unwrap().blocks() * 512 >= len);
}

#[test]
fn a_lock_on_a_read_only_handle_is_an_error_and_not_held() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let read_only = File::open(file.path()).unwrap();
    assert_eq!(set_byte_lock(&read_only, 1, true).unwrap_err().raw_os_error(), Some(libc::EBADF));
}

#[test]
#[cfg(feature = "mmap")]
fn a_map_reads_from_an_unaligned_offset_writes_through_and_may_be_empty() {
    use std::io::{Read, Write};
    let mut file = tempfile::tempfile().unwrap();
    let bytes: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    file.write_all(&bytes).unwrap();
    let part = Map::new(&file, 5000, 10_000, false).unwrap();
    // SAFETY: nothing writes these bytes while the slice lives
    #[allow(unsafe_code)]
    let seen = unsafe { std::slice::from_raw_parts(part.as_ptr(), part.len()) };
    assert_eq!(seen, &bytes[5000..15_000]);
    drop(part);
    let whole = Map::new(&file, 0, bytes.len(), true).unwrap();
    // SAFETY: within the map, which is writable
    #[allow(unsafe_code)]
    unsafe {
        whole.as_mut_ptr().write(255);
    }
    let mut first = [0];
    std::os::unix::fs::FileExt::read_exact_at(&file, &mut first, 0).unwrap();
    assert_eq!(first, [255]);
    let empty = tempfile::tempfile().unwrap();
    assert_eq!(Map::new(&empty, 0, 0, false).unwrap().len(), 0);
    let _ = file.read(&mut first);
}
