use kvio::disk::{DiskOptions, DiskStore, DiskTransaction};
use kvio::transact::Durability;
use kvio::{
    CountRange, Direction, Exists, Get, GetMany, KeyValue, Scan, ScanKeys, Set, Store,
    transact::Transaction,
};
use std::hint::black_box;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

/// Temporary file path removed automatically on drop.
struct TempPath {
    path: PathBuf,
}

impl TempPath {
    /// Creates a unique path in the system temporary directory.
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
        let file_name: String = format!("kvio-bench-{}-{id}-{name}", std::process::id());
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

/// Thread waker reused across polls to avoid per-operation allocation overhead.
struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl ThreadWaker {
    /// Parks until woken.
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

/// Reusable single-thread future executor with minimal per-poll overhead.
struct Executor {
    thread_waker: Arc<ThreadWaker>,
    waker: Waker,
}

impl Executor {
    /// Creates an executor bound to the current thread.
    fn new() -> Self {
        let thread_waker: Arc<ThreadWaker> = Arc::new(ThreadWaker {
            thread: thread::current(),
            woken: AtomicBool::new(false),
        });
        let waker: Waker = Waker::from(thread_waker.clone());
        Self {
            thread_waker,
            waker,
        }
    }

    /// Polls `future` to completion on the current thread.
    fn block_on<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        let mut context: Context<'_> = Context::from_waker(&self.waker);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => self.thread_waker.park(),
            }
        }
    }
}

/// Deterministic xorshift64 generator for reproducible workloads.
struct Rng {
    state: u64,
}

impl Rng {
    /// Creates a generator with a non-zero seed.
    fn new(seed: u64) -> Self {
        Self { state: seed.max(1) }
    }

    /// Generates the next pseudo-random integer.
    fn next_u64(&mut self) -> u64 {
        let mut x: u64 = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// Generates a value in `0..bound`.
    fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}

/// Formats a fixed-width sortable key for `index`.
fn make_key(index: u64) -> [u8; 16] {
    let mut key: [u8; 16] = *b"user/00000000000";
    key[8..16].copy_from_slice(&index.to_be_bytes());
    key
}

/// Formats a missing key interleaved between present keys.
fn make_missing_key(index: u64) -> [u8; 16] {
    let mut key: [u8; 16] = *b"miss/00000000000";
    key[8..16].copy_from_slice(&index.to_be_bytes());
    key
}

/// Summary metrics for one benchmark.
struct BenchResult {
    name: &'static str,
    ops: u64,
    elapsed: Duration,
    latencies_ns: Vec<u64>,
}

impl BenchResult {
    /// Prints a formatted summary row.
    fn print(&mut self) {
        let secs: f64 = self.elapsed.as_secs_f64().max(1e-9);
        let ops_per_sec: f64 = self.ops as f64 / secs;
        self.latencies_ns.sort_unstable();
        let (p50, p95, p99): (String, String, String) = if self.latencies_ns.is_empty() {
            ("-".to_string(), "-".to_string(), "-".to_string())
        } else {
            let at = |pct: f64| -> String {
                let idx: usize = ((self.latencies_ns.len() - 1) as f64 * pct) as usize;
                format_ns(self.latencies_ns[idx])
            };
            (at(0.50), at(0.95), at(0.99))
        };
        println!(
            "{:<34} {:>10} {:>12.0}/s {:>10} {:>10} {:>10}",
            self.name, self.ops, ops_per_sec, p50, p95, p99
        );
    }
}

/// Formats nanoseconds into a human-readable duration string.
fn format_ns(ns: u64) -> String {
    if ns < 1_000 {
        format!("{ns}ns")
    } else if ns < 1_000_000 {
        format!("{:.2}us", ns as f64 / 1_000.0)
    } else {
        format!("{:.2}ms", ns as f64 / 1_000_000.0)
    }
}

/// Populates `count` keys of `value_len` bytes in batches of 500, then checkpoints.
fn populate(exec: &Executor, store: &DiskStore, count: u64, value_len: usize) {
    let mut value: Vec<u8> = vec![0xAB; value_len];
    let mut i: u64 = 0;
    while i < count {
        let tx: DiskTransaction<'_> = store.begin();
        let end: u64 = (i + 500).min(count);
        for k in i..end {
            let key: [u8; 16] = make_key(k);
            value[0] = (k & 0xFF) as u8;
            exec.block_on(tx.set(&key, &value)).unwrap();
        }
        exec.block_on(tx.commit_with_durability(Durability::Deferred))
            .unwrap();
        i = end;
    }
    exec.block_on(store.checkpoint()).unwrap();
}

/// Runs a single-threaded timed loop and samples latencies.
fn bench_loop(name: &'static str, duration: Duration, mut op: impl FnMut()) -> BenchResult {
    // Warm up briefly before measuring.
    let warmup_end: Instant = Instant::now() + Duration::from_millis(50);
    while Instant::now() < warmup_end {
        op();
    }
    let mut latencies_ns: Vec<u64> = Vec::with_capacity(8192);
    let start: Instant = Instant::now();
    let deadline: Instant = start + duration;
    let mut ops: u64 = 0;
    while Instant::now() < deadline {
        // Sample latency every 16th op when throughput is high.
        if ops & 15 == 0 && latencies_ns.len() < 200_000 {
            let t0: Instant = Instant::now();
            op();
            latencies_ns.push(t0.elapsed().as_nanos() as u64);
        } else {
            op();
        }
        ops += 1;
    }
    BenchResult {
        name,
        ops,
        elapsed: start.elapsed(),
        latencies_ns,
    }
}

/// Runs a multi-threaded timed loop across `threads` worker threads.
fn bench_parallel<S, F>(
    name: &'static str,
    threads: usize,
    duration: Duration,
    make_state: impl Fn(usize) -> S + Sync,
    op: F,
) -> BenchResult
where
    S: Send,
    F: Fn(&Executor, &mut S) + Sync,
{
    let stop: AtomicBool = AtomicBool::new(false);
    let total_ops: AtomicU64 = AtomicU64::new(0);
    let start: Instant = Instant::now();
    let samples: Vec<Vec<u64>> = thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let stop: &AtomicBool = &stop;
                let total_ops: &AtomicU64 = &total_ops;
                let make_state = &make_state;
                let op = &op;
                scope.spawn(move || {
                    let exec: Executor = Executor::new();
                    let mut state: S = make_state(tid);
                    let mut local_ops: u64 = 0;
                    let mut lats: Vec<u64> = Vec::with_capacity(4096);
                    while !stop.load(Ordering::Relaxed) {
                        if local_ops & 31 == 0 && lats.len() < 50_000 {
                            let t0: Instant = Instant::now();
                            op(&exec, &mut state);
                            lats.push(t0.elapsed().as_nanos() as u64);
                        } else {
                            op(&exec, &mut state);
                        }
                        local_ops += 1;
                    }
                    total_ops.fetch_add(local_ops, Ordering::Relaxed);
                    lats
                })
            })
            .collect();
        thread::sleep(duration);
        stop.store(true, Ordering::Relaxed);
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    let elapsed: Duration = start.elapsed();
    let latencies_ns: Vec<u64> = samples.into_iter().flatten().collect();
    BenchResult {
        name,
        ops: total_ops.load(Ordering::Relaxed),
        elapsed,
        latencies_ns,
    }
}

/// Runs all benchmarks matching `filter`.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut duration: Duration = Duration::from_secs(1);
    let mut filter: Option<String> = None;
    let mut i: usize = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--secs" if i + 1 < args.len() => {
                let secs: f64 = args[i + 1].parse().expect("valid --secs number");
                duration = Duration::from_secs_f64(secs);
                i += 2;
            }
            "--bench" => {
                i += 1;
            }
            arg if !arg.starts_with('-') => {
                filter = Some(arg.to_string());
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    let matches = |name: &str| -> bool {
        filter
            .as_deref()
            .is_none_or(|pattern| name.contains(pattern))
    };

    println!(
        "{:<34} {:>10} {:>14} {:>10} {:>10} {:>10}",
        "benchmark", "ops", "throughput", "p50", "p95", "p99"
    );
    println!("{}", "-".repeat(94));

    let exec: Executor = Executor::new();

    // Shared 100k-key store for warm read, scan, and mixed benchmarks.
    let need_warm: bool = [
        "get_hit_warm",
        "get_miss_warm",
        "get_many_16_warm",
        "exists_warm",
        "scan_100_forward",
        "scan_100_reverse",
        "scan_keys_1000",
        "count_range_1000",
        "get_warm_1t",
        "get_warm_4t",
        "get_warm_8t",
    ]
    .iter()
    .any(|name| matches(name));

    if need_warm {
        let keys: u64 = 100_000;
        let path: TempPath = TempPath::new("warm_100k");
        let options: DiskOptions = DiskOptions {
            cache_bytes: 128 * 1024 * 1024,
            ..DiskOptions::default()
        };
        let store: DiskStore = exec
            .block_on(DiskStore::create_with(path.path(), options))
            .unwrap();
        populate(&exec, &store, keys, 100);

        if matches("get_hit_warm") {
            let mut rng: Rng = Rng::new(1);
            let mut buf: Vec<u8> = Vec::with_capacity(128);
            let mut res: BenchResult = bench_loop("get_hit_warm", duration, || {
                let key: [u8; 16] = make_key(rng.below(keys));
                let found: bool = exec.block_on(store.get_into(&key, &mut buf)).unwrap();
                black_box((found, buf.len()));
            });
            res.print();
        }

        if matches("get_miss_warm") {
            let mut rng: Rng = Rng::new(2);
            let mut buf: Vec<u8> = Vec::with_capacity(128);
            let mut res: BenchResult = bench_loop("get_miss_warm", duration, || {
                let key: [u8; 16] = make_missing_key(rng.below(keys));
                let found: bool = exec.block_on(store.get_into(&key, &mut buf)).unwrap();
                black_box(found);
            });
            res.print();
        }

        if matches("get_many_16_warm") {
            let mut rng: Rng = Rng::new(3);
            let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(16);
            let mut raw_keys: [[u8; 16]; 16] = [[0; 16]; 16];
            let mut res: BenchResult = bench_loop("get_many_16_warm", duration, || {
                for slot in &mut raw_keys {
                    *slot = make_key(rng.below(keys));
                }
                let refs: [&[u8]; 16] = raw_keys.each_ref().map(|k| k.as_slice());
                exec.block_on(store.get_many_into(&refs, &mut out)).unwrap();
                black_box(out.len());
            });
            res.print();
        }

        if matches("exists_warm") {
            let mut rng: Rng = Rng::new(4);
            let mut res: BenchResult = bench_loop("exists_warm", duration, || {
                let key: [u8; 16] = make_key(rng.below(keys));
                let found: bool = exec.block_on(store.exists(&key)).unwrap();
                black_box(found);
            });
            res.print();
        }

        if matches("scan_100_forward") {
            let mut rng: Rng = Rng::new(5);
            let mut entries: Vec<KeyValue> = Vec::with_capacity(100);
            let mut res: BenchResult = bench_loop("scan_100_forward", duration, || {
                let start: [u8; 16] = make_key(rng.below(keys - 100));
                exec.block_on(store.scan_into(
                    Bound::Included(&start),
                    Bound::Unbounded,
                    Direction::Forward,
                    100,
                    &mut entries,
                ))
                .unwrap();
                black_box(entries.len());
            });
            res.print();
        }

        if matches("scan_100_reverse") {
            let mut rng: Rng = Rng::new(6);
            let mut entries: Vec<KeyValue> = Vec::with_capacity(100);
            let mut res: BenchResult = bench_loop("scan_100_reverse", duration, || {
                let end: [u8; 16] = make_key(100 + rng.below(keys - 100));
                exec.block_on(store.scan_into(
                    Bound::Unbounded,
                    Bound::Included(&end),
                    Direction::Reverse,
                    100,
                    &mut entries,
                ))
                .unwrap();
                black_box(entries.len());
            });
            res.print();
        }

        if matches("scan_keys_1000") {
            let mut rng: Rng = Rng::new(7);
            let mut out_keys: Vec<Vec<u8>> = Vec::with_capacity(1000);
            let mut res: BenchResult = bench_loop("scan_keys_1000", duration, || {
                let start: [u8; 16] = make_key(rng.below(keys - 1000));
                exec.block_on(store.scan_keys_into(
                    Bound::Included(&start),
                    Bound::Unbounded,
                    Direction::Forward,
                    1000,
                    &mut out_keys,
                ))
                .unwrap();
                black_box(out_keys.len());
            });
            res.print();
        }

        if matches("count_range_1000") {
            let mut rng: Rng = Rng::new(8);
            let mut res: BenchResult = bench_loop("count_range_1000", duration, || {
                let lo: u64 = rng.below(keys - 1000);
                let start: [u8; 16] = make_key(lo);
                let end: [u8; 16] = make_key(lo + 1000);
                let count: u64 = exec
                    .block_on(store.count_range(Bound::Included(&start), Bound::Excluded(&end)))
                    .unwrap();
                black_box(count);
            });
            res.print();
        }

        for (label, threads) in [("get_warm_1t", 1), ("get_warm_4t", 4), ("get_warm_8t", 8)] {
            if matches(label) {
                let mut res: BenchResult = bench_parallel(
                    label,
                    threads,
                    duration,
                    |tid| (Rng::new(100 + tid as u64), Vec::<u8>::with_capacity(128)),
                    |ex, (rng, buf)| {
                        let key: [u8; 16] = make_key(rng.below(keys));
                        let found: bool = ex.block_on(store.get_into(&key, buf)).unwrap();
                        black_box(found);
                    },
                );
                res.print();
            }
        }

        exec.block_on(store.close()).unwrap();
    }

    // Cold cache reads exercising StdFile IoPool, page decoding, and LRU eviction.
    if matches("get_cold_small_cache") {
        let keys: u64 = 30_000;
        let path: TempPath = TempPath::new("cold_reads");
        let build_store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        populate(&exec, &build_store, keys, 256);
        exec.block_on(build_store.close()).unwrap();

        let small: DiskOptions = DiskOptions {
            cache_bytes: 512 * 1024,
            ..DiskOptions::default()
        };
        let store: DiskStore = exec
            .block_on(DiskStore::open_with(path.path(), small))
            .unwrap();
        let mut rng: Rng = Rng::new(9);
        let mut buf: Vec<u8> = Vec::with_capacity(256);
        let mut res: BenchResult = bench_loop("get_cold_small_cache", duration, || {
            let key: [u8; 16] = make_key(rng.below(keys));
            let found: bool = exec.block_on(store.get_into(&key, &mut buf)).unwrap();
            black_box((found, buf.len()));
        });
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // Sequential deferred writes.
    if matches("set_deferred_seq") {
        let path: TempPath = TempPath::new("set_deferred_seq");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        let mut seq: u64 = 0;
        let val: [u8; 100] = [0x55; 100];
        let mut res: BenchResult = bench_loop("set_deferred_seq", duration, || {
            let key: [u8; 16] = make_key(seq);
            seq += 1;
            let tx: DiskTransaction<'_> = store.begin();
            exec.block_on(tx.set(&key, &val)).unwrap();
            exec.block_on(tx.commit_with_durability(Durability::Deferred))
                .unwrap();
        });
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // Random deferred updates over 50k keys.
    if matches("set_deferred_rand") {
        let keys: u64 = 50_000;
        let path: TempPath = TempPath::new("set_deferred_rand");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        populate(&exec, &store, keys, 100);
        let mut rng: Rng = Rng::new(10);
        let val: [u8; 100] = [0x66; 100];
        let mut res: BenchResult = bench_loop("set_deferred_rand", duration, || {
            let key: [u8; 16] = make_key(rng.below(keys));
            let tx: DiskTransaction<'_> = store.begin();
            exec.block_on(tx.set(&key, &val)).unwrap();
            exec.block_on(tx.commit_with_durability(Durability::Deferred))
                .unwrap();
        });
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // Single-threaded durable writes (fsync bound).
    if matches("set_immediate_1t") {
        let path: TempPath = TempPath::new("set_immediate_1t");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        let mut seq: u64 = 0;
        let val: [u8; 100] = [0x77; 100];
        let mut res: BenchResult = bench_loop("set_immediate_1t", duration, || {
            let key: [u8; 16] = make_key(seq);
            seq += 1;
            exec.block_on(store.set(&key, &val)).unwrap();
        });
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // 8-thread concurrent durable writes measuring group commit.
    if matches("set_immediate_8t_group_commit") {
        let path: TempPath = TempPath::new("set_immediate_8t");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        let val: [u8; 100] = [0x88; 100];
        let mut res: BenchResult = bench_parallel(
            "set_immediate_8t_group_commit",
            8,
            duration,
            |tid| (tid as u64) << 40,
            |ex, counter| {
                let key: [u8; 16] = make_key(*counter);
                *counter += 1;
                ex.block_on(store.set(&key, &val)).unwrap();
            },
        );
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // 100-key batched transactions (deferred and immediate).
    for (label, durability) in [
        ("batch_tx_100_deferred", Durability::Deferred),
        ("batch_tx_100_immediate", Durability::Immediate),
    ] {
        if matches(label) {
            let path: TempPath = TempPath::new(label);
            let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
            let mut seq: u64 = 0;
            let val: [u8; 100] = [0x99; 100];
            let mut res: BenchResult = bench_loop(label, duration, || {
                let tx: DiskTransaction<'_> = store.begin();
                for _ in 0..100 {
                    let key: [u8; 16] = make_key(seq);
                    seq += 1;
                    exec.block_on(tx.set(&key, &val)).unwrap();
                }
                exec.block_on(tx.commit_with_durability(durability))
                    .unwrap();
            });
            res.print();
            exec.block_on(store.close()).unwrap();
        }
    }

    // Mixed 80% read / 20% deferred write workload across 8 threads.
    if matches("mixed_80r_20w_8t") {
        let keys: u64 = 50_000;
        let path: TempPath = TempPath::new("mixed_80r_20w_8t");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        populate(&exec, &store, keys, 100);
        let val: [u8; 100] = [0xAA; 100];
        let mut res: BenchResult = bench_parallel(
            "mixed_80r_20w_8t",
            8,
            duration,
            |tid| (Rng::new(200 + tid as u64), Vec::<u8>::with_capacity(128)),
            |ex, (rng, buf)| {
                let key: [u8; 16] = make_key(rng.below(keys));
                if rng.below(5) == 0 {
                    let tx: DiskTransaction<'_> = store.begin();
                    ex.block_on(tx.set(&key, &val)).unwrap();
                    ex.block_on(tx.commit_with_durability(Durability::Deferred))
                        .unwrap();
                } else {
                    let found: bool = ex.block_on(store.get_into(&key, buf)).unwrap();
                    black_box(found);
                }
            },
        );
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // Contended read-modify-write transactions across 4 threads over 16 hot counters.
    if matches("transact_contended_4t") {
        let path: TempPath = TempPath::new("transact_contended_4t");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        for c in 0..16u64 {
            exec.block_on(store.set(&make_key(c), &0u64.to_be_bytes()))
                .unwrap();
        }
        let mut res: BenchResult = bench_parallel(
            "transact_contended_4t",
            4,
            duration,
            |tid| Rng::new(300 + tid as u64),
            |ex, rng| {
                let key: [u8; 16] = make_key(rng.below(16));
                let options = kvio::transact::TransactOptions {
                    durability: Durability::Deferred,
                    ..kvio::transact::TransactOptions::default()
                };
                let next: u64 = ex
                    .block_on(store.transact_with(options, async |tx| {
                        let raw: Vec<u8> = tx.get(&key).await?.unwrap();
                        let v: u64 = u64::from_be_bytes(raw.try_into().unwrap()) + 1;
                        tx.set(&key, &v.to_be_bytes()).await?;
                        Ok(v)
                    }))
                    .unwrap();
                black_box(next);
            },
        );
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // Checkpoint latency for 10,000 dirty keys.
    if matches("checkpoint_10k_dirty") {
        let path: TempPath = TempPath::new("checkpoint_10k_dirty");
        let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
        let val: [u8; 100] = [0xBB; 100];
        let mut lats: Vec<u64> = Vec::default();
        let mut total_elapsed: Duration = Duration::ZERO;
        for round in 0..5u64 {
            let base: u64 = round * 10_000;
            for chunk in 0..20u64 {
                let tx: DiskTransaction<'_> = store.begin();
                for k in (base + chunk * 500)..(base + (chunk + 1) * 500) {
                    exec.block_on(tx.set(&make_key(k), &val)).unwrap();
                }
                exec.block_on(tx.commit_with_durability(Durability::Deferred))
                    .unwrap();
            }
            let t0: Instant = Instant::now();
            exec.block_on(store.checkpoint()).unwrap();
            let dt: Duration = t0.elapsed();
            total_elapsed += dt;
            lats.push(dt.as_nanos() as u64);
        }
        let mut res: BenchResult = BenchResult {
            name: "checkpoint_10k_dirty",
            ops: lats.len() as u64,
            elapsed: total_elapsed,
            latencies_ns: lats,
        };
        res.print();
        exec.block_on(store.close()).unwrap();
    }

    // WAL replay latency for 10,000 logged commits on open.
    if matches("open_replay_10k") {
        let mut lats: Vec<u64> = Vec::default();
        let mut total_elapsed: Duration = Duration::ZERO;
        let val: [u8; 100] = [0xCC; 100];
        for iter in 0..5u64 {
            let path: TempPath = TempPath::new(&format!("open_replay_10k_{iter}"));
            let store: DiskStore = exec.block_on(DiskStore::create(path.path())).unwrap();
            for k in 0..10_000u64 {
                let tx: DiskTransaction<'_> = store.begin();
                exec.block_on(tx.set(&make_key(k), &val)).unwrap();
                exec.block_on(tx.commit_with_durability(Durability::Deferred))
                    .unwrap();
            }
            exec.block_on(store.sync()).unwrap();
            drop(store);
            let t0: Instant = Instant::now();
            let reopened: DiskStore = exec.block_on(DiskStore::open(path.path())).unwrap();
            let dt: Duration = t0.elapsed();
            total_elapsed += dt;
            lats.push(dt.as_nanos() as u64);
            exec.block_on(reopened.close()).unwrap();
        }
        let mut res: BenchResult = BenchResult {
            name: "open_replay_10k",
            ops: lats.len() as u64,
            elapsed: total_elapsed,
            latencies_ns: lats,
        };
        res.print();
    }

    // Online backup latency for 50,000 keys.
    if matches("backup_50k") {
        let src: TempPath = TempPath::new("backup_50k_src");
        let store: DiskStore = exec.block_on(DiskStore::create(src.path())).unwrap();
        populate(&exec, &store, 50_000, 100);
        let mut lats: Vec<u64> = Vec::default();
        let mut total_elapsed: Duration = Duration::ZERO;
        for iter in 0..3u64 {
            let dst: TempPath = TempPath::new(&format!("backup_50k_dst_{iter}"));
            let t0: Instant = Instant::now();
            let seq: u64 = exec.block_on(store.backup(dst.path())).unwrap();
            let dt: Duration = t0.elapsed();
            black_box(seq);
            total_elapsed += dt;
            lats.push(dt.as_nanos() as u64);
        }
        let mut res: BenchResult = BenchResult {
            name: "backup_50k",
            ops: lats.len() as u64,
            elapsed: total_elapsed,
            latencies_ns: lats,
        };
        res.print();
        exec.block_on(store.close()).unwrap();
    }
}
