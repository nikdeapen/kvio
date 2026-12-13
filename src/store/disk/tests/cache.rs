use crate::disk::{
    BlockFile, BlockId, DiskOptions, DiskSnapshot, DiskStore, DiskTransaction, FaultFile,
    LogReader, StoreFile, StoreHeader, Tree,
};
use crate::store::suite::block_on;
use crate::transact::{Durability, Transaction};
use crate::{Direction, Error, Get, Index, KeyValue, Scan, Set, Store};
use std::collections::BTreeMap;
use std::ops::{Bound, Range};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// The keys and values that a store should have.
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The seeds of the crashes of a store. See [FaultFile::crash].
const SEEDS: Range<u64> = 0..12;

/// Makes the key of the `number`.
fn key(number: u64) -> Vec<u8> {
    number.to_be_bytes().to_vec()
}

/// Creates a store with a small cache in the `file`.
fn create(file: &FaultFile) -> DiskStore {
    create_with(file, DiskOptions::SMALL_CACHE)
}

/// Creates a store with the `options` in the `file`.
fn create_with(file: &FaultFile, options: DiskOptions) -> DiskStore {
    block_on(DiskStore::create_in_with(
        StoreFile::Fault(file.clone()),
        options,
    ))
    .unwrap()
}

/// Opens the store in the `file` with a small cache.
fn open(file: &FaultFile) -> DiskStore {
    let opened = DiskStore::open_in_with(StoreFile::Fault(file.clone()), DiskOptions::SMALL_CACHE);
    block_on(opened).unwrap()
}

/// Gets every entry of the `reader`.
fn all_entries(reader: &impl Scan) -> Model {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    let entries = block_on(reader.scan(start, end, Direction::Forward, usize::MAX)).unwrap();
    entries.into_iter().collect()
}

/// Makes the entries of the keys of the `numbers`, each with a value of the `byte`.
fn entries_of(numbers: Range<u64>, byte: u8) -> Model {
    numbers
        .map(|number| (key(number), vec![byte; 100]))
        .collect()
}

/// Sets the entries of the keys of the `numbers` in one commit of the `store`.
///
/// # Note
/// - The commit has the `durability`.
/// - It gives the entries, as [entries_of] makes them with the `byte`.
fn set_keys(store: &DiskStore, numbers: Range<u64>, byte: u8, durability: Durability) -> Model {
    let transaction: DiskTransaction<'_> = store.begin();
    let model: Model = entries_of(numbers, byte);
    for (key, value) in &model {
        assert_eq!(block_on(transaction.set(key, value)), Ok(()));
    }
    assert!(block_on(transaction.commit_with_durability(durability)).is_ok());
    model
}

/// Makes a long key of the `number`, so that an inner page has few children.
fn long_key(number: u64) -> Vec<u8> {
    [vec![7; 190], key(number)].concat()
}

/// Sets the long keys of the `numbers` in one commit of the `store`, each to a value of the `byte`.
///
/// # Note
/// - It gives the entries.
fn set_long_keys(store: &DiskStore, numbers: Range<u64>, byte: u8) -> Model {
    let transaction: DiskTransaction<'_> = store.begin();
    let model: Model = numbers
        .map(|number| (long_key(number), vec![byte; 100]))
        .collect();
    for (key, value) in &model {
        assert_eq!(block_on(transaction.set(key, value)), Ok(()));
    }
    assert!(block_on(transaction.commit()).is_ok());
    model
}

/// Checks that the pages of the `store` in memory count for no more bytes than its cache.
fn assert_within_cache(store: &DiskStore, case: &str) {
    assert_within(store, DiskOptions::SMALL_CACHE, case);
}

/// Checks that the pages of the `store` count for no more bytes than the cache of the `options`.
fn assert_within(store: &DiskStore, options: DiskOptions, case: &str) {
    assert!(store.tree().is_counted(), "{case}");
    assert!(store.tree().is_placed(), "{case}");
    let len: usize = store.tree().memory_len();
    assert!(len <= options.cache_bytes, "{case}, len: {len}");
}

/// Checks that the `snapshot` reads some of the entries of the `model`.
fn check_gets(snapshot: &DiskSnapshot, model: &Model, case: &str) {
    for (key, value) in model.iter().step_by(31) {
        let found: Option<Vec<u8>> = block_on(snapshot.get(key)).unwrap();
        assert_eq!(found.as_ref(), Some(value), "{case}, key: {key:?}");
    }
}

#[test]
fn pages_stay_within_the_cache() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let mut model: Model = Model::default();
    for round in 0..6 {
        let numbers: Range<u64> = round * 200..round * 200 + 400;
        model.extend(set_keys(
            &store,
            numbers,
            round as u8,
            Durability::Immediate,
        ));
        assert_within_cache(&store, &format!("round: {round}, commit"));
        assert_eq!(all_entries(&store), model, "round: {round}");
        assert_within_cache(&store, &format!("round: {round}, scan"));
        check_gets(&store.snapshot(), &model, &format!("round: {round}"));
        assert_within_cache(&store, &format!("round: {round}, gets"));
        if round % 2 == 1 {
            assert_eq!(block_on(store.checkpoint()), Ok(()));
            assert_within_cache(&store, &format!("round: {round}, checkpoint"));
        }
    }
    assert_eq!(block_on(store.close()), Ok(()));
    let store: DiskStore = open(&file);
    assert_eq!(all_entries(&store), model);
    assert_within_cache(&store, "open");
}

#[test]
fn a_transaction_checks_its_reads_without_reading_their_pages() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let model: Model = set_keys(&store, 0..1000, 1, Durability::Immediate);
    let transaction: DiskTransaction<'_> = store.begin();
    let (start, end): (Vec<u8>, Vec<u8>) = (key(0), key(1000));
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) =
        (Bound::Included(&start), Bound::Excluded(&end));
    let scan = transaction.scan(start, end, Direction::Forward, usize::MAX);
    assert_eq!(block_on(scan).map(|entries| entries.len()), Ok(model.len()));
    assert_eq!(block_on(store.set(b"other", b"1")), Ok(()));
    let _: Vec<BlockId> = file.take_reads();
    assert_eq!(block_on(transaction.get(&key(5))), Ok(Some(vec![1; 100])));
    assert_within_cache(&store, "check");
    assert_eq!(block_on(store.set(b"other", b"2")), Ok(()));
    assert_eq!(block_on(transaction.set(b"mine", b"1")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    let reads: usize = file.take_reads().len();
    assert!(reads < 5, "reads: {reads}");
}

#[test]
fn a_scan_drops_the_pages_it_passed_while_it_runs() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let model: Model = set_keys(&store, 0..1000, 1, Durability::Immediate);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    let Err(missing) = Index::get(&*store.tree(), &key(750)) else {
        panic!("the leaf of the key is in memory");
    };
    file.stall_reads_at(Some(missing.block));
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    let mut scan = pin!(store.scan(start, end, Direction::Forward, usize::MAX));
    let mut context: Context = Context::from_waker(Waker::noop());
    assert!(scan.as_mut().poll(&mut context).is_pending());
    assert!(store.tree().is_counted());
    let len: usize = store.tree().memory_len();
    assert!(
        len <= 2 * DiskOptions::SMALL_CACHE.cache_bytes,
        "len: {len}"
    );
    file.stall_reads_at(None);
    let Poll::Ready(entries) = scan.as_mut().poll(&mut context) else {
        panic!("the scan still waits");
    };
    let entries: Result<Vec<KeyValue>, Error> = entries;
    assert_eq!(
        entries.map(|entries| entries.into_iter().collect()),
        Ok(model)
    );
}

#[test]
fn a_failed_early_write_leaves_the_pages_to_the_checkpoint() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    file.fail_from(file.ops());
    let model: Model = set_keys(&store, 0..1000, 1, Durability::Deferred);
    let len: usize = store.tree().memory_len();
    assert!(len > DiskOptions::SMALL_CACHE.cache_bytes, "len: {len}");
    file.fail_from(u64::MAX);
    assert_eq!(all_entries(&store), model);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_within_cache(&store, "checkpoint");
    assert_eq!(block_on(store.close()), Ok(()));
    assert_eq!(all_entries(&open(&file)), model);
}

#[test]
fn a_crash_after_early_writes_opens_a_logged_state() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let first: Model = set_keys(&store, 0..1000, 1, Durability::Immediate);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    let second: Model = set_keys(&store, 0..1000, 2, Durability::Deferred);
    assert_within_cache(&store, "deferred commit");
    assert_eq!(all_entries(&store), second);
    for seed in SEEDS {
        let crashed: FaultFile = FaultFile::over(file.crash(seed));
        let store: DiskStore = open(&crashed);
        let expected: &Model = if store.sequence() == 1 {
            &first
        } else {
            &second
        };
        assert_eq!(all_entries(&store), *expected, "seed: {seed}");
    }
}

#[test]
fn early_writes_keep_the_file_bounded() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let mut lens: Vec<u64> = Vec::default();
    for round in 0..30 {
        set_keys(&store, 0..300, round, Durability::Immediate);
        if round % 3 == 2 {
            assert_eq!(block_on(store.checkpoint()), Ok(()));
        }
        lens.push(block_on(file.blocks()).unwrap());
    }
    let (early, late): (&[u64], &[u64]) = lens.split_at(15);
    assert!(late.iter().max() <= early.iter().max(), "lens: {lens:?}");
    assert_eq!(block_on(store.close()), Ok(()));
    let store: DiskStore = open(&file);
    assert_eq!(all_entries(&store), entries_of(0..300, 29));
}

#[test]
fn a_commit_far_past_the_cache_is_written_early_in_parts() {
    let file: FaultFile = FaultFile::new();
    let options: DiskOptions = DiskOptions {
        cache_bytes: 2 * 1024 * 1024,
        ..DiskOptions::SMALL_CACHE
    };
    let store: DiskStore = create_with(&file, options);
    let model: Model = set_keys(&store, 0..50_000, 1, Durability::Immediate);
    assert_within(&store, options, "commit");
    check_gets(&store.snapshot(), &model, "gets");
}

#[test]
fn large_values_of_a_root_leaf_are_written_early() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let transaction: DiskTransaction<'_> = store.begin();
    let model: Model = (0..10)
        .map(|number| (key(number), vec![number as u8; 3000]))
        .collect();
    for (key, value) in &model {
        assert_eq!(block_on(transaction.set(key, value)), Ok(()));
    }
    assert!(block_on(transaction.commit()).is_ok());
    assert!(store.tree().is_root_leaf());
    assert_eq!(store.tree().bytes_len(), 0);
    assert_within_cache(&store, "commit");
    assert_eq!(all_entries(&store), model);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(block_on(store.close()), Ok(()));
    assert_eq!(all_entries(&open(&file)), model);
}

#[test]
fn an_open_writes_pages_early_off_the_segments_of_a_long_log() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    let mut model: Model = Model::default();
    for round in 0..60 {
        let transaction: DiskTransaction<'_> = store.begin();
        for number in round * 40..(round + 1) * 40 {
            let (key, value): (Vec<u8>, Vec<u8>) = (key(number), vec![round as u8; 900]);
            assert_eq!(block_on(transaction.set(&key, &value)), Ok(()));
            model.insert(key, value);
        }
        assert!(block_on(transaction.commit()).is_ok());
    }
    drop(store);
    let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
    let segments = LogReader::read_segments(&file, header.log, header.salt);
    assert_eq!(block_on(segments).map(|segments| segments.len()), Ok(4));
    let store: DiskStore = open(&file);
    assert_eq!(all_entries(&store), model);
    assert_within_cache(&store, "open");
    assert_eq!(block_on(store.close()), Ok(()));
    assert_eq!(all_entries(&open(&file)), model);
}

#[test]
fn changed_inner_pages_are_written_early() {
    let options: DiskOptions = DiskOptions::SMALL_CACHE;
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create_with(&file, options);
    let mut model: Model = Model::default();
    for round in 0..30 {
        model.extend(set_long_keys(&store, round * 100..(round + 1) * 100, 1));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_within(&store, options, "checkpoint");
    for number in (0..3000).step_by(60) {
        model.extend(set_long_keys(&store, number..number + 1, 2));
        assert_within(&store, options, &format!("number: {number}"));
    }
    assert_eq!(all_entries(&store), model);
    for seed in SEEDS {
        let crashed: FaultFile = FaultFile::over(file.crash(seed));
        assert_eq!(all_entries(&open(&crashed)), model, "seed: {seed}");
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(block_on(store.close()), Ok(()));
    assert_eq!(all_entries(&open(&file)), model);
}

#[test]
fn long_running_snapshot_reclaims_old_values_after_eviction() {
    let options: DiskOptions = DiskOptions::SMALL_CACHE;
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create_with(&file, options);
    let large: Vec<u8> = vec![7; 6_000];
    for number in 0..80u64 {
        assert_eq!(block_on(store.set(&key(number), &large)), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    let snapshot = store.snapshot();
    for number in 0..80u64 {
        assert_eq!(block_on(store.set(&key(number), b"small")), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_within(&store, options, "pinned checkpoint");
    for number in 0..80u64 {
        assert_eq!(
            block_on(snapshot.get(&key(number))),
            Ok(Some(large.clone()))
        );
    }
    let pinned_header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
    let held_while_pinned: usize = block_on(Tree::read_all(
        &file,
        pinned_header.root,
        pinned_header.sequence,
    ))
    .unwrap()
    .held_blocks()
    .len();
    assert!(held_while_pinned >= 160, "held: {held_while_pinned}");
    let blocks_while_pinned: u64 = block_on(file.blocks()).unwrap();
    drop(snapshot);
    // Reload evicted leaves so stale entries queue, then prune and reclaim blocks.
    let _ = all_entries(&store);
    assert_eq!(block_on(store.set(b"trigger", b"1")), Ok(()));
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(block_on(store.close()), Ok(()));
    let after_header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
    let held_after_gc: usize = block_on(Tree::read_all(
        &file,
        after_header.root,
        after_header.sequence,
    ))
    .unwrap()
    .held_blocks()
    .len();
    assert!(
        held_after_gc < 10,
        "before: {held_while_pinned}, after: {held_after_gc}"
    );
    let blocks_after_gc: u64 = block_on(file.blocks()).unwrap();
    assert!(
        blocks_after_gc < blocks_while_pinned,
        "before: {blocks_while_pinned}, after: {blocks_after_gc}"
    );
    let reopened: DiskStore = open(&file);
    assert_eq!(block_on(reopened.get(&key(0))), Ok(Some(b"small".to_vec())));
    assert_eq!(block_on(reopened.get(b"trigger")), Ok(Some(b"1".to_vec())));
}
