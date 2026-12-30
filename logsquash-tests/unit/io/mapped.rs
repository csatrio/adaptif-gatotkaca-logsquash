use super::*;
use std::process::Command;
use std::time::{Duration, Instant};

const SMALL: ChunkSizes = ChunkSizes { min: 4096, max: 16384 };

fn open_writer(base: &Path, counters: Arc<CounterFile>) -> (Region, RegionWriter) {
    let (region, writer) = Region::open(base, counters, 0, 1, SMALL, true).unwrap();
    (region, writer.expect("a writable region has a writer"))
}

fn writer(dir: &Path) -> (Arc<CounterFile>, Region, RegionWriter) {
    let counters = Arc::new(CounterFile::create(&dir.join("r.ctr"), 4).unwrap());
    let (region, writer) = open_writer(&dir.join("r"), counters.clone());
    (counters, region, writer)
}

fn reader(dir: &Path, sizes: ChunkSizes) -> Region {
    let counters = Arc::new(CounterFile::open(&dir.join("r.ctr"), false).unwrap());
    let (region, writer) = Region::open(&dir.join("r"), counters, 0, 1, sizes, false).unwrap();
    assert!(writer.is_none(), "a read-only region has no writer");
    region
}

/// A test record: `[u64 number][u32 payload length][payload]`, the payload bytes derived from the number.
fn record(number: u64, payload: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload);
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(&(payload as u32).to_le_bytes());
    out.extend((0..payload).map(|j| (number as u8).wrapping_add(j as u8)));
    out
}

/// Parses the record at the start of `bytes`, checks its payload and returns (number, length in bytes).
fn parse(bytes: &[u8]) -> (u64, u64) {
    let number = u64_at(bytes, 0);
    let payload = u32_at(bytes, 8) as usize;
    let body = &bytes[12..12 + payload];
    assert!(body.iter().enumerate().all(|(j, &b)| b == (number as u8).wrapping_add(j as u8)), "payload of record {number}");
    (number, 12 + payload as u64)
}

fn read_all(region: &Region, limit: u64) -> Vec<u64> {
    let mut at = 0;
    let mut numbers = Vec::new();
    while at < limit {
        let (number, len) = parse(&region.slice_from(at, limit).unwrap());
        numbers.push(number);
        at += len;
    }
    assert_eq!(at, limit);
    numbers
}

fn payload_of(number: u64) -> usize {
    if number % 97 == 5 { 40_000 } else { (number % 300) as usize }
}

/// A region with a checksum, with `records` records published; returns the slots as they were before the last
/// publish and after it: (prev, sum, chunks, len).
fn summed(dir: &Path, counters: &Arc<CounterFile>, records: u64) -> ([u64; 4], [u64; 4]) {
    let slots = || [counters.load(3), counters.load(2), counters.load(1), counters.load(0)];
    let (region, writer) = Region::open_with_sum(&dir.join("r"), counters.clone(), (0, 1, Some(2)), SMALL, true).unwrap();
    let mut writer = writer.unwrap();
    let mut before = slots();
    for number in 0..records {
        before = slots();
        // the last record opens a chunk of its own: the chunk count moves with it
        let payload = if number + 1 == records { 20_000 } else { payload_of(number) };
        writer.append(&region, &record(number, payload)).unwrap();
        writer.publish(&region);
    }
    (before, slots())
}

/// A writer killed between any two of the stores of a publish leaves a region that opens, with the bytes of the
/// publish before; every later publish and open works. A page that is no state of a writer is refused.
#[test]
fn a_checksum_is_for_the_published_bytes_in_every_cut_of_a_publish() {
    // the stores of a publish in their order: prev, sum, chunks, len
    for cut in 0..=4 {
        let dir = tempfile::tempdir().unwrap();
        let counters = Arc::new(CounterFile::create(&dir.path().join("c"), 4).unwrap());
        let (before, after) = summed(dir.path(), &counters, 12);
        assert!(after[1] != 0 && after[0] != after[1] && before[3] < after[3] && before[2] < after[2], "{before:?} {after:?}");
        // `before[0]` is the sum of two publishes ago: the first store of the last publish made it `before[1]`
        let stored = [before[1], after[1], after[2], after[3]];
        let state: Vec<u64> = (0..4).map(|i| if i < cut { stored[i] } else { before[i] }).collect();
        for (slot, value) in [3, 2, 1, 0].into_iter().zip(&state) {
            counters.store(slot, *value);
        }
        let published = if cut == 4 { 12 } else { 11 };
        for writable in [false, true] {
            let (region, writer) =
                Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, Some(2)), SMALL, writable).unwrap();
            assert_eq!(read_all(&region, region.published_len()).len(), published, "cut {cut}, writable {writable}");
            if let Some(mut writer) = writer {
                assert_eq!(counters.load(2), counters.load(3), "cut {cut}: both slots say the length after a writable open");
                for number in 100..103 {
                    writer.append(&region, &record(number, payload_of(number))).unwrap();
                    writer.rollback(&region).unwrap();
                    writer.append(&region, &record(number, payload_of(number))).unwrap();
                    writer.publish(&region);
                }
            }
        }
        let (region, _) = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, Some(2)), SMALL, true).unwrap();
        assert_eq!(read_all(&region, region.published_len()).len(), published + 3, "cut {cut}");
        drop(region);
        // sums of other lengths: no state of a writer
        counters.store(2, pack_sum(1, 1));
        counters.store(3, pack_sum(2, 2));
        for writable in [false, true] {
            let opened = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, Some(2)), SMALL, writable);
            assert!(matches!(opened, Err(Error::Corrupt("pending checksum of another length"))), "cut {cut}");
        }
    }
}

/// What a power loss leaves: the counters of a late moment and a page of the bytes as zeros (or of an earlier
/// moment). A region with a checksum refuses it; one without (a counter file of an older writer) takes it.
#[test]
fn published_bytes_that_do_not_match_their_checksum_are_corrupt() {
    for sums in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c");
        let counters = if sums { CounterFile::create(&path, 4) } else { CounterFile::create_without_sums(&path, 4) };
        let counters = Arc::new(counters.unwrap());
        assert_eq!(counters.has_sums(), sums);
        let sum = sums.then_some(2);
        let (region, writer) = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, sum), SMALL, true).unwrap();
        let mut writer = writer.unwrap();
        for number in 0..40 {
            writer.append(&region, &record(number, 200)).unwrap();
            writer.publish(&region);
        }
        assert_eq!(counters.load(2) != 0, sums);
        drop((region, writer));
        let chunk = chunk_path(&dir.path().join("r"), 0);
        let mut bytes = std::fs::read(&chunk).unwrap();
        // within a payload, so that the records still parse
        bytes[PAGE as usize + 2 * 212 + 12..PAGE as usize + 2 * 212 + 100].fill(0);
        std::fs::write(&chunk, &bytes).unwrap();
        for writable in [false, true] {
            let opened = Region::open_with_sum(&dir.path().join("r"), counters.clone(), (0, 1, sum), SMALL, writable);
            match opened {
                Err(Error::Corrupt("pending bytes do not match their checksum")) => assert!(sums),
                Ok(_) => assert!(!sums),
                Err(e) => panic!("{e:?}"),
            }
        }
        // an older writer must not append to a file with checksums: it does not know the format
        let header = std::fs::read(&path).unwrap();
        assert_eq!(u32_at(&header, 8), if sums { FORMAT_SUMS } else { FORMAT });
    }
}

#[test]
fn counter_file_round_trip_and_checks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c");
    let counters = CounterFile::create(&path, 3).unwrap();
    counters.store(2, 42);
    assert!(matches!(CounterFile::create(&path, 3), Err(Error::Io(e)) if e.kind() == ErrorKind::AlreadyExists));
    let reader = CounterFile::open(&path, false).unwrap();
    assert_eq!((reader.slots(), reader.load(0), reader.load(2)), (3, 0, 42));
    counters.store(0, 7);
    assert_eq!(reader.load(0), 7, "a store is seen through another mapping");
    drop((counters, reader));

    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] = b'X';
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(CounterFile::open(&path, false), Err(Error::Corrupt(_))));
    bytes[0] = b'L';
    bytes[8] = 9;
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(CounterFile::open(&path, false), Err(Error::UnsupportedVersion)));
    std::fs::write(&path, &bytes[..100]).unwrap();
    assert!(matches!(CounterFile::open(&path, false), Err(Error::Corrupt(_))));
}

#[test]
fn chunk_capacities_grow_and_fit_large_entries() {
    let sizes = ChunkSizes { min: 4096, max: 32768 };
    let caps: Vec<u64> = (0..6).map(|i| sizes.capacity(i, 1)).collect();
    assert_eq!(caps, [4096, 8192, 16384, 32768, 32768, 32768]);
    assert_eq!(sizes.capacity(0, 50_000), 53_248);
    assert_eq!(sizes.capacity(200, 1), 32768);
    assert_eq!(ChunkSizes { min: 1, max: 1 }.capacity(0, 1), PAGE);
}

#[test]
fn appends_are_invisible_until_published() {
    let dir = tempfile::tempdir().unwrap();
    let (_counters, region, mut w) = writer(dir.path());
    let other = reader(dir.path(), SMALL);
    assert_eq!(w.append(&region, &record(0, 10)).unwrap(), 0);
    assert_eq!((w.written_len(), region.published_len(), other.refresh().unwrap()), (22, 0, 0));
    assert!(region.slice_from(0, u64::MAX).is_err(), "unpublished bytes cannot be read, even by the writer");
    w.publish(&region);
    assert_eq!(other.refresh().unwrap(), 22);
    assert_eq!(read_all(&other, 22), [0]);
    assert_eq!(read_all(&region, region.published_len()), [0]);
    assert_eq!(w.append(&region, &[]).unwrap(), 22);
}

/// A writer killed between the two stores of `publish`: the chunk count names a chunk that starts past the length.
/// Before the fix the next writer's cursor sat before that chunk, and `append` wrapped `offset - start`.
#[test]
fn a_publish_cut_between_its_two_stores_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let (counters, region, mut w) = writer(dir.path());
    w.append(&region, &record(0, 1000)).unwrap();
    w.publish(&region);
    let published = region.published_len();
    // the row that is cut: one entry still fits the first chunk, the next one needs a new chunk
    w.append(&region, &record(1, 1000)).unwrap();
    w.append(&region, &record(2, 4000)).unwrap();
    assert_eq!(region.chunk_count(), 2);
    counters.store(1, 2); // the count is stored, the length is not
    drop((region, w));

    // a reader in the window does not map the chunk that holds nothing published
    let other = reader(dir.path(), SMALL);
    assert_eq!((other.refresh().unwrap(), other.chunk_count()), (published, 1));
    // nor fails when the reopening writer has deleted it while the count still names it
    let base = dir.path().join("r");
    std::fs::copy(chunk_path(&base, 1), dir.path().join("kept")).unwrap();
    std::fs::remove_file(chunk_path(&base, 1)).unwrap();
    let late = reader(dir.path(), SMALL);
    assert_eq!((late.refresh().unwrap(), late.chunk_count()), (published, 1));
    std::fs::rename(dir.path().join("kept"), chunk_path(&base, 1)).unwrap();

    let (region, mut w) = open_writer(&dir.path().join("r"), counters.clone());
    assert_eq!((region.chunk_count(), counters.load(1), w.written_len()), (1, 1, published));
    // a smaller entry than the first one that was cut, then one that needs a new chunk
    for (number, payload) in [(3, 10), (4, 4000), (5, 20)] {
        w.append(&region, &record(number, payload)).unwrap();
    }
    w.publish(&region);
    let len = other.refresh().unwrap();
    assert_eq!(read_all(&other, len), [0, 3, 4, 5]);
    assert_eq!(read_all(&region, region.published_len()), [0, 3, 4, 5]);
}

/// The same cut when the counted chunk starts exactly at the published length (the cut row opened the chunk). A writer
/// that kept it would put a bigger entry in a second chunk with the same start, and no reader could open the region.
#[test]
fn a_publish_cut_at_a_chunk_boundary_leaves_no_two_chunks_with_one_start() {
    let dir = tempfile::tempdir().unwrap();
    let (counters, region, mut w) = writer(dir.path());
    w.append(&region, &record(0, 1000)).unwrap();
    w.publish(&region);
    let published = region.published_len();
    w.append(&region, &record(1, 4000)).unwrap(); // does not fit the rest of the first chunk
    assert_eq!(region.chunk_count(), 2);
    counters.store(1, 2); // the count is stored, the length is not
    drop((region, w));

    let other = reader(dir.path(), SMALL);
    assert_eq!((other.refresh().unwrap(), other.chunk_count()), (published, 1), "it holds nothing published");
    let (region, mut w) = open_writer(&dir.path().join("r"), counters.clone());
    assert_eq!((region.chunk_count(), counters.load(1), w.written_len()), (1, 1, published));
    // bigger than the chunk that was cut would have been
    for (number, payload) in [(2, 9000), (3, 10)] {
        w.append(&region, &record(number, payload)).unwrap();
    }
    w.publish(&region);
    let fresh = reader(dir.path(), SMALL);
    let len = fresh.refresh().unwrap();
    assert_eq!(read_all(&fresh, len), [0, 2, 3]);
    assert_eq!(read_all(&region, region.published_len()), [0, 2, 3]);
}

#[test]
fn entries_never_cross_chunks_and_readers_follow_new_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let (_counters, region, mut w) = writer(dir.path());
    let other = reader(dir.path(), SMALL);
    let mut expected_len = 0;
    for number in 0..400 {
        let bytes = record(number, payload_of(number));
        let offset = w.append(&region, &bytes).unwrap();
        assert_eq!(offset, expected_len, "logical offsets are dense");
        expected_len += bytes.len() as u64;
        if number % 7 == 0 {
            w.publish(&region);
        }
    }
    w.publish(&region);
    assert!(region.chunk_count() > 10);
    let len = other.refresh().unwrap();
    assert_eq!(len, expected_len);
    assert_eq!(other.chunk_count(), region.chunk_count());
    assert_eq!(read_all(&other, len), (0..400).collect::<Vec<_>>());
    // a range across chunks is copied, one inside a chunk is borrowed
    let whole = other.range(0, len, len).unwrap();
    assert!(matches!(whole, RegionBytes::Owned(_)));
    assert_eq!(whole.len() as u64, len);
    assert!(matches!(other.range(0, 12, len).unwrap(), RegionBytes::Mapped(_)));
    assert_eq!(&*other.range(0, 12, len).unwrap(), &whole[..12]);
    // a limit below the published length hides the rest
    assert_eq!(read_all(&other, 12 + 13), [0, 1]);
    assert!(other.read(0, len, len).is_err(), "a read must stay in one chunk");
}

#[test]
#[should_panic(expected = "a region writer used with another region")]
fn a_writer_only_writes_its_own_region() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (_counters_a, region_a, _writer_a) = writer(a.path());
    let (_counters_b, _region_b, mut writer_b) = writer(b.path());
    let _ = writer_b.append(&region_a, b"bytes");
}

/// Reader threads that map the same new chunks at once all end with the whole list, whoever stores it.
#[test]
fn concurrent_refreshes_keep_every_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let (_counters, region, mut w) = writer(dir.path());
    let other = Arc::new(reader(dir.path(), SMALL));
    let mut len = 0;
    for round in 0..20u64 {
        for number in round * 20..(round + 1) * 20 {
            len += record(number, 3000).len() as u64;
            w.append(&region, &record(number, 3000)).unwrap();
        }
        w.publish(&region);
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let other = other.clone();
                std::thread::spawn(move || {
                    let seen = other.refresh().unwrap();
                    read_all(&other, seen).len() as u64
                })
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), (round + 1) * 20);
        }
        assert_eq!((other.refresh().unwrap(), other.chunk_count()), (len, region.chunk_count()));
    }
}

#[test]
fn rollback_forgets_unpublished_bytes_and_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let (_counters, region, mut w) = writer(dir.path());
    w.append(&region, &record(0, 3000)).unwrap();
    w.publish(&region);
    // does not fit in the first chunk: creates chunk 1, which is never published
    w.append(&region, &record(1, 3000)).unwrap();
    assert!(chunk_path(&dir.path().join("r"), 1).exists());
    w.rollback(&region).unwrap();
    assert!(!chunk_path(&dir.path().join("r"), 1).exists());
    assert_eq!((w.written_len(), region.chunk_count()), (3012, 1));
    // writing continues as if the rolled-back row never happened
    w.append(&region, &record(2, 50)).unwrap();
    w.append(&region, &record(3, 3000)).unwrap();
    w.publish(&region);
    assert_eq!(read_all(&region, region.published_len()), [0, 2, 3]);
    assert_eq!(read_all(&reader(dir.path(), SMALL), region.published_len()), [0, 2, 3]);
}

#[test]
fn reopening_a_writer_recovers_the_published_state() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (_counters, region, mut w) = writer(dir.path());
        for number in 0..50 {
            w.append(&region, &record(number, payload_of(number))).unwrap();
        }
        w.publish(&region);
        // unpublished: a partial row in the last chunk and a new chunk, as left by a crash
        w.append(&region, &record(50, 100)).unwrap();
        w.append(&region, &record(51, 20_000)).unwrap();
        std::fs::write(tmp_path(&chunk_path(&dir.path().join("r"), region.chunk_count())), b"junk").unwrap();
    }
    let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), true).unwrap());
    let (region, mut w) = open_writer(&dir.path().join("r"), counters);
    let published = region.published_len();
    assert_eq!(w.written_len(), published);
    assert!(!chunk_path(&dir.path().join("r"), region.chunk_count()).exists());
    assert!(!tmp_path(&chunk_path(&dir.path().join("r"), region.chunk_count() + 1)).exists());
    assert_eq!(read_all(&region, published), (0..50).collect::<Vec<_>>());
    w.append(&region, &record(52, 10)).unwrap();
    w.publish(&region);
    let mut expected: Vec<u64> = (0..50).collect();
    expected.push(52);
    assert_eq!(read_all(&reader(dir.path(), SMALL), region.published_len()), expected);
}

#[test]
fn corrupt_chunk_headers_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (_counters, region, mut w) = writer(dir.path());
    w.append(&region, &record(0, 3000)).unwrap();
    w.append(&region, &record(1, 3000)).unwrap();
    w.publish(&region);
    drop(region);
    let path = chunk_path(&dir.path().join("r"), 1);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[24..32].copy_from_slice(&0u64.to_le_bytes()); // start offset 0 for the second chunk
    std::fs::write(&path, &bytes).unwrap();
    let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), false).unwrap());
    assert!(matches!(Region::open(&dir.path().join("r"), counters, 0, 1, SMALL, false).map(|_| ()), Err(Error::Corrupt(_))));
}

/// Entry point of the child processes of the cross-process tests; does nothing in a normal test run.
#[test]
fn child_process_entry() {
    let Ok(spec) = std::env::var("LSQ_MAPPED_CHILD") else { return };
    let (role, dir) = spec.split_once(':').unwrap();
    let dir = Path::new(dir);
    let (counters, region, mut w) = writer(dir);
    match role {
        "write" => {
            for number in 0..3000 {
                w.append(&region, &record(number, payload_of(number))).unwrap();
                if number % 5 == 0 {
                    w.publish(&region);
                }
            }
            w.publish(&region);
            counters.store(2, 1);
        }
        "abort" => {
            for number in 0..10 {
                w.append(&region, &record(number, 1000)).unwrap();
            }
            w.publish(&region);
            counters.store(2, region.chunk_count() as u64);
            // half a row in a new chunk, then the process dies without unwinding
            w.append(&region, &record(10, 20_000)).unwrap();
            std::process::abort();
        }
        other => panic!("unknown child role {other}"),
    }
}

fn spawn_child(role: &str, dir: &Path) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "io::mapped::tests::child_process_entry", "--test-threads=1", "--nocapture"])
        .env("LSQ_MAPPED_CHILD", format!("{role}:{}", dir.display()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn reader_process_follows_a_writer_process() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = spawn_child("write", dir.path());
    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.path().join("r.ctr").exists() {
        assert!(Instant::now() < deadline, "the writer process did not start");
        std::thread::sleep(Duration::from_millis(1));
    }
    let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), false).unwrap());
    let (region, _) = Region::open(&dir.path().join("r"), counters.clone(), 0, 1, SMALL, false).unwrap();
    let (mut at, mut next, mut refreshes) = (0, 0, 0);
    loop {
        assert!(Instant::now() < deadline, "the reader did not see every record");
        let done = counters.load(2) == 1;
        let len = region.refresh().unwrap();
        refreshes += 1;
        while at < len {
            let (number, size) = parse(&region.slice_from(at, len).unwrap());
            assert_eq!(number, next, "records arrive complete and in order");
            at += size;
            next += 1;
        }
        assert_eq!(at, len, "the published length ends on a record boundary");
        if done && next == 3000 {
            break;
        }
    }
    assert!(child.wait().unwrap().success());
    assert!(refreshes > 1);
}

#[test]
fn a_writer_killed_in_the_middle_of_a_row_loses_only_that_row() {
    let dir = tempfile::tempdir().unwrap();
    let status = spawn_child("abort", dir.path()).wait().unwrap();
    assert!(!status.success(), "the child aborts");
    let base = dir.path().join("r");
    let counters = Arc::new(CounterFile::open(&dir.path().join("r.ctr"), true).unwrap());
    let counted = counters.load(2) as usize;
    assert!(chunk_path(&base, counted).exists(), "the unpublished chunk was left behind");

    // a reader sees the published rows while the writer is gone
    let other = reader(dir.path(), SMALL);
    assert_eq!(read_all(&other, other.refresh().unwrap()), (0..10).collect::<Vec<_>>());

    let (region, mut w) = open_writer(&base, counters);
    assert!(!chunk_path(&base, counted).exists(), "recovery deletes the unpublished chunk");
    assert_eq!(w.written_len(), 10 * 1012);
    w.append(&region, &record(11, 20_000)).unwrap();
    w.publish(&region);
    let mut expected: Vec<u64> = (0..10).collect();
    expected.push(11);
    assert_eq!(other.refresh().unwrap(), region.published_len());
    assert_eq!(read_all(&other, region.published_len()), expected);
}
