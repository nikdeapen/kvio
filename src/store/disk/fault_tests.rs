use crate::disk::{DiskStore, DiskTransaction, FaultFile, StoreFile};
use crate::store::suite::{WakeFlag, block_on};
use crate::transact::{Durability, Transaction};
use crate::{Direction, Get, KeyValue, Scan, Set, Snapshot, Store};
use std::ops::Bound;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

/// Creates a store in the `file`.
fn create(file: &FaultFile) -> DiskStore {
    block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap()
}

/// Opens the store in the `file`.
fn open(file: &FaultFile) -> DiskStore {
    block_on(DiskStore::open_in(StoreFile::Fault(file.clone()))).unwrap()
}

/// Gets every entry of the `store`.
fn entries(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Makes an entry of the `key` and the `value`.
fn entry(key: &[u8], value: &[u8]) -> KeyValue {
    (key.to_vec(), value.to_vec())
}

/// Begins a transaction in the `store` that sets the `key` to a value.
fn begin_set<'a>(store: &'a DiskStore, key: &[u8]) -> DiskTransaction<'a> {
    let transaction: DiskTransaction<'a> = store.begin();
    assert_eq!(block_on(transaction.set(key, b"1")), Ok(()));
    transaction
}

/// Makes commits in a `store` that failed, and checks that they fail.
fn commit_after_failure(store: &DiskStore) {
    assert_eq!(block_on(store.set(b"c", b"3")), Err(FaultFile::FAILED));
    let deferred: DiskTransaction<'_> = begin_set(store, b"d");
    let commit = deferred.commit_with_durability(Durability::Deferred);
    assert_eq!(block_on(commit), Err(FaultFile::FAILED));
    assert_eq!(block_on(store.begin().commit()), Ok(2));
    assert_eq!(block_on(store.sync()), Err(FaultFile::FAILED));
}

/// Checks that a `store` that failed still reads, and sees the commit whose log write failed.
fn read_after_failure(store: &DiskStore) {
    let expected: Vec<KeyValue> = vec![entry(b"a", b"1"), entry(b"b", b"2")];
    assert_eq!(entries(store), expected);
    assert_eq!(store.sequence(), 2);
    assert_eq!(store.snapshot().sequence(), 2);
    let transaction: DiskTransaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(transaction.get(b"c")), Ok(None));
}

/// Checks that a failed log write fails the `store` in the `file` for good, and it still reads.
///
/// # Note
/// - The write fails the `after` number of ops into the commit that sets `b`.
/// - It gives the entries of the store when it opens again.
fn fail_store(file: &FaultFile, store: DiskStore, after: u64) -> Vec<KeyValue> {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    file.fail_from(file.ops() + after);
    assert_eq!(block_on(store.set(b"b", b"2")), Err(FaultFile::FAILED));
    commit_after_failure(&store);
    file.fail_from(u64::MAX);
    assert_eq!(block_on(store.sync()), Err(FaultFile::FAILED));
    assert_eq!(block_on(store.checkpoint()), Err(FaultFile::FAILED));
    read_after_failure(&store);
    assert_eq!(block_on(store.close()), Err(FaultFile::FAILED));
    entries(&open(file))
}

#[test]
fn failed_store_still_reads() {
    let both: [KeyValue; 2] = [entry(b"a", b"1"), entry(b"b", b"2")];
    let test_cases: &[(&str, u64, &[KeyValue])] =
        &[("failed write", 0, &both[..1]), ("failed sync", 1, &both)];
    for (name, after, reopened) in test_cases {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore = create(&file);
        assert_eq!(fail_store(&file, store, *after), *reopened, "case: {name}");
    }
}

#[test]
fn failed_checkpoint_keeps_the_store() {
    let test_cases: &[(&str, u64)] = &[
        ("image write", 0),
        ("image sync", 1),
        ("header write", 2),
        ("header sync", 3),
    ];
    for (name, after) in test_cases {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore = create(&file);
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        file.fail_from(file.ops() + after);
        assert_eq!(
            block_on(store.checkpoint()),
            Err(FaultFile::FAILED),
            "case: {name}"
        );
        file.fail_from(u64::MAX);
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()), "case: {name}");
        assert_eq!(block_on(store.checkpoint()), Ok(()), "case: {name}");
        assert_eq!(block_on(store.set(b"c", b"3")), Ok(()), "case: {name}");
        drop(store);
        let expected: [KeyValue; 3] = [entry(b"a", b"1"), entry(b"b", b"2"), entry(b"c", b"3")];
        assert_eq!(entries(&open(&file)), expected, "case: {name}");
    }
}

#[test]
fn dropped_commit_still_happens() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    file.stall_writes(true);
    {
        let mut commit = pin!(begin_set(&store, b"a").commit());
        let mut context: Context = Context::from_waker(Waker::noop());
        assert!(commit.as_mut().poll(&mut context).is_pending());
    }
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"1".to_vec())));
    file.stall_writes(false);
    assert_eq!(block_on(store.sync()), Ok(()));
    drop(store);
    assert_eq!(entries(&open(&file)), [entry(b"a", b"1")]);
}

#[test]
fn next_task_takes_over_a_dropped_flush() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    file.stall_writes(true);
    let mut first: Pin<Box<_>> = Box::pin(begin_set(&store, b"a").commit());
    let mut second: Pin<Box<_>> = Box::pin(begin_set(&store, b"b").commit());
    let flag: Arc<WakeFlag> = Arc::new(WakeFlag::default());
    let waker: Waker = Waker::from(flag.clone());
    let mut context: Context = Context::from_waker(&waker);
    assert!(first.as_mut().poll(&mut context).is_pending());
    assert!(second.as_mut().poll(&mut context).is_pending());
    assert!(!flag.is_woken());
    drop(first);
    assert!(flag.is_woken());
    file.stall_writes(false);
    assert_eq!(second.as_mut().poll(&mut context), Poll::Ready(Ok(2)));
    drop(second);
    drop(store);
    assert_eq!(
        entries(&open(&file)),
        [entry(b"a", b"1"), entry(b"b", b"1")]
    );
}
