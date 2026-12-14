use crate::disk::{BlockId, DiskSnapshot, DiskStore, FaultFile, StoreFile, ValueRun};
use crate::store::suite::block_on;
use crate::{Direction, Error, Get, GetMany, Index, IndexValue, KeyValue, Scan, Set, Store};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// The keys and values that a store should have.
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The length of each large value.
const LARGE: usize = 3000;

/// Makes the key of the `number`.
fn key(number: u64) -> Vec<u8> {
    number.to_be_bytes().to_vec()
}

/// Makes a large value of the `byte`.
fn large(byte: u8) -> Vec<u8> {
    vec![byte; LARGE]
}

/// Creates a store in the `file`.
fn create(file: &FaultFile) -> DiskStore {
    block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap()
}

/// Gets the entries between the `start` and the `end` of the `reader`.
fn entries(reader: &impl Scan, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Vec<KeyValue> {
    block_on(reader.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Gets every entry of the `store`.
fn all_entries(store: &DiskStore) -> Model {
    entries(store, Bound::Unbounded, Bound::Unbounded)
        .into_iter()
        .collect()
}

#[test]
fn no_large_value_stays_in_memory_after_a_checkpoint() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let model: Model = (0..40)
        .map(|number| match number % 2 {
            0 => (key(number), large(number as u8)),
            _ => (key(number), vec![number as u8; 10]),
        })
        .collect();
    for (key, value) in &model {
        assert_eq!(block_on(store.set(key, value)), Ok(()));
    }
    let small: usize = 20 * 10;
    assert_eq!(store.tree().bytes_len(), small + 20 * LARGE);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(store.tree().bytes_len(), small);
    assert_eq!(all_entries(&store), model);
    assert_eq!(store.tree().bytes_len(), small);
    assert_eq!(block_on(store.close()), Ok(()));
    let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap();
    assert_eq!(all_entries(&store), model);
    assert_eq!(store.tree().bytes_len(), small);
}

/// Creates a store in the `file` whose key `a` has a large value, which a checkpoint wrote.
fn create_with_a(file: &FaultFile) -> DiskStore {
    let store: DiskStore = create(file);
    assert_eq!(block_on(store.set(b"a", &large(1))), Ok(()));
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    store
}

/// Writes over the value of `a` in the `store`, then over the blocks of its old run.
///
/// # Note
/// - Without a pin of the old value, its run is freed by the first checkpoint.
/// - The large values of the second checkpoint then take the freed blocks.
fn write_over_a(store: &DiskStore) {
    assert_eq!(block_on(store.set(b"a", &large(2))), Ok(()));
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    for number in 0..4 {
        assert_eq!(block_on(store.set(&key(number), &large(3))), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
}

#[test]
fn a_snapshot_reads_an_old_large_value_after_its_overwritten() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create_with_a(&file);
    let snapshot: DiskSnapshot = store.snapshot();
    write_over_a(&store);
    let a: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Included(b"a"), Bound::Included(b"a"));
    assert_eq!(block_on(snapshot.get(b"a")), Ok(Some(large(1))));
    assert_eq!(entries(&snapshot, a.0, a.1), [(b"a".to_vec(), large(1))]);
    assert_eq!(block_on(store.get(b"a")), Ok(Some(large(2))));
    assert_eq!(store.tree().bytes_len(), 0);
}

/// Makes the `read` of the value of `a` wait at its run, while [write_over_a] runs.
///
/// # Note
/// - It gives what the read gives once it goes on.
fn read_while_written_over<T>(
    file: &FaultFile,
    store: &DiskStore,
    read: impl Future<Output = T>,
) -> T {
    let run: Option<ValueRun> = match Index::get(&*store.tree(), b"a") {
        Ok(Some(entry)) => match entry.value {
            IndexValue::Stored(run) => Some(run),
            IndexValue::Bytes(_) => None,
        },
        _ => None,
    };
    let first: BlockId = run.expect("a stored value").blocks()[0];
    file.stall_reads_at(Some(first));
    let mut context: Context = Context::from_waker(Waker::noop());
    let mut read = pin!(read);
    assert!(read.as_mut().poll(&mut context).is_pending());
    write_over_a(store);
    file.stall_reads_at(None);
    let Poll::Ready(found) = read.as_mut().poll(&mut context) else {
        panic!("the read still waits");
    };
    found
}

/// Makes the `read` wait at the leaf of the key of the `number`, then go on after [write_over_a].
///
/// # Note
/// - It gives what the read gives.
fn read_around_write_over<T>(
    file: &FaultFile,
    store: &DiskStore,
    number: u64,
    read: impl Future<Output = T>,
) -> T {
    let Err(missing) = Index::get(&*store.tree(), &key(number)) else {
        panic!("the leaf of the key is in memory");
    };
    file.stall_reads_at(Some(missing.block));
    let mut context: Context = Context::from_waker(Waker::noop());
    let mut read = pin!(read);
    assert!(read.as_mut().poll(&mut context).is_pending());
    file.stall_reads_at(None);
    write_over_a(store);
    let Poll::Ready(found) = read.as_mut().poll(&mut context) else {
        panic!("the read still waits");
    };
    found
}

#[test]
fn reads_in_pieces_read_an_old_large_value_after_its_overwritten() {
    let test_cases: &[&str] = &["scan", "get many"];
    for name in test_cases {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore = create_with_a(&file);
        for number in 0..1000 {
            assert_eq!(block_on(store.set(&key(number), &[7; 100])), Ok(()));
        }
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore =
            block_on(DiskStore::open_in(StoreFile::Fault(file.clone()))).unwrap();
        let keys: [Vec<u8>; 3] = [key(0), key(500), b"a".to_vec()];
        let all: Bound<&[u8]> = Bound::Unbounded;
        let found: Result<Vec<Vec<u8>>, Error> = match *name {
            "scan" => {
                let scan = store.scan(all, all, Direction::Forward, usize::MAX);
                let found = read_around_write_over(&file, &store, 500, scan)
                    .map(|found| found.into_iter().filter(|(key, _)| keys.contains(key)));
                found.map(|found| found.map(|(_, value)| value).collect())
            }
            _ => {
                let keys: [&[u8]; 3] = keys.each_ref().map(Vec::as_slice);
                read_around_write_over(&file, &store, 500, store.get_many(&keys))
                    .map(|found| found.into_iter().flatten().collect())
            }
        };
        let expected: Vec<Vec<u8>> = vec![vec![7; 100], vec![7; 100], large(1)];
        assert!(found == Ok(expected), "read: {name}");
        assert!(!store.tree().is_pinned(), "read: {name}");
    }
}

#[test]
fn reads_keep_their_values_in_the_file_until_they_read_them() {
    let test_cases: &[&str] = &["get", "get many", "scan", "snapshot get"];
    for name in test_cases {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore = create_with_a(&file);
        let a: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Included(b"a"), Bound::Included(b"a"));
        let found: Result<Vec<u8>, Error> = match *name {
            "get" => read_while_written_over(&file, &store, store.get(b"a"))
                .map(Option::unwrap_or_default),
            "get many" => read_while_written_over(&file, &store, store.get_many(&[b"a"]))
                .map(|values| values.into_iter().flatten().flatten().collect()),
            "scan" => {
                let scan = store.scan(a.0, a.1, Direction::Forward, 10);
                read_while_written_over(&file, &store, scan)
                    .map(|entries| entries.into_iter().flat_map(|(_, value)| value).collect())
            }
            _ => {
                let snapshot: DiskSnapshot = store.snapshot();
                read_while_written_over(&file, &store, snapshot.get(b"a"))
                    .map(Option::unwrap_or_default)
            }
        };
        assert_eq!(found, Ok(large(1)), "read: {name}");
        assert!(!store.tree().is_pinned(), "read: {name}");
    }
}

/// Creates stores with and without compressed values, sets the same large values, and closes them.
///
/// # Note
/// - It gives the files, and the values that each store has.
#[cfg(feature = "lz4")]
fn compressed_and_plain() -> (FaultFile, FaultFile, Model) {
    use crate::disk::DiskOptions;

    let model: Model = (0..30u64)
        .map(|number| {
            let value = (0..20_000).map(|index| (index % 11) as u8 ^ number as u8);
            (key(number), value.collect())
        })
        .collect();
    let (compressed, plain): (FaultFile, FaultFile) = (FaultFile::new(), FaultFile::new());
    for (file, compress_values) in [(&compressed, true), (&plain, false)] {
        let options: DiskOptions = DiskOptions {
            compress_values,
            ..DiskOptions::default()
        };
        let store = DiskStore::create_in_with(StoreFile::Fault(file.clone()), options);
        let store: DiskStore = block_on(store).unwrap();
        for (key, value) in &model {
            assert_eq!(block_on(store.set(key, value)), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(block_on(store.compact()), Ok(()));
        assert_eq!(block_on(store.verify()), Ok(()));
        assert_eq!(all_entries(&store), model);
        assert_eq!(block_on(store.close()), Ok(()));
    }
    (compressed, plain, model)
}

#[cfg(feature = "lz4")]
#[test]
fn compressed_values_take_fewer_blocks_and_read_back() {
    use crate::disk::BlockFile;

    let (compressed, plain, model): (FaultFile, FaultFile, Model) = compressed_and_plain();
    let compressed_blocks: u64 = block_on(compressed.blocks()).unwrap();
    let plain_blocks: u64 = block_on(plain.blocks()).unwrap();
    // Each value takes 5 blocks plain. Compressed, it fits in 1 or 2.
    let saved: u64 = model.len() as u64 * 3;
    assert!(
        compressed_blocks + saved <= plain_blocks,
        "{compressed_blocks} {plain_blocks}"
    );
    let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(compressed))).unwrap();
    assert_eq!(all_entries(&store), model);
    assert_eq!(block_on(store.verify()), Ok(()));
}
