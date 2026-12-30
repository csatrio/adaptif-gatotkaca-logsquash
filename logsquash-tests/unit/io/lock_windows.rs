use super::*;

#[test]
fn a_second_lock_is_refused_until_the_first_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let first = FileLock::try_lock(&path).unwrap();
    assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
    drop(first);
    FileLock::try_lock(&path).unwrap();
}

#[test]
fn a_locked_file_cannot_be_deleted_or_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let lock = FileLock::try_lock(&path).unwrap();
    assert!(std::fs::remove_file(&path).is_err());
    assert!(std::fs::rename(&path, dir.path().join("other")).is_err());
    lock.remove();
    assert!(!path.exists());
}
