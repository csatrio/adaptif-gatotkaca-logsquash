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
