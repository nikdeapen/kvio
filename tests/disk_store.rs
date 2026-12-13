use kvio::disk::{DiskOptions, DiskSnapshot, DiskStore, DiskTransaction};
use kvio::memory::MemoryStore;
use kvio::transact::{Durability, Isolation, Transaction};
use kvio::{Delete, Direction, Error, Get, KeyValue, Scan, Set, Store};
use std::io::ErrorKind;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

/// A path for a test's file.
///
/// # Note
/// - The file is removed when this is dropped.
struct TempPath {
    path: PathBuf,
}

impl TempPath {
    //! Construction

    /// Creates the [TempPath] with no file at it. The `name` shows in the path.
    fn new(name: &str) -> Self {
        let file_name: String = format!("kvio-outside-{}-{name}", std::process::id());
        let path: PathBuf = std::env::temp_dir().join(file_name);
        let _ = std::fs::remove_file(&path);
        Self { path }
    }
}

impl TempPath {
    //! Properties

    /// Gets the path.
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Wakes a thread that is parked in [block_on].
struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl ThreadWaker {
    /// Parks the thread until the waker is called.
    fn park(&self) {
        while !self.woken.swap(false, Ordering::Acquire) {
            thread::park();
        }
    }
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Runs the `future` to its end on this thread, parking until its waker is called.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let thread_waker: Arc<ThreadWaker> = Arc::new(ThreadWaker {
        thread: thread::current(),
        woken: AtomicBool::new(false),
    });
    let waker: Waker = Waker::from(thread_waker.clone());
    let mut context: Context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread_waker.park(),
        }
    }
}

/// Gives the `value` back. It only builds for a value that can move to another thread.
fn sendable<T: Send>(value: T) -> T {
    value
}

/// Gets the kind of the I/O `error`.
fn kind_of(error: Error) -> Option<ErrorKind> {
    match error {
        Error::Io { kind, .. } => Some(kind),
        _ => None,
    }
}

/// Scans every entry of the `store`.
fn scan_all(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Makes an entry of the `key` and the `value`.
fn entry(key: &[u8], value: &[u8]) -> KeyValue {
    (key.to_vec(), value.to_vec())
}

/// Copies every entry of the `snapshot` in scans of two entries.
fn copy<S: Get + Scan>(snapshot: &S) -> Vec<KeyValue> {
    let mut entries: Vec<KeyValue> = Vec::default();
    loop {
        let start: Bound<&[u8]> = match entries.last() {
            Some((last, _)) => Bound::Excluded(last),
            None => Bound::Unbounded,
        };
        let scan = snapshot.scan(start, Bound::Unbounded, Direction::Forward, 2);
        let page: Vec<KeyValue> = block_on(scan).unwrap();
        let whole: bool = page.len() == 2;
        entries.extend(page);
        if !whole {
            return entries;
        }
    }
}

/// Checks that a snapshot of the `store` keeps the entries it was taken with.
fn check_snapshot<S: Store>(store: &S) {
    block_on(store.set(b"apple", b"red")).unwrap();
    block_on(store.set(b"banana", b"yellow")).unwrap();
    block_on(store.set(b"cherry", b"red")).unwrap();
    let snapshot: S::Snapshot<'_> = sendable(store.snapshot());
    block_on(store.set(b"apple", b"green")).unwrap();
    block_on(store.delete(b"banana")).unwrap();
    block_on(store.set(b"date", b"brown")).unwrap();
    let old: [KeyValue; 3] = [
        entry(b"apple", b"red"),
        entry(b"banana", b"yellow"),
        entry(b"cherry", b"red"),
    ];
    assert_eq!(copy(&snapshot), old);
    let value: Option<Vec<u8>> = block_on(sendable(snapshot.get(b"apple"))).unwrap();
    assert_eq!(value, Some(b"red".to_vec()));
    assert_eq!(block_on(snapshot.get(b"date")), Ok(None));
    let new: [KeyValue; 3] = [
        entry(b"apple", b"green"),
        entry(b"cherry", b"red"),
        entry(b"date", b"brown"),
    ];
    assert_eq!(copy(&store.snapshot()), new);
}

/// Makes commits in the `store`, and gives the entries after them.
fn commit_some(store: &DiskStore) -> Vec<KeyValue> {
    block_on(store.set(b"apple", b"red")).unwrap();
    block_on(store.set(b"banana", b"yellow")).unwrap();
    let transaction: DiskTransaction = store.begin_with_isolation(Isolation::Serializable);
    assert_eq!(transaction.isolation(), Isolation::Serializable);
    let color: Option<Vec<u8>> = block_on(transaction.get(b"apple")).unwrap();
    block_on(transaction.set(b"cherry", &color.unwrap())).unwrap();
    block_on(transaction.delete(b"banana")).unwrap();
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Included(b"b"), Bound::Excluded(b"d"));
    let own: Vec<KeyValue> =
        block_on(transaction.scan(start, end, Direction::Forward, 10)).unwrap();
    assert_eq!(own, [entry(b"cherry", b"red")]);
    assert_eq!(block_on(store.get(b"cherry")), Ok(None));
    assert_eq!(block_on(transaction.commit()), Ok(3));
    let large: Vec<u8> = (0..300_000_u32).map(|at| (at % 251) as u8).collect();
    block_on(store.set(b"blueberry", &large)).unwrap();
    let expected: Vec<KeyValue> = vec![
        entry(b"apple", b"red"),
        entry(b"blueberry", &large),
        entry(b"cherry", b"red"),
    ];
    assert_eq!(scan_all(store), expected);
    expected
}

#[test]
fn store_keeps_its_commits_through_a_close() {
    let temp: TempPath = TempPath::new("store_keeps_its_commits_through_a_close");
    let store: DiskStore = block_on(DiskStore::create(temp.path())).unwrap();
    let mut expected: Vec<KeyValue> = commit_some(&store);
    block_on(store.close()).unwrap();
    let store: DiskStore = block_on(DiskStore::open(temp.path())).unwrap();
    assert_eq!(scan_all(&store), expected);
    let deferred: DiskTransaction = store.begin();
    block_on(deferred.set(b"date", b"brown")).unwrap();
    block_on(deferred.commit_with_durability(Durability::Deferred)).unwrap();
    block_on(store.close()).unwrap();
    let store: DiskStore = block_on(DiskStore::open(temp.path())).unwrap();
    expected.push(entry(b"date", b"brown"));
    assert_eq!(scan_all(&store), expected);
    assert_eq!(store.sequence(), 5);
}

#[test]
fn store_keeps_its_commits_through_a_drop() {
    let temp: TempPath = TempPath::new("store_keeps_its_commits_through_a_drop");
    let store: DiskStore = block_on(DiskStore::create(temp.path())).unwrap();
    let expected: Vec<KeyValue> = commit_some(&store);
    drop(store);
    let store: DiskStore = block_on(DiskStore::open(temp.path())).unwrap();
    assert_eq!(scan_all(&store), expected);
}

#[test]
fn snapshots_keep_the_entries_they_were_taken_with() {
    let temp: TempPath = TempPath::new("snapshots_keep_the_entries_they_were_taken_with");
    let store: DiskStore = block_on(DiskStore::create(temp.path())).unwrap();
    check_snapshot(&store);
    check_snapshot(&MemoryStore::new());
    let snapshot: DiskSnapshot = store.snapshot();
    block_on(store.set(b"apple", b"gone")).unwrap();
    block_on(store.sync()).unwrap();
    assert_eq!(
        block_on(snapshot.get(b"apple")),
        Ok(Some(b"green".to_vec()))
    );
    drop(snapshot);
    block_on(store.close()).unwrap();
}

#[test]
fn transactions_conflict() {
    let temp: TempPath = TempPath::new("transactions_conflict");
    let store: DiskStore = block_on(DiskStore::create(temp.path())).unwrap();
    block_on(store.set(b"count", b"1")).unwrap();
    let first: DiskTransaction = store.begin();
    let second: DiskTransaction = store.begin();
    assert_eq!(block_on(first.get(b"count")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(second.get(b"count")), Ok(Some(b"1".to_vec())));
    block_on(first.set(b"count", b"2")).unwrap();
    block_on(second.set(b"count", b"3")).unwrap();
    assert_eq!(block_on(first.commit()), Ok(2));
    assert_eq!(block_on(second.commit()), Err(Error::Conflict));
    assert_eq!(block_on(store.get(b"count")), Ok(Some(b"2".to_vec())));
}

#[test]
fn bad_files_are_an_error() {
    let temp: TempPath = TempPath::new("bad_files_are_an_error");
    let create = || block_on(DiskStore::create(temp.path()));
    let open = || block_on(DiskStore::open(temp.path()));
    assert_eq!(kind_of(open().unwrap_err()), Some(ErrorKind::NotFound));
    let store: DiskStore = create().unwrap();
    assert_eq!(open().unwrap_err(), Error::FileInUse);
    assert_eq!(
        kind_of(create().unwrap_err()),
        Some(ErrorKind::AlreadyExists)
    );
    block_on(store.close()).unwrap();
    std::fs::write(temp.path(), [7; 3 * 4096]).unwrap();
    assert_eq!(open().unwrap_err(), Error::UnknownFormat);
}

#[test]
fn threads_share_a_store() {
    const THREADS: u32 = 4;
    const SETS: u32 = 200;
    let temp: TempPath = TempPath::new("threads_share_a_store");
    let store: DiskStore = block_on(sendable(DiskStore::create(temp.path()))).unwrap();
    let store_ref: &DiskStore = &store;
    thread::scope(|scope| {
        for worker in 0..THREADS {
            scope.spawn(move || {
                for number in 0..SETS {
                    let key: [u8; 8] = (u64::from(worker) << 32 | u64::from(number)).to_be_bytes();
                    let transaction: DiskTransaction = sendable(store_ref.begin());
                    block_on(sendable(transaction.set(&key, &[worker as u8; 100]))).unwrap();
                    block_on(sendable(transaction.commit())).unwrap();
                    let value: Option<Vec<u8>> = block_on(sendable(store_ref.get(&key))).unwrap();
                    assert_eq!(value, Some(vec![worker as u8; 100]));
                }
            });
        }
        for _ in 0..2 {
            scope.spawn(move || {
                for _ in 0..3 {
                    block_on(sendable(store_ref.sync())).unwrap();
                    block_on(sendable(store_ref.checkpoint())).unwrap();
                }
            });
        }
    });
    let expected: Vec<KeyValue> = scan_all(&store);
    assert_eq!(expected.len(), (THREADS * SETS) as usize);
    drop(sendable(store));
    let store: DiskStore = block_on(sendable(DiskStore::open(temp.path()))).unwrap();
    assert_eq!(scan_all(&store), expected);
    block_on(sendable(store.close())).unwrap();
}

#[test]
fn a_task_that_runs_the_checkpoints_keeps_the_file_short() {
    const SETS: u64 = 24_000;
    let temp: TempPath = TempPath::new("a_task_that_runs_the_checkpoints");
    let options: DiskOptions = DiskOptions {
        checkpoint_log_bytes: 1 << 20,
        ..DiskOptions::default()
    };
    let store: DiskStore = block_on(DiskStore::create_with(temp.path(), options)).unwrap();
    thread::scope(|scope| {
        let store_ref: &DiskStore = &store;
        let bg = scope.spawn(move || block_on(sendable(store_ref.run_checkpoints())));
        for number in 0..SETS {
            let transaction: DiskTransaction = store.begin();
            block_on(transaction.set(&[(number % 16) as u8], &[1; 900])).unwrap();
            block_on(transaction.commit_with_durability(Durability::Deferred)).unwrap();
            if number % 100 == 0 {
                block_on(store.sync()).unwrap();
            }
        }
        store.stop_checkpoints();
        assert_eq!(bg.join().unwrap(), Ok(()));
    });
    let len: u64 = std::fs::metadata(temp.path()).unwrap().len();
    assert!(len < SETS * 900 / 2, "len: {len}");
    block_on(store.close()).unwrap();
    let store: DiskStore = block_on(DiskStore::open(temp.path())).unwrap();
    assert_eq!(scan_all(&store).len(), 16);
}

#[test]
fn background_checkpoints_wake_across_threads() {
    let temp: TempPath = TempPath::new("background_checkpoints_wake_across_threads");
    let options: DiskOptions = DiskOptions {
        checkpoint_log_bytes: 32 * 1024,
        ..DiskOptions::default()
    };
    let store: DiskStore = block_on(DiskStore::create_with(temp.path(), options)).unwrap();
    thread::scope(|scope| {
        let store_ref: &DiskStore = &store;
        let bg = scope.spawn(move || block_on(sendable(store_ref.run_checkpoints())));
        let workers: Vec<_> = (0..4u8)
            .map(|worker| {
                scope.spawn(move || {
                    for i in 0..60u16 {
                        let key: [u8; 3] = [worker, (i >> 8) as u8, i as u8];
                        block_on(store_ref.set(&key, &[worker; 600])).unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        store.stop_checkpoints();
        assert_eq!(bg.join().unwrap(), Ok(()));
    });
    assert_eq!(scan_all(&store).len(), 240);
    block_on(store.close()).unwrap();
    let store: DiskStore = block_on(DiskStore::open(temp.path())).unwrap();
    assert_eq!(scan_all(&store).len(), 240);
}

#[test]
fn child_open_locked_file() {
    let Ok(path) = std::env::var("KVIO_LOCK_TEST_PATH") else {
        return;
    };
    let result = block_on(DiskStore::open(&path));
    assert_eq!(result.unwrap_err(), Error::FileInUse);
}

#[test]
fn file_lock_blocks_another_process() {
    let temp: TempPath = TempPath::new("file_lock_blocks_another_process");
    let store: DiskStore = block_on(DiskStore::create(temp.path())).unwrap();
    let exe: PathBuf = std::env::current_exe().unwrap();
    let status = std::process::Command::new(exe)
        .args(["--exact", "child_open_locked_file", "--nocapture"])
        .env("KVIO_LOCK_TEST_PATH", temp.path())
        .status()
        .unwrap();
    assert!(status.success(), "child process failed: {status}");
    block_on(store.close()).unwrap();
    let reopened: DiskStore = block_on(DiskStore::open(temp.path())).unwrap();
    block_on(reopened.close()).unwrap();
}

#[test]
fn transact_retries_concurrent_updates_on_disk_store() {
    let temp: TempPath = TempPath::new("transact_retries_concurrent_updates_on_disk_store");
    let store: DiskStore = block_on(DiskStore::open_or_create(temp.path())).unwrap();
    block_on(store.set(b"counter", &0u64.to_be_bytes())).unwrap();
    thread::scope(|scope| {
        for _ in 0..4 {
            let store: &DiskStore = &store;
            scope.spawn(move || {
                for _ in 0..20 {
                    let next: u64 = block_on(store.transact(async |tx| {
                        let raw: Vec<u8> = tx.get(b"counter").await?.unwrap();
                        let value: u64 = u64::from_be_bytes(raw.try_into().unwrap()) + 1;
                        tx.set(b"counter", &value.to_be_bytes()).await?;
                        Ok(value)
                    }))
                    .unwrap();
                    assert!(next >= 1);
                }
            });
        }
    });
    block_on(store.close()).unwrap();
    let reopened: DiskStore = block_on(DiskStore::open_or_create(temp.path())).unwrap();
    let raw: Vec<u8> = block_on(reopened.get(b"counter")).unwrap().unwrap();
    assert_eq!(u64::from_be_bytes(raw.try_into().unwrap()), 80);
    block_on(reopened.close()).unwrap();
}

#[test]
fn online_backup_is_consistent_during_concurrent_writes_and_checkpoints() {
    let source_path: TempPath = TempPath::new("online_backup_source");
    let backup_path: TempPath = TempPath::new("online_backup_target");
    let store: DiskStore = block_on(DiskStore::create(source_path.path())).unwrap();
    // Each round writes the same value to both "left" and "right".
    block_on(store.transact(async |tx| {
        tx.set(b"left", &0u64.to_be_bytes()).await?;
        tx.set(b"right", &0u64.to_be_bytes()).await?;
        tx.set(b"blob", &vec![0u8; 8 * 1024]).await?;
        Ok(())
    }))
    .unwrap();
    let backed_seq: u64 = thread::scope(|scope| {
        let store: &DiskStore = &store;
        let writer = scope.spawn(move || {
            for round in 1..=80u64 {
                block_on(store.transact(async |tx| {
                    tx.set(b"left", &round.to_be_bytes()).await?;
                    tx.set(b"right", &round.to_be_bytes()).await?;
                    tx.set(b"blob", &vec![round as u8; 8 * 1024]).await?;
                    Ok(())
                }))
                .unwrap();
                if round % 10 == 0 {
                    block_on(store.checkpoint()).unwrap();
                }
            }
        });
        let seq: u64 = block_on(store.backup(backup_path.path())).unwrap();
        writer.join().unwrap();
        seq
    });
    let stats = store.stats();
    assert!(stats.sequence >= backed_seq);
    block_on(store.close()).unwrap();

    let restored: DiskStore = block_on(DiskStore::open(backup_path.path())).unwrap();
    assert_eq!(restored.sequence(), backed_seq);
    let left: Vec<u8> = block_on(restored.get(b"left")).unwrap().unwrap();
    let right: Vec<u8> = block_on(restored.get(b"right")).unwrap().unwrap();
    let blob: Vec<u8> = block_on(restored.get(b"blob")).unwrap().unwrap();
    assert_eq!(left, right);
    let round: u64 = u64::from_be_bytes(left.try_into().unwrap());
    assert_eq!(blob, vec![round as u8; 8 * 1024]);
    block_on(restored.close()).unwrap();
}
