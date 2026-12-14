# kvio

This library provides a single node transactional key-value store.

## Goals

- Correctness
    - Correctness always comes first.
    - Serializable transactions are the default.
    - The store's transactions should work as documented.
- Performance
    - Without compromising correctness, all effort is put into performance.
    - Although performance may be configurable we prioritize NewSQL workloads on modern hardware.
- Simplicity
    - We aim to keep the configuration surface and API surface small and manageable.
- Scope
    - We limit the scope to single node key-value storage.
    - Networking is out of scope but the building blocks for Raft on-top are a priority.

## Usage

The stores are async and run on any executor. A `MemoryStore` keeps its entries in memory.

```rust
use kvio::memory::{MemorySnapshot, MemoryStore, MemoryTransaction};
use kvio::transact::{Durability, Isolation, Savepoint, Transaction};
use kvio::{
    CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany, KeyValue, Scan,
    ScanCursor, ScanKeys, Set, SetStamped, Store,
};
use std::ops::Bound;

async fn usage() -> Result<(), Error> {
    let store: MemoryStore = MemoryStore::new();

    // Set a key. Internally, this happens inside a transaction.
    store.set(b"apple", b"red").await?;

    // A transaction can retry conflicts automatically with `transact`.
    store
        .transact(async |tx| {
            if tx.get(b"apple").await?.is_some() {
                tx.set(b"cherry", b"red").await?;
            }
            Ok(())
        })
        .await?;

    // A transaction can also use `Isolation::Snapshot` for non-conflicting snapshot reads.
    let snapshot_tx: MemoryTransaction = store.begin_with_isolation(Isolation::Snapshot);
    assert_eq!(snapshot_tx.get(b"cherry").await?, Some(b"red".to_vec()));
    snapshot_tx.commit().await?;

    // A snapshot reads the store as it was when the snapshot was taken.
    let snapshot: MemorySnapshot = store.snapshot();
    store.set(b"apple", b"green").await?;
    assert_eq!(snapshot.get(b"apple").await?, Some(b"red".to_vec()));

    // A range delete deletes the keys between its bounds.
    store.delete_range(Bound::Included(b"a"), Bound::Excluded(b"b")).await?;
    assert_eq!(store.get(b"apple").await?, None);

    // Many keys can be written atomically, read at once, or scanned by prefix.
    store.set_many(&[(b"log/1", b"a"), (b"log/2", b"b")]).await?;
    let values: Vec<Option<Vec<u8>>> = store.get_many(&[b"apple", b"cherry"]).await?;
    assert_eq!(values, vec![None, Some(b"red".to_vec())]);
    assert!(store.exists(b"cherry").await?);
    assert_eq!(store.count_prefix(b"log/").await?, 2);

    // A cursor paginates large ranges or prefixes without buffering every entry in memory.
    let prefix_snapshot: MemorySnapshot = store.snapshot();
    let mut cursor: ScanCursor<'_, MemorySnapshot> =
        ScanCursor::prefix(&prefix_snapshot, b"log/", Direction::Forward, 64);
    let mut seen: usize = 0;
    while let Some((_key, _value)) = cursor.next().await? {
        seen += 1;
    }
    assert_eq!(seen, 2);
    store.delete_prefix(b"log/").await?;

    // A scan reads a range in key order, with or without the values. A count only counts it.
    let entries: Vec<KeyValue> = store
        .scan(Bound::Included(b"c"), Bound::Unbounded, Direction::Forward, 10)
        .await?;
    assert_eq!(entries, vec![(b"cherry".to_vec(), b"red".to_vec())]);
    let keys: Vec<Vec<u8>> = store
        .scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10)
        .await?;
    assert_eq!(keys, vec![b"cherry".to_vec()]);
    assert_eq!(store.count_range(Bound::Unbounded, Bound::Unbounded).await?, 1);

    // A savepoint lets a transaction discard the writes it makes after it.
    let transaction: MemoryTransaction = store.begin();
    let savepoint: Savepoint = transaction.savepoint().await?;
    transaction.delete(b"cherry").await?;
    transaction.rollback_to(savepoint).await?;

    // A commit gives its sequence number. A stamped key holds that number.
    transaction.set_stamped(b"log/", b"", b"entry").await?;
    let sequence: u64 = transaction.commit().await?;
    let key: Vec<u8> = [b"log/".as_slice(), &sequence.to_be_bytes()].concat();
    assert_eq!(store.get(&key).await?, Some(b"entry".to_vec()));
    assert!(store.exists(b"cherry").await?);

    // A deferred commit can return before it is durable. A sync makes it durable.
    let transaction: MemoryTransaction = store.begin();
    transaction.set(b"plum", b"purple").await?;
    transaction.commit_with_durability(Durability::Deferred).await?;
    store.sync().await?;

    Ok(())
}
```

A `DiskStore` keeps its entries in a file, and works the same way.

```rust
use kvio::disk::{DiskOptions, DiskStats, DiskStore, DiskTransaction};
use kvio::transact::{Durability, Transaction};
use kvio::{Error, Get, Set, Store};

async fn usage() -> Result<(), Error> {
    // Open an existing store, or create a new file. A file is open in one store at a time.
    let store: DiskStore = DiskStore::open_or_create("fruit.kvio").await?;

    // An immediate commit is durable once it returns.
    store.set(b"apple", b"red").await?;

    // A deferred commit is durable after the next sync, checkpoint or close.
    let transaction: DiskTransaction = store.begin();
    transaction.set(b"plum", b"purple").await?;
    transaction.commit_with_durability(Durability::Deferred).await?;

    // Inspect runtime statistics, verify integrity, compact free space, or take an online backup.
    let stats: DiskStats = store.stats();
    assert!(stats.sequence >= stats.durable_sequence);
    store.verify().await?;
    store.compact().await?;
    let _backup_sequence: u64 = store.backup("fruit-backup.kvio").await?;

    // A checkpoint writes the changed pages while commits go on, and frees the log before them.
    store.checkpoint().await?;
    store.close().await?;
    DiskStore::verify_file("fruit.kvio").await?;

    // Opening the file again replays its log.
    let store: DiskStore = DiskStore::open("fruit.kvio").await?;
    assert_eq!(store.get(b"plum").await?, Some(b"purple".to_vec()));
    store.close().await?;

    // The options set the bytes of pages that stay in memory. The others are read when needed.
    let options: DiskOptions = DiskOptions {
        cache_bytes: 16 * 1024 * 1024,
        ..DiskOptions::default()
    };
    let store: DiskStore = DiskStore::open_or_create_with("fruit.kvio", options).await?;
    assert_eq!(store.get(b"apple").await?, Some(b"red".to_vec()));

    Ok(())
}
```

A task that runs `DiskStore::run_checkpoints` writes a checkpoint each time the log is long, and
stops cleanly when `DiskStore::stop_checkpoints` is called.

A task that runs `DiskStore::run_compaction` compacts the file in steps while much of it is free,
and stops cleanly when `DiskStore::stop_compaction` is called.

## Features

- `lz4`: `DiskOptions::compress_values` compresses large values with LZ4 in their runs of blocks.
- `io-uring`: on Linux, a `DiskStore` reads, writes and syncs its file through io_uring.
