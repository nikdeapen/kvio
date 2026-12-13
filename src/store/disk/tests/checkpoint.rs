use crate::disk::{
    BlockBuf, BlockFile, DiskOptions, DiskStore, DiskTransaction, FaultFile, LogSegment, StoreFile,
    StoreHeader,
};
use crate::store::suite::{WakeFlag, block_on};
use crate::transact::{Durability, Transaction};
use crate::{Direction, Error, KeyValue, Scan, Set, Store};
use std::ops::Bound;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::thread;

/// The number of blocks of log that the automatic checkpoints of a store wait for.
const LOG_BLOCKS: u64 = 4;

/// What a poll of a task that runs the automatic checkpoints of a store gives.
type Polled = Poll<Result<(), Error>>;

/// Options whose automatic checkpoints wait for a few blocks of log.
fn options() -> DiskOptions {
    DiskOptions {
        checkpoint_log_bytes: LOG_BLOCKS * BlockBuf::BLOCK_SIZE as u64,
        ..DiskOptions::default()
    }
}

/// Creates a store in the `file`, whose automatic checkpoints wait for a few blocks of log.
fn create(file: &FaultFile) -> DiskStore {
    let file: StoreFile = StoreFile::Fault(file.clone());
    block_on(DiskStore::create_in_with(file, options())).unwrap()
}

/// Opens the store in the `file`, whose automatic checkpoints wait for a few blocks of log.
fn open(file: &FaultFile) -> DiskStore {
    let file: StoreFile = StoreFile::Fault(file.clone());
    block_on(DiskStore::open_in_with(file, options())).unwrap()
}

/// Gets every entry of the `store`.
fn entries(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Makes the entries of the keys of the numbers up to the `count`, as [set] sets them.
fn entries_of(count: u64) -> Vec<KeyValue> {
    (0..count)
        .map(|number| (number.to_be_bytes().to_vec(), vec![1; 100]))
        .collect()
}

/// Sets the key of the `number` in a commit of the `store` with the `durability`.
fn set(store: &DiskStore, number: u64, durability: Durability) {
    let transaction: DiskTransaction<'_> = store.begin();
    let key: [u8; 8] = number.to_be_bytes();
    assert_eq!(block_on(transaction.set(&key, &[1; 100])), Ok(()));
    assert!(block_on(transaction.commit_with_durability(durability)).is_ok());
}

/// Sets the key of each next number of `next` in a commit of the `store`, beside its task.
///
/// # Note
/// - It sets `count` keys with the other threads, then more until the task wrote `checkpoints`.
/// - So the number of checkpoints doesn't depend on how fast the thread of the task runs.
/// - It stops at a limit of keys as well, so a task that writes no checkpoints fails its test.
fn set_beside(store: &DiskStore, next: &AtomicU64, count: u64, checkpoints: u64) {
    let limit: u64 = 100 * count;
    let is_short = |sets: u64| sets < limit && store.latest().number < checkpoints;
    let is_more = |sets: u64| sets < count || is_short(sets);
    while is_more(next.load(Ordering::Relaxed)) {
        let number: u64 = next.fetch_add(1, Ordering::Relaxed);
        set(store, number, Durability::Immediate);
    }
}

/// Polls the `task` once, with a waker that sets the `flag`.
fn poll(task: Pin<&mut impl Future<Output = Result<(), Error>>>, flag: &Arc<WakeFlag>) -> Polled {
    let waker: Waker = Waker::from(flag.clone());
    task.poll(&mut Context::from_waker(&waker))
}

/// Gets the number of the `header`, its last commit, and the block where its log starts.
fn facts(header: StoreHeader) -> (u64, u64, u64) {
    (header.number, header.sequence, header.log.block)
}

#[test]
fn run_checkpoints_writes_a_checkpoint_each_time_the_log_is_long() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    {
        let mut task = pin!(store.run_checkpoints());
        for round in 0..3 {
            let flag: Arc<WakeFlag> = Arc::default();
            let first: u64 = round * LOG_BLOCKS;
            assert_eq!(poll(task.as_mut(), &flag), Poll::Pending, "round: {round}");
            for number in first..first + LOG_BLOCKS - 1 {
                set(&store, number, Durability::Immediate);
            }
            assert!(!flag.is_woken(), "round: {round}");
            set(&store, first + LOG_BLOCKS - 1, Durability::Immediate);
            assert!(flag.is_woken(), "round: {round}");
            assert_eq!(
                facts(store.latest()),
                (round, first, first),
                "round: {round}"
            );
        }
        assert_eq!(poll(task.as_mut(), &Arc::default()), Poll::Pending);
    }
    assert_eq!(facts(store.latest()), (3, 3 * LOG_BLOCKS, 3 * LOG_BLOCKS));
    assert_eq!(block_on(store.close()), Ok(()));
    assert_eq!(entries(&open(&file)), entries_of(3 * LOG_BLOCKS));
}

#[test]
fn run_checkpoints_of_an_opened_store_waits_for_the_log_of_its_options() {
    let file: FaultFile = FaultFile::new();
    assert_eq!(block_on(create(&file).close()), Ok(()));
    let store: DiskStore = open(&file);
    let opened: u64 = store.latest().number;
    let flag: Arc<WakeFlag> = Arc::default();
    let mut task = pin!(store.run_checkpoints());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    for number in 0..LOG_BLOCKS {
        assert!(!flag.is_woken(), "number: {number}");
        set(&store, number, Durability::Immediate);
    }
    assert!(flag.is_woken());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    assert_eq!(facts(store.latest()), (opened + 1, LOG_BLOCKS, LOG_BLOCKS));
}

#[test]
fn run_checkpoints_refreshes_latest_after_a_manual_checkpoint() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let mut task = pin!(store.run_checkpoints());
    let flag: Arc<WakeFlag> = Arc::default();
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    for number in 0..LOG_BLOCKS / 2 {
        set(&store, number, Durability::Immediate);
    }
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(facts(store.latest()), (1, LOG_BLOCKS / 2, LOG_BLOCKS / 2));
    for number in LOG_BLOCKS / 2..LOG_BLOCKS {
        set(&store, number, Durability::Immediate);
    }
    assert_eq!(poll(task.as_mut(), &Arc::default()), Poll::Pending);
    assert_eq!(facts(store.latest()), (1, LOG_BLOCKS / 2, LOG_BLOCKS / 2));
    for number in LOG_BLOCKS..LOG_BLOCKS + LOG_BLOCKS / 2 {
        set(&store, number, Durability::Immediate);
    }
    assert_eq!(poll(task.as_mut(), &Arc::default()), Poll::Pending);
    assert_eq!(
        facts(store.latest()),
        (2, LOG_BLOCKS + LOG_BLOCKS / 2, LOG_BLOCKS + LOG_BLOCKS / 2)
    );
}

#[test]
fn run_checkpoints_counts_the_records_that_are_yet_to_be_written() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let flag: Arc<WakeFlag> = Arc::default();
    let mut task = pin!(store.run_checkpoints());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    let ops: u64 = file.ops();
    let mut count: u64 = 0;
    while !flag.is_woken() {
        assert!(count < 1_000, "the task isn't woken");
        set(&store, count, Durability::Deferred);
        count += 1;
    }
    assert_eq!(file.ops(), ops, "the commits write nothing");
    assert!(count > LOG_BLOCKS, "count: {count}");
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    assert_eq!(store.latest().sequence, count);
    let crashed: FaultFile = FaultFile::over(file.crash(0));
    assert_eq!(entries(&open(&crashed)), entries_of(count));
}

/// Checks that a checkpoint of a log that stays long isn't written again until a commit.
///
/// # Note
/// - The first checkpoint starts before the records of its commits, which are yet to be written.
/// - So the log after it is long with no commit that it lacks.
#[test]
fn run_checkpoints_waits_for_a_commit_after_a_checkpoint_of_a_log_that_stays_long() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let count: u64 = 300;
    for number in 0..count {
        set(&store, number, Durability::Deferred);
    }
    let flag: Arc<WakeFlag> = Arc::default();
    let mut task = pin!(store.run_checkpoints());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    assert_eq!(facts(store.latest()), (1, count, 0));
    assert!(!flag.is_woken());
    set(&store, count, Durability::Deferred);
    assert!(flag.is_woken());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    let latest: StoreHeader = store.latest();
    assert_eq!((latest.number, latest.sequence), (2, count + 1));
    assert!(latest.log.block > LOG_BLOCKS, "block: {}", latest.log.block);
}

#[test]
fn run_checkpoints_gives_the_error_of_a_checkpoint_that_cant_be_written() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let flag: Arc<WakeFlag> = Arc::default();
    for number in 0..LOG_BLOCKS {
        set(&store, number, Durability::Immediate);
    }
    file.fail_from(file.ops());
    let failed: Polled = poll(pin!(store.run_checkpoints()), &flag);
    assert_eq!(failed, Poll::Ready(Err(FaultFile::FAILED)));
    assert_eq!(store.latest().number, 0);
    file.fail_from(u64::MAX);
    set(&store, LOG_BLOCKS, Durability::Immediate);
    assert_eq!(poll(pin!(store.run_checkpoints()), &flag), Poll::Pending);
    assert_eq!(facts(store.latest()), (1, LOG_BLOCKS + 1, LOG_BLOCKS + 1));
}

#[test]
fn run_checkpoints_gives_the_error_that_failed_the_store() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let flag: Arc<WakeFlag> = Arc::default();
    let mut task = pin!(store.run_checkpoints());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    file.fail_from(file.ops());
    assert_eq!(block_on(store.set(b"a", b"1")), Err(FaultFile::FAILED));
    assert!(flag.is_woken());
    assert_eq!(
        poll(task.as_mut(), &flag),
        Poll::Ready(Err(FaultFile::FAILED))
    );
}

#[test]
fn run_checkpoints_keeps_the_file_bounded() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let flag: Arc<WakeFlag> = Arc::default();
    let mut lens: Vec<u64> = Vec::default();
    {
        let mut task = pin!(store.run_checkpoints());
        for round in 0..20 {
            for number in 0..LogSegment::RECORD_BLOCKS {
                set(&store, number, Durability::Immediate);
                assert_eq!(poll(task.as_mut(), &flag), Poll::Pending, "round: {round}");
            }
            lens.push(block_on(file.blocks()).unwrap());
        }
    }
    let (early, late): (&[u64], &[u64]) = lens.split_at(10);
    assert!(late.iter().max() <= early.iter().max(), "lens: {lens:?}");
    let records: u64 = 20 * LogSegment::RECORD_BLOCKS;
    assert!(lens.iter().all(|len| *len < records), "lens: {lens:?}");
    assert_eq!(block_on(store.close()), Ok(()));
    assert_eq!(entries(&open(&file)), entries_of(LogSegment::RECORD_BLOCKS));
}

/// Checks that a task on a thread of its own writes checkpoints while other threads commit.
///
/// # Note
/// - The task is made on this thread, so it moves to its thread as a task of a thread pool can.
/// - The task's thread keeps its waker for this thread, since only a wake polls the task again.
/// - The threads commit until the task wrote a few checkpoints. See [set_beside].
#[test]
fn run_checkpoints_runs_beside_the_threads_that_commit() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let store: &DiskStore = &store;
    let next: &AtomicU64 = &AtomicU64::new(0);
    thread::scope(|scope| {
        let task = store.run_checkpoints();
        let running = scope.spawn(move || block_on(task));
        let committing: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| set_beside(store, next, 800, 5)))
            .collect();
        for thread in committing {
            thread.join().unwrap();
        }
        store.stop_checkpoints();
        assert_eq!(running.join().unwrap(), Ok(()));
    });
    assert!(
        store.latest().number >= 5,
        "number: {}",
        store.latest().number
    );
    assert_eq!(block_on(store.checkpoint()), Ok(()));
    assert_eq!(
        entries(&open(&FaultFile::over(file.crash(0)))),
        entries_of(next.load(Ordering::Relaxed))
    );
}

#[test]
fn stop_checkpoints_wakes_and_ends_waiting_task() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    let flag: Arc<WakeFlag> = Arc::default();
    let mut task = pin!(store.run_checkpoints());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
    assert!(!flag.is_woken());
    store.stop_checkpoints();
    assert!(flag.is_woken());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Ready(Ok(())));
    store.stop_checkpoints();
    assert_eq!(block_on(store.run_checkpoints()), Ok(()));
}

#[test]
fn stop_checkpoints_finishes_in_progress_checkpoint() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = create(&file);
    for number in 0..LOG_BLOCKS {
        set(&store, number, Durability::Immediate);
    }
    let flag: Arc<WakeFlag> = Arc::default();
    let mut task = pin!(store.run_checkpoints());
    {
        file.stall_writes(true);
        let mut manual = pin!(store.checkpoint());
        assert!(
            manual
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(poll(task.as_mut(), &flag), Poll::Pending);
        assert_eq!(store.latest().number, 0);
        store.stop_checkpoints();
        file.stall_writes(false);
    }
    assert!(flag.is_woken());
    assert_eq!(poll(task.as_mut(), &flag), Poll::Ready(Ok(())));
    assert_eq!(facts(store.latest()), (1, LOG_BLOCKS, LOG_BLOCKS));
}
