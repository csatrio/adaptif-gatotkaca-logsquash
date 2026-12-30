use super::*;
use crate::schema::Column;
use crate::types::ColumnType;

/// A read-only open takes no published length on trust: a counter page whose magic survives but whose cells length is
/// past the chunks (a torn page after a power loss) is `Corrupt`, as it is for a writable open, not a huge count of
/// rows that were never written and read as zeros.
#[test]
#[cfg_attr(miri, ignore = "real files and memory maps")]
fn a_read_only_buffer_rejects_a_published_length_past_its_chunks() {
    let words = Words::new(usize::MAX);
    let options = DataFrameOptions::default();
    let sizes = ChunkSizes { min: 4096, max: 16384 };
    let numeric = Arc::new(Schema::new(vec![Column::new("n", ColumnType::U64)]).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let (epoch, mut epoch_writer) = Epoch::create(dir.path(), 9, 1, 0, sizes).unwrap();
    let (frame, mut writer) = epoch.open_frame(0, numeric.clone(), &words, &options).unwrap().unwrap();
    frame.push_row(writer.as_mut().unwrap(), &mut epoch_writer, &[Value::U64(7)]).unwrap();
    drop((frame, writer, epoch, epoch_writer));
    let ctr = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().ends_with(".f0.ctr"))
        .unwrap();
    let mut bytes = std::fs::read(&ctr).unwrap();
    bytes[64..72].copy_from_slice(&(1u64 << 40).to_le_bytes()); // the cells length: 2^36 rows of 16 bytes
    std::fs::write(&ctr, &bytes).unwrap();

    let (epoch, _) = Epoch::open(dir.path(), 9, 1, 0, sizes, false).unwrap().unwrap();
    let opened = epoch.open_frame(0, numeric, &words, &options);
    assert!(matches!(
        opened.map(|o| o.map(|(frame, _)| frame.published_rows())),
        Err(Error::Corrupt(_)) | Ok(Some(Err(Error::Corrupt(_))))
    ));
}
