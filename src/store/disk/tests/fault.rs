use crate::disk::{
    BlockFile, DiskOptions, DiskStore, DiskTransaction, FaultFile, StoreFile, StoreHeader,
};
use crate::store::suite::{WakeFlag, block_on};
use crate::transact::{Durability, Transaction};
use crate::{Direction, Error, Get, Index, KeyValue, Scan, Set, Snapshot, Store};
use std::io::ErrorKind;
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
        ("page write", 0),
        ("page sync", 1),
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
fn failed_checkpoints_free_their_blocks() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let mut lens: Vec<u64> = Vec::default();
    for round in 0..20u8 {
        assert_eq!(block_on(store.set(&[round], &[round; 3000])), Ok(()));
        file.fail_from(file.ops() + 2);
        assert_eq!(block_on(store.checkpoint()), Err(FaultFile::FAILED));
        file.fail_from(u64::MAX);
        assert_eq!(block_on(store.set(&[round], b"1")), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        lens.push(block_on(file.blocks()).unwrap());
    }
    assert!(
        lens[10..].iter().all(|len| *len <= lens[9]),
        "lens: {lens:?}"
    );
}

/// Polls the `future` once, and checks that it's pending.
fn poll_pending<F: Future>(future: Pin<&mut F>) {
    let mut context: Context = Context::from_waker(Waker::noop());
    assert!(future.poll(&mut context).is_pending());
}

#[test]
fn dropped_checkpoint_keeps_the_store() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    file.stall_writes(true);
    poll_pending(pin!(store.checkpoint()));
    file.stall_writes(false);
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    drop(store);
    assert_eq!(
        entries(&open(&file)),
        [entry(b"a", b"1"), entry(b"b", b"2")]
    );
}

/// Checks that a commit made while a checkpoint writes is in the next checkpoint.
///
/// # Note
/// - The checkpoint makes its image, then waits for the flush of a commit that stalls.
/// - A commit is made while it waits. Then the stalled one is dropped, and the checkpoint goes on.
#[test]
fn commits_go_on_during_a_checkpoint() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    file.stall_writes(true);
    let mut stalled: Pin<Box<_>> = Box::pin(begin_set(&store, b"a").commit());
    poll_pending(stalled.as_mut());
    {
        let mut checkpoint = pin!(store.checkpoint());
        poll_pending(checkpoint.as_mut());
        let deferred = begin_set(&store, b"b").commit_with_durability(Durability::Deferred);
        assert_eq!(block_on(deferred), Ok(2));
        drop(stalled);
        file.stall_writes(false);
        assert_eq!(block_on(checkpoint), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    let ops: u64 = file.ops();
    drop(store);
    assert_eq!(file.ops(), ops, "the drop writes nothing");
    let store: DiskStore = open(&file);
    assert_eq!(store.sequence(), 2);
    assert_eq!(entries(&store), [entry(b"a", b"1"), entry(b"b", b"1")]);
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

#[test]
fn late_writes_of_a_dropped_flush_keep_the_next_flush() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    file.finish_dropped_writes(true);
    file.stall_writes(true);
    poll_pending(pin!(begin_set(&store, b"a").commit()));
    file.stall_writes(false);
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    drop(store);
    let crashed: FaultFile = FaultFile::over(file.crash(0));
    assert_eq!(
        entries(&open(&crashed)),
        [entry(b"a", b"1"), entry(b"b", b"2")]
    );
}

/// Starts a checkpoint of the `store` in the `file` whose header's write never finishes.
///
/// # Note
/// - The checkpoint is dropped. Its header's write still happens, right before the next sync.
fn drop_checkpoint_at_its_header(file: &FaultFile, store: &DiskStore) {
    let latest: StoreHeader = store.latest();
    let next: StoreHeader = StoreHeader {
        number: latest.number + 1,
        ..latest
    };
    file.finish_dropped_writes(true);
    file.stall_writes_at(Some(next.place()));
    poll_pending(pin!(store.checkpoint()));
    file.stall_writes_at(None);
}

/// Reads the header of the `file` as a crash now would leave it.
fn durable_header(file: &FaultFile) -> StoreHeader {
    block_on(StoreHeader::read(&file.crash(0))).unwrap()
}

#[test]
fn late_header_of_a_dropped_checkpoint_keeps_the_next_checkpoint() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    drop_checkpoint_at_its_header(&file, &store);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(durable_header(&file), store.latest());
    assert_eq!(store.latest().number, 1 + StoreHeader::PLACES);
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    drop(store);
    let crashed: FaultFile = FaultFile::over(file.crash(0));
    assert_eq!(
        entries(&open(&crashed)),
        [entry(b"a", b"1"), entry(b"b", b"2")]
    );
}

#[test]
fn multiple_dropped_checkpoints_never_overwrite_durable_slot() {
    use crate::disk::BlockBuf;

    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let initial: StoreHeader = store.latest();
    let before_slot: BlockBuf =
        block_on(file.crash(0).read(initial.place(), BlockBuf::new(1))).unwrap();
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    drop_checkpoint_at_its_header(&file, &store);
    drop_checkpoint_at_its_header(&file, &store);
    let after_slot: BlockBuf =
        block_on(file.crash(0).read(initial.place(), BlockBuf::new(1))).unwrap();
    assert_eq!(after_slot.as_bytes(), before_slot.as_bytes());
    assert_eq!(durable_header(&file).number, 1);
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(store.latest().number, 1 + 2 * StoreHeader::PLACES);
    assert_eq!(durable_header(&file), store.latest());
    drop(store);
    let crashed: FaultFile = FaultFile::over(file.crash(0));
    assert_eq!(entries(&open(&crashed)), [entry(b"a", b"1")]);
}

#[test]
fn late_header_of_a_dropped_checkpoint_keeps_the_close() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let salt: u64 = store.latest().salt;
    drop_checkpoint_at_its_header(&file, &store);
    assert_eq!(block_on(store.close()), Ok(()));
    let header: StoreHeader = durable_header(&file);
    assert_ne!(header.salt, salt);
    assert_eq!(header.number, 1 + StoreHeader::PLACES);
    let crashed: FaultFile = FaultFile::over(file.crash(0));
    assert_eq!(entries(&open(&crashed)), [entry(b"a", b"1")]);
}

#[test]
fn checkpoint_on_a_failed_store_retires_no_blocks() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    file.fail_from(file.ops());
    assert_eq!(block_on(store.set(b"b", b"2")), Err(FaultFile::FAILED));
    file.fail_from(u64::MAX);
    let held: usize = store.tree().held_blocks().len();
    for _ in 0..5 {
        assert_eq!(block_on(store.checkpoint()), Err(FaultFile::FAILED));
    }
    assert_eq!(store.tree().held_blocks().len(), held);
}

#[test]
fn cancelled_reads_and_scans_release_holds_and_pins() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in_with(
        StoreFile::Fault(file.clone()),
        DiskOptions::SMALL_CACHE,
    ))
    .unwrap();
    for i in 0..400u32 {
        assert_eq!(block_on(store.set(&i.to_be_bytes(), &[1; 100])), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    let target: [u8; 4] = 0u32.to_be_bytes();
    let Err(missing) = Index::get(&*store.tree(), &target) else {
        panic!("expected evicted leaf");
    };
    file.stall_reads_at(Some(missing.block));
    poll_pending(pin!(store.get(&target)));
    poll_pending(pin!(store.scan(
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
        usize::MAX
    )));
    let transaction: DiskTransaction<'_> = store.begin();
    poll_pending(pin!(transaction.scan(
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
        usize::MAX
    )));
    drop(transaction);
    file.stall_reads_at(None);
    assert!(!store.tree().is_pinned());
    assert_eq!(block_on(store.get(&target)), Ok(Some(vec![1; 100])));
    assert_eq!(block_on(store.set(b"after", b"cancel")), Ok(()));
    assert_eq!(block_on(store.checkpoint()), Ok(()));
}

#[test]
fn read_error_fails_only_the_read() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in_with(
        StoreFile::Fault(file.clone()),
        DiskOptions::SMALL_CACHE,
    ))
    .unwrap();
    for i in 0..400u32 {
        assert_eq!(block_on(store.set(&i.to_be_bytes(), &[2; 100])), Ok(()));
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    let target: [u8; 4] = 0u32.to_be_bytes();
    assert!(Index::get(&*store.tree(), &target).is_err());
    let io_error: Error = Error::Io {
        kind: ErrorKind::PermissionDenied,
        os_code: None,
    };
    file.fail_reads(Some(io_error));
    assert_eq!(block_on(store.get(&target)), Err(io_error));
    file.fail_reads(None);
    assert_eq!(block_on(store.get(&target)), Ok(Some(vec![2; 100])));
    assert_eq!(block_on(store.set(b"ok", b"yes")), Ok(()));
}

#[test]
fn storage_full_error_keeps_prior_durable_commits() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let full: Error = Error::Io {
        kind: ErrorKind::StorageFull,
        os_code: None,
    };
    file.fail_with(file.ops(), full);
    assert_eq!(block_on(store.set(b"b", b"2")), Err(full));
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"1".to_vec())));
    file.fail_from(u64::MAX);
    drop(store);
    assert_eq!(entries(&open(&file)), [entry(b"a", b"1")]);
}
