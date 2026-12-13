use crate::disk::{
    BlockBuf, BlockChain, BlockFile, BlockId, DiskOptions, DiskStore, DiskTransaction, FaultFile,
    FreeMap, LogSegment, Page, StoreFile, StoreHeader,
};
use crate::store::suite::{Random, block_on};
use crate::transact::Transaction;
use crate::{
    Bounds, CountRange, Delete, DeleteRange, Direction, Error, Get, GetMany, Index, KeyValue, Scan,
    Set, SetStamped, Store,
};
use std::collections::BTreeMap;
use std::ops::{Bound, Range, RangeBounds};
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::thread;

/// The keys and values that a store should have.
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Makes the key of the `number`.
fn key(number: u64) -> Vec<u8> {
    number.to_be_bytes().to_vec()
}

/// Makes the value that the key of the `number` starts with.
fn value(number: u64) -> Vec<u8> {
    vec![number as u8; 100]
}

/// Creates a store in the `file` with the keys of the `numbers`, then closes it.
///
/// # Note
/// - It gives the store's entries.
fn create_closed(file: &FaultFile, numbers: impl Iterator<Item = u64> + Clone) -> Model {
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    let transaction: DiskTransaction = store.begin();
    for number in numbers.clone() {
        assert_eq!(
            block_on(transaction.set(&key(number), &value(number))),
            Ok(())
        );
    }
    assert_eq!(block_on(transaction.commit()), Ok(1));
    assert_eq!(block_on(store.close()), Ok(()));
    numbers.map(|number| (key(number), value(number))).collect()
}

/// Opens the store in the `file`.
fn open(file: &FaultFile) -> DiskStore {
    open_with(file, DiskOptions::default())
}

/// Opens the store in the `file` with the `options`.
fn open_with(file: &FaultFile, options: DiskOptions) -> DiskStore {
    block_on(DiskStore::open_in_with(
        StoreFile::Fault(file.clone()),
        options,
    ))
    .unwrap()
}

/// Checks that the pages of the `store` in memory count for no more bytes than the `options` keep.
fn assert_within_cache(store: &DiskStore, options: DiskOptions, case: &str) {
    assert!(store.tree().is_counted(), "{case}");
    assert!(store.tree().is_placed(), "{case}");
    let len: usize = store.tree().memory_len();
    assert!(len <= options.cache_bytes, "{case}, len: {len}");
}

/// Gets every entry of the `store`.
fn entries(store: &DiskStore) -> Result<Vec<KeyValue>, Error> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX))
}

#[test]
fn open_reads_the_header_the_map_the_root_and_the_log() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, 0..3000);
    let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
    let map: FreeMap = block_on(FreeMap::read(&file, header.map)).unwrap();
    let _: Vec<BlockId> = file.take_reads();
    let store: DiskStore = open(&file);
    let log: Range<u64> = LogSegment::run(header.log.segment);
    let is_known = |block: &BlockId| {
        let index: u64 = block.index();
        index < StoreHeader::END
            || map.parts().blocks().any(|known| known == *block)
            || header.root == *block
            || log.contains(&index)
    };
    let reads: Vec<BlockId> = file.take_reads();
    let unknown: Vec<&BlockId> = reads.iter().filter(|block| !is_known(block)).collect();
    assert_eq!(unknown, Vec::<&BlockId>::default());
    assert!(reads.contains(&header.root));
    assert_eq!(block_on(store.get(&key(1500))), Ok(Some(value(1500))));
}

#[test]
fn a_page_is_read_once() {
    let file: FaultFile = FaultFile::new();
    let model: Model = create_closed(&file, 0..3000);
    let store: DiskStore = open(&file);
    let _: Vec<BlockId> = file.take_reads();
    for (round, reads) in [(0, true), (1, false)] {
        assert_eq!(block_on(store.get(&key(1500))), Ok(Some(value(1500))));
        assert_eq!(!file.take_reads().is_empty(), reads, "round: {round}");
    }
    for (round, reads) in [(0, true), (1, false)] {
        let expected: Vec<KeyValue> = model.clone().into_iter().collect();
        assert_eq!(entries(&store), Ok(expected), "round: {round}");
        assert_eq!(!file.take_reads().is_empty(), reads, "round: {round}");
    }
}

/// Makes a random key, mostly one of the keys below 4000.
fn random_key(random: &mut Random) -> Vec<u8> {
    match random.next_below(20) {
        0 => vec![random.next_below(256) as u8; 1 + random.next_below(9)],
        _ => key(random.next_below(4000) as u64),
    }
}

/// Makes a random value, which is large now and then.
fn random_value(random: &mut Random) -> Vec<u8> {
    let len: usize = match random.next_below(20) {
        0 => 1100 + random.next_below(3000),
        _ => random.next_below(150),
    };
    vec![random.next_below(256) as u8; len]
}

/// Makes a random bound.
fn random_bound(random: &mut Random) -> Bound<Vec<u8>> {
    match random.next_below(5) {
        0 => Bound::Unbounded,
        1 | 2 => Bound::Included(random_key(random)),
        _ => Bound::Excluded(random_key(random)),
    }
}

/// Commits random sets, deletes and deleted ranges to the `store`, and to the `model`.
fn random_commit(random: &mut Random, store: &DiskStore, model: &mut Model) {
    let transaction: DiskTransaction = store.begin();
    for _ in 0..1 + random.next_below(30) {
        let key: Vec<u8> = random_key(random);
        if random.next_below(4) == 0 {
            assert_eq!(block_on(transaction.delete(&key)), Ok(()));
            model.remove(&key);
        } else {
            let value: Vec<u8> = random_value(random);
            assert_eq!(block_on(transaction.set(&key, &value)), Ok(()));
            model.insert(key, value);
        }
    }
    if random.next_below(5) == 0 {
        let start: u64 = random.next_below(4000) as u64;
        let range = (
            Bound::Included(key(start)),
            Bound::Excluded(key(start + 30)),
        );
        let (start, end) = (
            range.0.as_ref().map(Vec::as_slice),
            range.1.as_ref().map(Vec::as_slice),
        );
        assert_eq!(block_on(transaction.delete_range(start, end)), Ok(()));
        model.retain(|key, _| !RangeBounds::contains(&range, key));
    }
    assert!(block_on(transaction.commit()).is_ok());
}

/// Checks random gets and scans of the `reader` against the `model`.
fn check_reads(random: &mut Random, reader: &(impl Get + Scan + CountRange), model: &Model) {
    for _ in 0..30 {
        let key: Vec<u8> = random_key(random);
        assert_eq!(
            block_on(reader.get(&key)),
            Ok(model.get(&key).cloned()),
            "key: {key:?}"
        );
    }
    for _ in 0..10 {
        let (start, end): (Bound<Vec<u8>>, Bound<Vec<u8>>) =
            (random_bound(random), random_bound(random));
        let (start, end) = (
            start.as_ref().map(Vec::as_slice),
            end.as_ref().map(Vec::as_slice),
        );
        if Bounds::is_empty(start, end) {
            continue;
        }
        let direction: Direction = [Direction::Forward, Direction::Reverse][random.next_below(2)];
        let limit: usize = [usize::MAX, 1 + random.next_below(60)][random.next_below(2)];
        let expected = model
            .range::<[u8], _>((start, end))
            .map(|(key, value)| (key.clone(), value.clone()));
        let expected: Vec<KeyValue> = match direction {
            Direction::Forward => expected.take(limit).collect(),
            Direction::Reverse => expected.rev().take(limit).collect(),
        };
        let found = block_on(reader.scan(start, end, direction, limit));
        assert_eq!(
            found,
            Ok(expected),
            "{start:?}..{end:?}, {direction:?}, limit: {limit}"
        );
        let count: u64 = model.range::<[u8], _>((start, end)).count() as u64;
        assert_eq!(
            block_on(reader.count_range(start, end)),
            Ok(count),
            "{start:?}..{end:?}"
        );
    }
}

/// Makes random rounds of reads and commits, each on the store opened again with the `options`.
///
/// # Note
/// - A snapshot from the start of a round reads as of then.
fn random_rounds(options: DiskOptions) {
    let mut random: Random = Random::new(3);
    let file: FaultFile = FaultFile::new();
    let mut model: Model = create_closed(&file, (0..4000).step_by(2));
    for round in 0..8 {
        let store: DiskStore = open_with(&file, options);
        let snapshot = store.snapshot();
        let seen: Model = model.clone();
        check_reads(&mut random, &store, &model);
        for _ in 0..5 {
            random_commit(&mut random, &store, &mut model);
        }
        check_reads(&mut random, &snapshot, &seen);
        check_reads(&mut random, &store, &model);
        assert_within_cache(&store, options, &format!("round: {round}"));
        drop(snapshot);
        assert_eq!(block_on(store.close()), Ok(()), "round: {round}");
    }
    let store: DiskStore = open_with(&file, options);
    assert_eq!(entries(&store), Ok(model.into_iter().collect()));
}

#[test]
fn random_rounds_across_reopens() {
    random_rounds(DiskOptions::default());
}

#[test]
fn random_rounds_with_a_small_cache() {
    random_rounds(DiskOptions::SMALL_CACHE);
}

#[test]
fn threads_read_and_commit_right_after_an_open() {
    threads_read_and_commit(DiskOptions::default());
}

#[test]
fn threads_read_and_commit_with_a_small_cache() {
    threads_read_and_commit(DiskOptions::SMALL_CACHE);
}

/// Makes reads and commits from threads on a store opened with the `options`.
fn threads_read_and_commit(options: DiskOptions) {
    let file: FaultFile = FaultFile::new();
    let mut model: Model = create_closed(&file, 0..4000);
    let store: DiskStore = open_with(&file, options);
    thread::scope(|scope| {
        for thread in 0..4 {
            let store: &DiskStore = &store;
            scope.spawn(move || {
                for index in 0..40 {
                    let number: u64 = thread * 1000 + index * 23;
                    assert_eq!(block_on(store.get(&key(number))), Ok(Some(value(number))));
                    let start: Vec<u8> = key(number);
                    let scan = store.scan(
                        Bound::Included(&start),
                        Bound::Unbounded,
                        Direction::Forward,
                        10,
                    );
                    let expected: Vec<KeyValue> = (number..number + 10)
                        .map(|number| (key(number), value(number)))
                        .collect();
                    assert_eq!(block_on(scan), Ok(expected), "number: {number}");
                    assert_eq!(block_on(store.set(&key(number), b"new")), Ok(()));
                }
            });
        }
    });
    for thread in 0..4 {
        for index in 0..40 {
            model.insert(key(thread * 1000 + index * 23), b"new".to_vec());
        }
    }
    assert_eq!(entries(&store), Ok(model.into_iter().collect()));
}

/// Reads the page that starts at the `block` of the `file`.
fn read_page(file: &FaultFile, block: BlockId) -> (Page, Vec<BlockId>) {
    let (bytes, _): (Vec<u8>, Vec<BlockId>) = block_on(BlockChain::read(file, block)).unwrap();
    Page::decode(&bytes).unwrap()
}

/// Flips a bit of the `block` of the `file`.
fn tear(file: &FaultFile, block: BlockId) {
    let mut buffer: BlockBuf = block_on(file.read(block, BlockBuf::new(1))).unwrap();
    buffer.as_bytes_mut()[100] ^= 1;
    block_on(file.write(block, buffer)).unwrap();
    block_on(file.sync()).unwrap();
}

#[test]
fn a_broken_leaf_fails_only_its_reads() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, 0..3000);
    let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
    let (mut page, mut block): (Page, BlockId) = (read_page(&file, header.root).0, header.root);
    while let Page::Inner(_) = page {
        let children: Vec<BlockId> = read_page(&file, block).1;
        block = children[1];
        page = read_page(&file, block).0;
    }
    let Page::Leaf(leaf) = page else {
        panic!("not a leaf");
    };
    let first: Vec<u8> = leaf.entries()[0].key.clone();
    tear(&file, block);
    let store: DiskStore = open(&file);
    assert_eq!(block_on(store.get(&key(0))), Ok(Some(value(0))));
    assert_eq!(block_on(store.get(&first)).unwrap_err(), Error::Corrupt);
    assert_eq!(entries(&store).unwrap_err(), Error::Corrupt);
    let sequence: u64 = store.sequence();
    assert_eq!(
        block_on(store.set(&first, b"x")).unwrap_err(),
        Error::Corrupt
    );
    assert_eq!(store.sequence(), sequence);
    assert_eq!(block_on(store.set(&key(0), b"x")), Ok(()));
    assert_eq!(store.sequence(), sequence + 1);
}

#[test]
fn a_scan_in_pieces_conflicts_with_commits_to_its_range() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, 0..3000);
    let test_cases: &[(u64, bool)] = &[(10, true), (1500, true), (2990, true), (2995, false)];
    for (number, conflicts) in test_cases {
        let store: DiskStore = open(&file);
        let transaction: DiskTransaction = store.begin();
        let (start, end): (Vec<u8>, Vec<u8>) = (key(10), key(2990));
        let range = (
            Bound::Included(start.as_slice()),
            Bound::Included(end.as_slice()),
        );
        let found = block_on(transaction.scan(range.0, range.1, Direction::Forward, usize::MAX));
        assert_eq!(found.map(|found| found.len()), Ok(2981), "number: {number}");
        assert_eq!(block_on(store.set(&key(*number), b"new")), Ok(()));
        assert_eq!(block_on(transaction.set(b"other", b"1")), Ok(()));
        let committed: Result<u64, Error> = block_on(transaction.commit());
        assert_eq!(
            committed == Err(Error::Conflict),
            *conflicts,
            "number: {number}"
        );
        drop(store);
    }
}

/// Starts the `read`, which waits at the leaf of the key of the `number`, then makes the `commit`.
///
/// # Note
/// - It gives what the read gives once it goes on, after the commit.
fn read_around_commit<T>(
    file: &FaultFile,
    store: &DiskStore,
    number: u64,
    read: impl Future<Output = T>,
    commit: impl FnOnce(),
) -> T {
    let Err(missing) = Index::get(&*store.tree(), &key(number)) else {
        panic!("the leaf of the key is in memory");
    };
    file.stall_reads_at(Some(missing.block));
    let mut context: Context = Context::from_waker(Waker::noop());
    let mut read = pin!(read);
    assert!(read.as_mut().poll(&mut context).is_pending());
    file.stall_reads_at(None);
    commit();
    let Poll::Ready(found) = read.as_mut().poll(&mut context) else {
        panic!("the read still waits");
    };
    found
}

/// Sets the key of the `number` in the `store` to the `value`. No value deletes the key.
fn write(store: &DiskStore, number: u64, value: Option<&[u8]>) {
    let written: Result<(), Error> = match value {
        Some(value) => block_on(store.set(&key(number), value)),
        None => block_on(store.delete(&key(number))),
    };
    assert_eq!(written, Ok(()));
}

#[test]
fn a_scan_in_pieces_reads_its_range_as_it_was_at_its_start() {
    let (forward, reverse): (Direction, Direction) = (Direction::Forward, Direction::Reverse);
    let test_cases: &[(Direction, u64, Option<&[u8]>)] = &[
        (forward, 20, Some(b"new")),
        (forward, 20, None),
        (forward, 21, Some(b"new")),
        (forward, 3000, Some(b"new")),
        (forward, 5980, Some(b"new")),
        (forward, 5981, Some(b"new")),
        (reverse, 5980, Some(b"new")),
        (reverse, 5980, None),
        (reverse, 3000, None),
        (reverse, 21, Some(b"new")),
    ];
    for (direction, number, value) in test_cases {
        let case: String = format!("direction: {direction:?}, number: {number}, value: {value:?}");
        let file: FaultFile = FaultFile::new();
        let model: Model = create_closed(&file, (0..3000).map(|number| number * 2));
        let store: DiskStore = open(&file);
        let scan = store.scan(Bound::Unbounded, Bound::Unbounded, *direction, usize::MAX);
        let commit = || write(&store, *number, *value);
        let found: Result<Vec<KeyValue>, Error> =
            read_around_commit(&file, &store, 3000, scan, commit);
        let mut expected: Vec<KeyValue> = model.into_iter().collect();
        if *direction == Direction::Reverse {
            expected.reverse();
        }
        assert_eq!(found, Ok(expected), "{case}");
        let written: Option<Vec<u8>> = value.map(<[u8]>::to_vec);
        assert_eq!(block_on(store.get(&key(*number))), Ok(written), "{case}");
        assert!(!store.tree().is_pinned(), "{case}");
    }
}

#[test]
fn a_transaction_conflicts_after_a_scan_in_pieces_whose_range_changed() {
    let test_cases: &[(u64, bool)] = &[
        (4, false),
        (20, true),
        (21, true),
        (3000, true),
        (5970, true),
        (5990, false),
    ];
    for (number, conflicts) in test_cases {
        let file: FaultFile = FaultFile::new();
        let _: Model = create_closed(&file, (0..3000).map(|number| number * 2));
        let store: DiskStore = open(&file);
        let transaction: DiskTransaction = store.begin();
        let (start, end): (Vec<u8>, Vec<u8>) = (key(10), key(5980));
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) =
            (Bound::Included(&start), Bound::Included(&end));
        let scan = transaction.scan(start, end, Direction::Forward, usize::MAX);
        let commit = || write(&store, *number, Some(b"new"));
        let found: Result<Vec<KeyValue>, Error> =
            read_around_commit(&file, &store, 3000, scan, commit);
        assert_eq!(found.map(|found| found.len()), Ok(2986), "number: {number}");
        let read: Result<Option<Vec<u8>>, Error> = block_on(transaction.get(b"other"));
        assert_eq!(read == Err(Error::Conflict), *conflicts, "number: {number}");
        assert_eq!(block_on(transaction.set(b"other", b"1")), Ok(()));
        let committed: Result<u64, Error> = block_on(transaction.commit());
        assert_eq!(
            committed == Err(Error::Conflict),
            *conflicts,
            "number: {number}"
        );
    }
}

#[test]
fn a_scan_in_pieces_reads_on_as_of_a_later_read_of_its_transaction() {
    let file: FaultFile = FaultFile::new();
    let mut model: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    let scan = transaction.scan(start, end, Direction::Forward, usize::MAX);
    let commit = || {
        write(&store, 5980, Some(b"new"));
        assert_eq!(block_on(transaction.get(&key(0))), Ok(Some(value(0))));
    };
    let found: Result<Vec<KeyValue>, Error> = read_around_commit(&file, &store, 3000, scan, commit);
    model.insert(key(5980), b"new".to_vec());
    assert_eq!(found, Ok(model.into_iter().collect()));
    assert_eq!(block_on(transaction.set(b"other", b"1")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    assert!(!store.tree().is_pinned());
}

#[test]
fn a_get_of_many_keys_in_pieces_reads_them_as_they_were_at_its_start() {
    let test_cases: &[(u64, Option<&[u8]>)] = &[
        (20, Some(b"new")),
        (20, None),
        (21, Some(b"new")),
        (3000, Some(b"new")),
        (5980, Some(b"new")),
        (5980, None),
    ];
    for (number, value) in test_cases {
        let case: String = format!("number: {number}, value: {value:?}");
        let file: FaultFile = FaultFile::new();
        let model: Model = create_closed(&file, (0..3000).map(|number| number * 2));
        let store: DiskStore = open(&file);
        let keys: [Vec<u8>; 4] = [key(20), key(21), key(3000), key(5980)];
        let expected: Vec<Option<Vec<u8>>> =
            keys.iter().map(|key| model.get(key).cloned()).collect();
        let keys: [&[u8]; 4] = keys.each_ref().map(Vec::as_slice);
        let commit = || write(&store, *number, *value);
        let found: Result<Vec<Option<Vec<u8>>>, Error> =
            read_around_commit(&file, &store, 3000, store.get_many(&keys), commit);
        assert_eq!(found, Ok(expected), "{case}");
        let written: Option<Vec<u8>> = value.map(<[u8]>::to_vec);
        assert_eq!(block_on(store.get(&key(*number))), Ok(written), "{case}");
        assert!(!store.tree().is_pinned(), "{case}");
    }
}

#[test]
fn a_transaction_conflicts_after_a_get_of_many_keys_in_pieces_that_changed() {
    let test_cases: &[(u64, bool)] = &[
        (4, false),
        (20, true),
        (21, true),
        (3000, true),
        (5980, true),
        (5990, false),
    ];
    for (number, conflicts) in test_cases {
        let file: FaultFile = FaultFile::new();
        let _: Model = create_closed(&file, (0..3000).map(|number| number * 2));
        let store: DiskStore = open(&file);
        let transaction: DiskTransaction = store.begin();
        let keys: [Vec<u8>; 4] = [key(20), key(21), key(3000), key(5980)];
        let keys: [&[u8]; 4] = keys.each_ref().map(Vec::as_slice);
        let commit = || write(&store, *number, Some(b"new"));
        let found: Result<Vec<Option<Vec<u8>>>, Error> =
            read_around_commit(&file, &store, 3000, transaction.get_many(&keys), commit);
        assert_eq!(found.map(|found| found.len()), Ok(4), "number: {number}");
        let read: Result<Option<Vec<u8>>, Error> = block_on(transaction.get(b"other"));
        assert_eq!(read == Err(Error::Conflict), *conflicts, "number: {number}");
        assert_eq!(block_on(transaction.set(b"other", b"1")), Ok(()));
        let committed: Result<u64, Error> = block_on(transaction.commit());
        assert_eq!(
            committed == Err(Error::Conflict),
            *conflicts,
            "number: {number}"
        );
    }
}

#[test]
fn a_get_of_many_keys_in_pieces_reads_on_as_of_a_later_read_of_its_transaction() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let keys: [Vec<u8>; 3] = [key(20), key(3000), key(5980)];
    let keys: [&[u8]; 3] = keys.each_ref().map(Vec::as_slice);
    let commit = || {
        write(&store, 5980, Some(b"new"));
        assert_eq!(block_on(transaction.get(&key(0))), Ok(Some(value(0))));
    };
    let found: Result<Vec<Option<Vec<u8>>>, Error> =
        read_around_commit(&file, &store, 3000, transaction.get_many(&keys), commit);
    let expected: [Vec<u8>; 3] = [value(20), value(3000), b"new".to_vec()];
    assert_eq!(found, Ok(expected.map(Some).to_vec()));
    assert_eq!(block_on(transaction.set(b"other", b"1")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    assert!(!store.tree().is_pinned());
}

/// Swaps the values of two keys of the `numbers` in the `store`, in one commit, `count` times.
fn swap_values(store: &DiskStore, numbers: Range<u64>, count: usize) {
    let mut random: Random = Random::new(3);
    let mut values: Vec<Vec<u8>> = numbers.clone().map(value).collect();
    for _ in 0..count {
        let (first, second): (usize, usize) = (
            random.next_below(values.len()),
            random.next_below(values.len()),
        );
        values.swap(first, second);
        let transaction: DiskTransaction = store.begin();
        for index in [first, second] {
            let key: Vec<u8> = key(numbers.start + index as u64);
            assert_eq!(block_on(transaction.set(&key, &values[index])), Ok(()));
        }
        assert!(block_on(transaction.commit()).is_ok());
    }
}

/// Gets the values of the `store` in their own order, whichever keys they're of.
fn sorted_values(store: &DiskStore) -> Result<Vec<Vec<u8>>, Error> {
    let found: Vec<KeyValue> = entries(store)?;
    let mut values: Vec<Vec<u8>> = found.into_iter().map(|(_, value)| value).collect();
    values.sort();
    Ok(values)
}

#[test]
fn scans_in_pieces_read_one_version_while_a_thread_commits() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, 0..2000);
    let store: DiskStore = open_with(&file, DiskOptions::SMALL_CACHE);
    let expected: Result<Vec<Vec<u8>>, Error> = sorted_values(&store);
    thread::scope(|scope| {
        scope.spawn(|| swap_values(&store, 0..2000, 1000));
        for _ in 0..2 {
            scope.spawn(|| {
                for scan in 0..30 {
                    assert!(sorted_values(&store) == expected, "scan: {scan}");
                }
            });
        }
    });
}

#[test]
fn a_stamped_key_reads_its_leaf() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, 0..3000);
    let store: DiskStore = open(&file);
    let sequence: u64 = block_on(store.set_stamped(&key(1500), b"", b"stamped")).unwrap();
    let stamped: Vec<u8> = [key(1500), key(sequence)].concat();
    assert_eq!(block_on(store.get(&stamped)), Ok(Some(b"stamped".to_vec())));
    let (low, high): (Vec<u8>, Vec<u8>) = (key(1500), key(1501));
    let after = (
        Bound::Excluded(low.as_slice()),
        Bound::Excluded(high.as_slice()),
    );
    assert_eq!(block_on(store.count_range(after.0, after.1)), Ok(1));
}

#[test]
fn a_scan_in_pieces_restarts_when_transaction_writes_change() {
    let file: FaultFile = FaultFile::new();
    let mut model: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    let scan = transaction.scan(start, end, Direction::Forward, usize::MAX);
    let write_both = || {
        assert_eq!(block_on(transaction.set(&key(0), b"new")), Ok(()));
        assert_eq!(block_on(transaction.set(&key(5980), b"new")), Ok(()));
    };
    let found: Result<Vec<KeyValue>, Error> =
        read_around_commit(&file, &store, 3000, scan, write_both);
    model.insert(key(0), b"new".to_vec());
    model.insert(key(5980), b"new".to_vec());
    assert_eq!(found, Ok(model.into_iter().collect()));
    assert!(!store.tree().is_pinned());
}

#[test]
fn a_scan_in_pieces_restarts_after_delete_range_or_rollback() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    let count = transaction.count_range(start, end);
    let delete_all = || {
        assert_eq!(block_on(transaction.delete_range(start, end)), Ok(()));
    };
    let found: Result<u64, Error> = read_around_commit(&file, &store, 3000, count, delete_all);
    assert_eq!(found, Ok(0));

    let file: FaultFile = FaultFile::new();
    let model: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let savepoint = block_on(transaction.savepoint()).unwrap();
    assert_eq!(block_on(transaction.set(&key(0), b"temp")), Ok(()));
    assert_eq!(block_on(transaction.set(&key(5980), b"temp")), Ok(()));
    let scan = transaction.scan(start, end, Direction::Forward, usize::MAX);
    let rollback = || {
        assert_eq!(block_on(transaction.rollback_to(savepoint)), Ok(()));
    };
    let found: Result<Vec<KeyValue>, Error> =
        read_around_commit(&file, &store, 3000, scan, rollback);
    assert_eq!(found, Ok(model.into_iter().collect()));
    assert!(!store.tree().is_pinned());
}

#[test]
fn a_get_many_in_pieces_restarts_when_transaction_writes_change() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let (first, second): (Vec<u8>, Vec<u8>) = (key(0), key(3000));
    let keys: [&[u8]; 2] = [&first, &second];
    let read = transaction.get_many(&keys);
    let write_both = || {
        assert_eq!(block_on(transaction.set(&first, b"new")), Ok(()));
        assert_eq!(block_on(transaction.set(&second, b"new")), Ok(()));
    };
    let found: Result<Vec<Option<Vec<u8>>>, Error> =
        read_around_commit(&file, &store, 3000, read, write_both);
    assert_eq!(
        found,
        Ok(vec![Some(b"new".to_vec()), Some(b"new".to_vec())])
    );
    assert!(!store.tree().is_pinned());
}

#[test]
fn a_scan_in_pieces_fails_after_a_concurrent_conflict_in_the_same_transaction() {
    let file: FaultFile = FaultFile::new();
    let _: Model = create_closed(&file, (0..3000).map(|number| number * 2));
    let store: DiskStore = open(&file);
    let transaction: DiskTransaction = store.begin();
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    let scan = transaction.scan(start, end, Direction::Forward, usize::MAX);
    let conflict = || {
        write(&store, 0, Some(b"ext"));
        assert_eq!(block_on(transaction.get(&key(2))), Err(Error::Conflict));
    };
    let found: Result<Vec<KeyValue>, Error> =
        read_around_commit(&file, &store, 3000, scan, conflict);
    assert_eq!(found, Err(Error::Conflict));
    assert!(!store.tree().is_pinned());
}
