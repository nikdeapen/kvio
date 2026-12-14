use kvio::disk::{DiskOptions, DiskStore};
use kvio::transact::{Durability, Transaction};
use kvio::{Delete, Direction, Get, KeyValue, Scan, Set, Store};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Temporary file path removed automatically on drop.
struct TempPath {
    path: PathBuf,
}

impl TempPath {
    /// Creates a unique path in the system temp directory.
    fn new(name: &str) -> Self {
        let file_name: String = format!("kvio-soak-{}-{name}", std::process::id());
        let path: PathBuf = std::env::temp_dir().join(file_name);
        let _ = std::fs::remove_file(&path);
        Self { path }
    }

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

/// The number of tasks that write, each to keys of its own.
const WRITERS: u64 = 4;

/// The number of keys that each writer writes to.
const KEYS: u64 = 20_000;

/// Gets the seconds of the soak, from `KVIO_SOAK_SECS` or 60 by default.
fn soak() -> Duration {
    let secs: Option<u64> = std::env::var("KVIO_SOAK_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok());
    Duration::from_secs(secs.unwrap_or(60))
}

/// Gets the key of the `number` of the `writer`.
fn key(writer: u64, number: u64) -> Vec<u8> {
    let spread: u64 = (number * WRITERS + writer).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    spread.to_be_bytes().to_vec()
}

/// Gets the `value` of a write, which is large for one write in 50.
fn value(write: u64) -> Vec<u8> {
    let len: usize = match write % 50 {
        0 => 6000,
        _ => 40 + (write % 200) as usize,
    };
    let mut value: Vec<u8> = vec![(write % 251) as u8; len];
    value[..8].copy_from_slice(&write.to_le_bytes());
    value
}

/// Gets every entry of the `store`.
async fn entries(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    store
        .scan(start, end, Direction::Forward, usize::MAX)
        .await
        .unwrap()
}

/// Sets and deletes random keys of the `writer` until the `end`, and reads each one back.
///
/// # Note
/// - It gives the entries that its keys should have.
async fn write(store: Arc<DiskStore>, writer: u64, end: Instant) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::default();
    let mut state: u64 = 0x5EED + writer;
    let mut write: u64 = writer;
    while Instant::now() < end {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let key: Vec<u8> = key(writer, state % KEYS);
        write += WRITERS;
        let transaction = store.begin();
        if state.is_multiple_of(5) {
            transaction.delete(&key).await.unwrap();
            model.remove(&key);
        } else {
            transaction.set(&key, &value(write)).await.unwrap();
            model.insert(key.clone(), value(write));
        }
        transaction
            .commit_with_durability(Durability::Deferred)
            .await
            .unwrap();
        let read: Option<Vec<u8>> = store.get(&key).await.unwrap();
        assert_eq!(read.as_ref(), model.get(&key), "write: {write}");
    }
    model
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a soak test, run with --ignored"]
async fn churn_beside_checkpoints_and_compaction_keeps_every_entry() {
    let path: TempPath = TempPath::new("churn");
    let options: DiskOptions = DiskOptions {
        cache_bytes: 1024 * 1024,
        checkpoint_log_bytes: 1024 * 1024,
        compact_free_bytes: 0,
        compact_free_percent: 10,
        ..DiskOptions::default()
    };
    let store: Arc<DiskStore> =
        Arc::new(DiskStore::create_with(path.path(), options).await.unwrap());
    let end: Instant = Instant::now() + soak();
    let checkpoints = tokio::spawn({
        let store: Arc<DiskStore> = store.clone();
        async move { store.run_checkpoints().await }
    });
    let compaction = tokio::spawn({
        let store: Arc<DiskStore> = store.clone();
        async move { store.run_compaction().await }
    });
    let writers: Vec<_> = (0..WRITERS)
        .map(|writer| tokio::spawn(write(store.clone(), writer, end)))
        .collect();
    while Instant::now() < end {
        tokio::time::sleep(Duration::from_secs(5)).await;
        store.verify().await.unwrap();
    }
    let mut expected: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::default();
    for writer in writers {
        expected.extend(writer.await.unwrap());
    }
    store.stop_checkpoints();
    store.stop_compaction();
    checkpoints.await.unwrap().unwrap();
    compaction.await.unwrap().unwrap();
    let expected: Vec<KeyValue> = expected.into_iter().collect();
    assert_eq!(entries(&store).await, expected);
    store.verify().await.unwrap();

    let store: DiskStore = Arc::into_inner(store).unwrap();
    store.close().await.unwrap();
    let store: DiskStore = DiskStore::open_with(path.path(), options).await.unwrap();
    assert_eq!(entries(&store).await, expected);
    store.verify().await.unwrap();
}
