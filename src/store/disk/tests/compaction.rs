use crate::disk::{DiskOptions, DiskStats, DiskStore, FaultFile, StoreFile};
use crate::store::suite::block_on;
use crate::{Delete, Direction, Error, KeyValue, Scan, Set};
use std::ops::Bound;
use std::thread;
use std::time::{Duration, Instant};

/// The number of keys that a fragmented store had before most were deleted.
const KEYS: u64 = 4000;

/// Options whose background compaction runs once a tenth of the file is free.
fn eager() -> DiskOptions {
    DiskOptions {
        compact_free_bytes: 0,
        compact_free_percent: 10,
        ..DiskOptions::default()
    }
}

/// Gets the key of the `number`, spread across the keys of the others.
fn key(number: u64) -> [u8; 8] {
    number.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes()
}

/// Gets the value of the key of the `number`. Each 25th is a large value with blocks of its own.
fn value(number: u64) -> Vec<u8> {
    match number % 25 {
        0 => vec![(number % 251) as u8; 9000],
        _ => vec![(number % 251) as u8; 100],
    }
}

/// Creates a store in a file whose keys were set then mostly deleted, so much of the file is free.
fn fragmented(options: DiskOptions) -> DiskStore {
    let file: StoreFile = StoreFile::Fault(FaultFile::new());
    let store: DiskStore = block_on(DiskStore::create_in_with(file, options)).unwrap();
    for number in 0..KEYS {
        assert_eq!(block_on(store.set(&key(number), &value(number))), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    for number in (0..KEYS).filter(|number| number % 4 != 0) {
        assert_eq!(block_on(store.delete(&key(number))), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    store
}

/// Gets the entries that a fragmented store kept.
fn kept() -> Vec<KeyValue> {
    let mut kept: Vec<KeyValue> = (0..KEYS)
        .filter(|number| number % 4 == 0)
        .map(|number| (key(number).to_vec(), value(number)))
        .collect();
    kept.sort();
    kept
}

/// Gets every entry of the `store`.
fn entries(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Waits until the file of the `store` is under half of the `before` bytes, for a few seconds at most.
fn wait_for_half(store: &DiskStore, before: u64) -> bool {
    let end: Instant = Instant::now() + Duration::from_secs(10);
    while store.stats().file_bytes >= before / 2 {
        if Instant::now() > end {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

#[test]
fn run_compaction_shrinks_a_fragmented_file_then_waits() {
    let store: DiskStore = fragmented(eager());
    let before: DiskStats = store.stats();
    assert!(before.free_bytes * 2 > before.file_bytes, "{before:?}");
    thread::scope(|scope| {
        let task = scope.spawn(|| block_on(store.run_compaction()));
        assert!(
            wait_for_half(&store, before.file_bytes),
            "{:?}",
            store.stats()
        );
        thread::sleep(Duration::from_millis(50));
        let number: u64 = store.latest().number;
        thread::sleep(Duration::from_millis(50));
        assert_eq!(store.latest().number, number, "it waits once nothing moves");
        store.stop_compaction();
        assert_eq!(task.join().unwrap(), Ok(()));
    });
    assert_eq!(entries(&store), kept());
    assert_eq!(block_on(store.verify()), Ok(()));
}

#[test]
fn run_compaction_beside_commits_keeps_every_entry() {
    let store: DiskStore = fragmented(eager());
    let before: DiskStats = store.stats();
    thread::scope(|scope| {
        let task = scope.spawn(|| block_on(store.run_compaction()));
        for number in KEYS..KEYS + 400 {
            assert_eq!(block_on(store.set(&key(number), &value(number))), Ok(()));
        }
        assert!(
            wait_for_half(&store, before.file_bytes),
            "{:?}",
            store.stats()
        );
        store.stop_compaction();
        assert_eq!(task.join().unwrap(), Ok(()));
    });
    let mut expected: Vec<KeyValue> = kept();
    expected.extend((KEYS..KEYS + 400).map(|number| (key(number).to_vec(), value(number))));
    expected.sort();
    assert_eq!(entries(&store), expected);
    assert_eq!(block_on(store.verify()), Ok(()));
}

#[test]
fn run_compaction_leaves_a_file_under_its_thresholds() {
    let store: DiskStore = fragmented(DiskOptions::default());
    let (before, number): (DiskStats, u64) = (store.stats(), store.latest().number);
    thread::scope(|scope| {
        let task = scope.spawn(|| block_on(store.run_compaction()));
        thread::sleep(Duration::from_millis(50));
        store.stop_compaction();
        assert_eq!(task.join().unwrap(), Ok(()));
    });
    assert_eq!(
        (store.stats().file_bytes, store.latest().number),
        (before.file_bytes, number)
    );
}

#[test]
fn run_compaction_after_a_stop_returns_at_once() {
    let store: DiskStore = fragmented(eager());
    let before: DiskStats = store.stats();
    store.stop_compaction();
    store.stop_compaction();
    assert_eq!(block_on(store.run_compaction()), Ok::<(), Error>(()));
    assert_eq!(store.stats().file_bytes, before.file_bytes);
}
