use kvio::disk::{DiskOptions, DiskStore};
use kvio::transact::{Durability, Transaction};
use kvio::{Delete, Direction, Get, Scan, Set, Store};
use std::future::Future;
use std::io::{BufRead, BufReader};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

/// Temporary file path removed automatically on drop.
struct TempPath {
    path: PathBuf,
}

impl TempPath {
    /// Creates a unique path in the system temp directory.
    fn new(name: &str) -> Self {
        let file_name: String = format!("kvio-rt-{}-{name}", std::process::id());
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

/// Formats an account key for `index`.
fn account_key(index: u8) -> [u8; 5] {
    [b'a', b'c', b'c', b't', index]
}

/// Reads an account balance encoded as big-endian `u64`.
fn decode_u64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("8-byte u64"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokio_concurrent_workload_with_checkpoints_backup_compact_and_verify() {
    const ACCOUNTS: u8 = 8;
    const INITIAL: u64 = 1000;
    const EXPECTED_TOTAL: u64 = ACCOUNTS as u64 * INITIAL;

    let db_path: TempPath = TempPath::new("tokio_workload");
    let backup_path: TempPath = TempPath::new("tokio_workload_backup");
    let options: DiskOptions = DiskOptions {
        checkpoint_log_bytes: 64 * 1024,
        ..DiskOptions::default()
    };
    let store: Arc<DiskStore> = Arc::new(
        DiskStore::open_or_create_with(db_path.path(), options)
            .await
            .unwrap(),
    );
    for account in 0..ACCOUNTS {
        store
            .set(&account_key(account), &INITIAL.to_be_bytes())
            .await
            .unwrap();
    }

    let bg_store: Arc<DiskStore> = store.clone();
    let checkpoints = tokio::spawn(async move { bg_store.run_checkpoints().await });

    let done: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));

    // Spawn 4 concurrent transfer workers using automatic conflict retries.
    let mut writers = Vec::default();
    for worker in 0..4u8 {
        let store: Arc<DiskStore> = store.clone();
        writers.push(tokio::spawn(async move {
            for step in 0..35u64 {
                let from: u8 = (worker.wrapping_add(step as u8)) % ACCOUNTS;
                let to: u8 = (from + 1 + (step as u8 % (ACCOUNTS - 1))) % ACCOUNTS;
                let amount: u64 = 1 + (step % 7);
                store
                    .transact(async |tx| {
                        let from_bal: u64 = decode_u64(&tx.get(&account_key(from)).await?.unwrap());
                        let to_bal: u64 = decode_u64(&tx.get(&account_key(to)).await?.unwrap());
                        if from_bal >= amount {
                            tx.set(&account_key(from), &(from_bal - amount).to_be_bytes())
                                .await?;
                            tx.set(&account_key(to), &(to_bal + amount).to_be_bytes())
                                .await?;
                        }
                        if step.is_multiple_of(10) {
                            let blob_key: [u8; 6] = [b'b', b'l', b'o', b'b', worker, step as u8];
                            tx.set(&blob_key, &vec![worker; 5000]).await?;
                        }
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
        }));
    }

    // Spawn 2 snapshot readers verifying the global balance conservation invariant.
    let mut readers = Vec::default();
    for _ in 0..2 {
        let store: Arc<DiskStore> = store.clone();
        let done: Arc<AtomicBool> = done.clone();
        readers.push(tokio::spawn(async move {
            while !done.load(Ordering::Acquire) {
                let snap = store.snapshot();
                let mut total: u64 = 0;
                for account in 0..ACCOUNTS {
                    let bytes: Vec<u8> = snap.get(&account_key(account)).await.unwrap().unwrap();
                    total += decode_u64(&bytes);
                }
                assert_eq!(total, EXPECTED_TOTAL);
                tokio::task::yield_now().await;
            }
        }));
    }

    // Run online backup, verification, and compaction while writers and readers are active.
    let maintenance = {
        let store: Arc<DiskStore> = store.clone();
        let backup_dest: PathBuf = backup_path.path().to_path_buf();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            store.verify().await.unwrap();
            let seq: u64 = store.backup(&backup_dest).await.unwrap();
            assert!(seq >= ACCOUNTS as u64);
            store.compact().await.unwrap();
            store.verify().await.unwrap();
        })
    };

    for writer in writers {
        writer.await.unwrap();
    }
    maintenance.await.unwrap();
    done.store(true, Ordering::Release);
    for reader in readers {
        reader.await.unwrap();
    }

    store.stop_checkpoints();
    checkpoints.await.unwrap().unwrap();

    // Verify final conservation invariant and on-disk integrity.
    let mut final_total: u64 = 0;
    for account in 0..ACCOUNTS {
        let bytes: Vec<u8> = store.get(&account_key(account)).await.unwrap().unwrap();
        final_total += decode_u64(&bytes);
    }
    assert_eq!(final_total, EXPECTED_TOTAL);
    store.verify().await.unwrap();

    let store: DiskStore = Arc::try_unwrap(store).expect("unique store reference");
    store.close().await.unwrap();

    // Verify both the primary store file and the online backup file offline.
    DiskStore::verify_file(db_path.path()).await.unwrap();
    DiskStore::verify_file(backup_path.path()).await.unwrap();

    let backup: DiskStore = DiskStore::open(backup_path.path()).await.unwrap();
    let mut backup_total: u64 = 0;
    for account in 0..ACCOUNTS {
        let bytes: Vec<u8> = backup.get(&account_key(account)).await.unwrap().unwrap();
        backup_total += decode_u64(&bytes);
    }
    assert_eq!(backup_total, EXPECTED_TOTAL);
    backup.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokio_future_cancellation_preserves_consistency() {
    let path: TempPath = TempPath::new("tokio_cancel");
    let options: DiskOptions = DiskOptions {
        cache_bytes: 32 * 1024,
        ..DiskOptions::default()
    };
    let store: Arc<DiskStore> =
        Arc::new(DiskStore::create_with(path.path(), options).await.unwrap());
    for i in 0u32..120 {
        let key: String = format!("seed{i:04}");
        store.set(key.as_bytes(), &[i as u8; 120]).await.unwrap();
    }
    store.checkpoint().await.unwrap();

    // Aggressively cancel in-flight writes, scans, checkpoints, and compactions via timeouts.
    for round in 0u32..40 {
        let key: String = format!("cancel{round:04}");
        let _ = tokio::time::timeout(
            Duration::from_micros(50),
            store.set(key.as_bytes(), &[round as u8; 4096]),
        )
        .await;
        let _ = tokio::time::timeout(
            Duration::from_micros(50),
            store.scan(
                Bound::Unbounded,
                Bound::Unbounded,
                Direction::Forward,
                usize::MAX,
            ),
        )
        .await;
        if round.is_multiple_of(5) {
            let _ = tokio::time::timeout(Duration::from_micros(100), store.checkpoint()).await;
        }
        if round.is_multiple_of(10) {
            let _ = tokio::time::timeout(Duration::from_micros(100), store.compact()).await;
        }
    }

    // Store must remain usable, consistent, and pass verification after cancellations.
    let tx = store.begin();
    tx.set(b"post_cancel_a", b"ok").await.unwrap();
    tx.set(b"post_cancel_b", b"ok").await.unwrap();
    tx.commit_with_durability(Durability::Immediate)
        .await
        .unwrap();
    store.checkpoint().await.unwrap();
    store.verify().await.unwrap();

    let store: DiskStore = Arc::try_unwrap(store).expect("unique store reference");
    store.close().await.unwrap();
    DiskStore::verify_file(path.path()).await.unwrap();

    let reopened: DiskStore = DiskStore::open(path.path()).await.unwrap();
    assert_eq!(
        reopened.get(b"post_cancel_a").await.unwrap(),
        Some(b"ok".to_vec())
    );
    assert_eq!(
        reopened.get(b"post_cancel_b").await.unwrap(),
        Some(b"ok".to_vec())
    );
    reopened.close().await.unwrap();
}

#[test]
fn child_sigkill_writer() {
    let Ok(path) = std::env::var("KVIO_SIGKILL_TEST_PATH") else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let options: DiskOptions = DiskOptions {
            checkpoint_log_bytes: 32 * 1024,
            ..DiskOptions::default()
        };
        let store: DiskStore = DiskStore::open_or_create_with(&path, options)
            .await
            .unwrap();
        let mut round: u64 = match store.get(b"a").await.unwrap() {
            Some(bytes) => decode_u64(&bytes),
            None => 0,
        };
        loop {
            round += 1;
            let raw: [u8; 8] = round.to_be_bytes();
            let blob: Vec<u8> = vec![(round % 251) as u8; 5000];
            let tx = store.begin();
            tx.set(b"a", &raw).await.unwrap();
            tx.set(b"b", &raw).await.unwrap();
            tx.set(b"blob", &blob).await.unwrap();
            tx.commit().await.unwrap();
            // Report durable round to parent before moving on.
            println!("ACK {round}");
            if round.is_multiple_of(12) {
                store.checkpoint().await.unwrap();
            }
            if round.is_multiple_of(30) {
                store.compact().await.unwrap();
            }
        }
    });
}

#[test]
fn sigkill_child_process_crash_recovery() {
    let db_path: TempPath = TempPath::new("sigkill_recovery");
    let exe: PathBuf = std::env::current_exe().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut expected_floor: u64 = 0;
    for generation in 0..4u64 {
        let mut child: Child = Command::new(&exe)
            .args(["--exact", "child_sigkill_writer", "--nocapture"])
            .env("KVIO_SIGKILL_TEST_PATH", db_path.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let reader = BufReader::new(stdout);
        let mut acks: u64 = 0;
        let mut last_acked: u64 = expected_floor;
        let target_acks: u64 = 20 + generation * 5;
        for line in reader.lines() {
            let line: String = line.unwrap();
            if let Some(rest) = line.strip_prefix("ACK ")
                && let Ok(round) = rest.trim().parse::<u64>()
            {
                last_acked = round;
                acks += 1;
                if acks >= target_acks {
                    break;
                }
            }
        }
        assert!(
            acks >= target_acks,
            "child stopped early at acks={acks} in generation {generation}"
        );
        // Hard-kill child with SIGKILL while it continues committing and checkpointing.
        let _ = child.kill();
        let _ = child.wait();

        // File must pass offline integrity verification and recover atomically.
        runtime.block_on(async {
            DiskStore::verify_file(db_path.path()).await.unwrap();
            let store: DiskStore = DiskStore::open(db_path.path()).await.unwrap();
            let a: u64 = decode_u64(&store.get(b"a").await.unwrap().unwrap());
            let b: u64 = decode_u64(&store.get(b"b").await.unwrap().unwrap());
            let blob: Vec<u8> = store.get(b"blob").await.unwrap().unwrap();
            assert_eq!(a, b, "atomicity broken after SIGKILL in gen {generation}");
            assert!(
                a >= last_acked,
                "lost durable commit in gen {generation}: recovered={a}, acked={last_acked}"
            );
            assert_eq!(
                blob,
                vec![(a % 251) as u8; 5000],
                "large value mismatch after SIGKILL in gen {generation}"
            );
            store.verify().await.unwrap();
            store.close().await.unwrap();
            expected_floor = a;
        });
    }
    assert!(expected_floor >= 80);
}

/// Polls an inner future up to `budget` times before cancelling it.
struct PollBudget<F> {
    future: F,
    remaining: usize,
}

impl<F: Future + Unpin> Future for PollBudget<F> {
    type Output = Option<F::Output>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        self.remaining -= 1;
        match Pin::new(&mut self.future).poll(context) {
            Poll::Ready(output) => Poll::Ready(Some(output)),
            Poll::Pending if self.remaining == 0 => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_and_checkpoint_poll_by_poll_cancellation_preserves_integrity() {
    let path: TempPath = TempPath::new("poll_by_poll_cancel");
    let store: DiskStore = DiskStore::create(path.path()).await.unwrap();

    // Seed fragmented large values so compaction relocates value runs, pages, and log segments.
    for i in 0u32..32 {
        let key: String = format!("k{i:04}");
        store.set(key.as_bytes(), &[i as u8; 4096]).await.unwrap();
    }
    store.checkpoint().await.unwrap();
    for i in (0u32..32).step_by(2) {
        let key: String = format!("k{i:04}");
        store.delete(key.as_bytes()).await.unwrap();
    }
    store.checkpoint().await.unwrap();

    for budget in 1..=35 {
        let completed: Option<Result<(), _>> = PollBudget {
            future: Box::pin(store.compact()),
            remaining: budget,
        }
        .await;
        if let Some(result) = completed {
            result.unwrap();
        }
        store.verify().await.unwrap();

        // Write one key and cancel checkpoint at the same poll budget to test header cancellation.
        let key: String = format!("live{budget:04}");
        store
            .set(key.as_bytes(), &[budget as u8; 4096])
            .await
            .unwrap();
        let checkpoint_done: Option<Result<(), _>> = PollBudget {
            future: Box::pin(store.checkpoint()),
            remaining: budget.min(12),
        }
        .await;
        if let Some(result) = checkpoint_done {
            result.unwrap();
        }
        store.verify().await.unwrap();
        store.checkpoint().await.unwrap();
        store.verify().await.unwrap();

        // Delete the previous live key to keep creating free holes for subsequent compact passes.
        if budget > 1 {
            let old_key: String = format!("live{:04}", budget - 1);
            store.delete(old_key.as_bytes()).await.unwrap();
        }
    }

    store.compact().await.unwrap();
    store.verify().await.unwrap();
    store.close().await.unwrap();
    DiskStore::verify_file(path.path()).await.unwrap();

    let reopened: DiskStore = DiskStore::open(path.path()).await.unwrap();
    for i in (1u32..32).step_by(2) {
        let key: String = format!("k{i:04}");
        assert_eq!(
            reopened.get(key.as_bytes()).await.unwrap(),
            Some(vec![i as u8; 4096])
        );
    }
    assert_eq!(
        reopened.get(b"live0035").await.unwrap(),
        Some(vec![35u8; 4096])
    );
    reopened.close().await.unwrap();
}
