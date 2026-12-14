mod common;

use common::{Executor, Rng, TempPath};
use kvio::disk::{DiskOptions, DiskStats, DiskStore, DiskTransaction};
use kvio::transact::{Durability, Transaction};
use kvio::{Delete, Direction, Get, Scan, Set, Store};
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The settings of a scale run, from its arguments.
struct Settings {
    keys: u64,
    value_len: usize,
    cache_bytes: usize,
    secs: Duration,
    soak: Duration,
    interval: Duration,
    readers: usize,
    writers: usize,
    dir: Option<PathBuf>,
}

/// The counters of a phase, which its threads add to.
#[derive(Default)]
struct Counters {
    reads: AtomicU64,
    writes: AtomicU64,
    checkpoints: AtomicU64,
    checkpoint_nanos: AtomicU64,
    longest_checkpoint_nanos: AtomicU64,
    samples: Mutex<Vec<u64>>,
}

/// The number of keys set in each commit of the load.
const LOAD_BATCH: u64 = 1000;

/// The keys of a scan.
const SCAN_LEN: usize = 100;

/// Gets the key of the `number`, spread across the key space so loads and writes are random.
fn key(number: u64) -> [u8; 16] {
    let mut key: [u8; 16] = *b"user/00000000000";
    key[8..16].copy_from_slice(&number.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
    key
}

/// Marks the `value` with the `number`, so each key has its own value.
fn mark(value: &mut [u8], number: u64) {
    value[..8].copy_from_slice(&number.to_le_bytes());
}

/// Formats the `bytes` as mebibytes.
fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// Formats the `nanos` as a duration.
fn duration(nanos: u64) -> String {
    match nanos {
        0..1_000 => format!("{nanos}ns"),
        1_000..1_000_000 => format!("{:.2}us", nanos as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.2}ms", nanos as f64 / 1e6),
        _ => format!("{:.2}s", nanos as f64 / 1e9),
    }
}

/// Gets the p50, p99 and p999 of the `samples`, which it sorts.
fn percentiles(samples: &mut [u64]) -> String {
    if samples.is_empty() {
        return "-".to_string();
    }
    samples.sort_unstable();
    let at = |fraction: f64| duration(samples[((samples.len() - 1) as f64 * fraction) as usize]);
    format!("p50 {} p99 {} p999 {}", at(0.5), at(0.99), at(0.999))
}

/// Prints the file's sizes of the `stats`.
fn print_stats(stats: &DiskStats) {
    println!(
        "  file {}, free {}, log {}, cache {}",
        mib(stats.file_bytes),
        mib(stats.free_bytes),
        mib(stats.log_bytes),
        mib(stats.cache_bytes as u64)
    );
}

/// Parses the settings from the arguments, or gives `None` without `--keys`.
fn settings() -> Option<Settings> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| -> Option<&str> {
        let index: usize = args.iter().position(|arg| arg == name)?;
        args.get(index + 1).map(String::as_str)
    };
    let number = |name: &str, default: f64| -> f64 {
        value(name).map_or(default, |text| text.parse().expect("a number"))
    };
    let keys: u64 = value("--keys")?.parse().expect("a number of keys");
    Some(Settings {
        keys,
        value_len: number("--value-len", 100.0) as usize,
        cache_bytes: number("--cache-mib", 64.0) as usize * 1024 * 1024,
        secs: Duration::from_secs_f64(number("--secs", 10.0)),
        soak: Duration::from_secs_f64(number("--soak-secs", 60.0)),
        interval: Duration::from_secs_f64(number("--interval-secs", 10.0)),
        readers: number("--readers", 4.0) as usize,
        writers: number("--writers", 2.0) as usize,
        dir: value("--dir").map(PathBuf::from),
    })
}

/// Writes a checkpoint each time the log is as long as the options set, and times each one.
fn checkpoints(store: &DiskStore, log_bytes: u64, stop: &AtomicBool, counters: &Counters) {
    let exec: Executor = Executor::new();
    while !stop.load(Ordering::Relaxed) {
        if store.stats().log_bytes < log_bytes {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let start: Instant = Instant::now();
        exec.block_on(store.checkpoint()).unwrap();
        let nanos: u64 = start.elapsed().as_nanos() as u64;
        counters.checkpoints.fetch_add(1, Ordering::Relaxed);
        counters
            .checkpoint_nanos
            .fetch_add(nanos, Ordering::Relaxed);
        counters
            .longest_checkpoint_nanos
            .fetch_max(nanos, Ordering::Relaxed);
    }
}

/// Loads the keys of the `settings` in random order, in commits of [LOAD_BATCH] keys.
fn load(store: &DiskStore, settings: &Settings) {
    let exec: Executor = Executor::new();
    let mut value: Vec<u8> = vec![0xAB; settings.value_len.max(8)];
    let start: Instant = Instant::now();
    let mut next_report: Instant = start + settings.interval;
    for first in (0..settings.keys).step_by(LOAD_BATCH as usize) {
        let transaction: DiskTransaction<'_> = store.begin();
        for number in first..(first + LOAD_BATCH).min(settings.keys) {
            mark(&mut value, number);
            exec.block_on(transaction.set(&key(number), &value))
                .unwrap();
        }
        let commit = transaction.commit_with_durability(Durability::Deferred);
        exec.block_on(commit).unwrap();
        if Instant::now() >= next_report {
            next_report += settings.interval;
            let secs: f64 = start.elapsed().as_secs_f64();
            println!(
                "  {:>6.0}s {:>10} keys {:>10.0} keys/s",
                secs,
                first,
                first as f64 / secs
            );
        }
    }
    let secs: f64 = start.elapsed().as_secs_f64();
    let rate: f64 = settings.keys as f64 / secs;
    println!(
        "  loaded {} keys in {secs:.1}s, {rate:.0} keys/s",
        settings.keys
    );
    let start: Instant = Instant::now();
    exec.block_on(store.checkpoint()).unwrap();
    println!("  checkpoint after the load took {:?}", start.elapsed());
}

/// Reads random keys on the `readers` threads until the `stop`.
fn read(
    store: &DiskStore,
    settings: &Settings,
    readers: usize,
    stop: &AtomicBool,
    counters: &Counters,
) {
    thread::scope(|scope| {
        for reader in 0..readers {
            scope.spawn(move || {
                let exec: Executor = Executor::new();
                let mut rng: Rng = Rng::new(0x5EED + reader as u64);
                let mut reads: u64 = 0;
                while !stop.load(Ordering::Relaxed) {
                    let key: [u8; 16] = key(rng.below(settings.keys));
                    let start: Instant = Instant::now();
                    let _ = exec.block_on(store.get(&key)).unwrap();
                    if reads.is_multiple_of(32) {
                        let nanos: u64 = start.elapsed().as_nanos() as u64;
                        counters.samples.lock().unwrap().push(nanos);
                    }
                    reads += 1;
                    counters.reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
}

/// Sets and deletes random keys on the `writers` threads until the `stop`.
///
/// # Note
/// - Four in five writes set a key, and one in five deletes one.
fn write(store: &DiskStore, settings: &Settings, stop: &AtomicBool, counters: &Counters) {
    thread::scope(|scope| {
        for writer in 0..settings.writers {
            scope.spawn(move || {
                let exec: Executor = Executor::new();
                let mut rng: Rng = Rng::new(0xC0FFEE + writer as u64);
                let mut value: Vec<u8> = vec![0xCD; settings.value_len.max(8)];
                while !stop.load(Ordering::Relaxed) {
                    let number: u64 = rng.below(settings.keys);
                    let transaction: DiskTransaction<'_> = store.begin();
                    if rng.below(5) == 0 {
                        exec.block_on(transaction.delete(&key(number))).unwrap();
                    } else {
                        mark(&mut value, number);
                        exec.block_on(transaction.set(&key(number), &value))
                            .unwrap();
                    }
                    let commit = transaction.commit_with_durability(Durability::Deferred);
                    if exec.block_on(commit).is_ok() {
                        counters.writes.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
}

/// Reads random keys for the seconds of the `settings`, beside no writes.
fn read_phase(store: &DiskStore, settings: &Settings) {
    let (stop, counters): (AtomicBool, Counters) = (AtomicBool::new(false), Counters::default());
    thread::scope(|scope| {
        scope.spawn(|| read(store, settings, settings.readers, &stop, &counters));
        thread::sleep(settings.secs);
        stop.store(true, Ordering::Relaxed);
    });
    let rate: f64 = counters.reads.load(Ordering::Relaxed) as f64 / settings.secs.as_secs_f64();
    let mut samples: Vec<u64> = counters.samples.into_inner().unwrap();
    println!("  {rate:.0} reads/s, {}", percentiles(&mut samples));
}

/// Scans [SCAN_LEN] keys from random keys on one thread for the seconds of the `settings`.
fn scan_phase(store: &DiskStore, settings: &Settings) {
    let exec: Executor = Executor::new();
    let mut rng: Rng = Rng::new(0x5CA7);
    let mut samples: Vec<u64> = Vec::default();
    let start: Instant = Instant::now();
    let mut scans: u64 = 0;
    while start.elapsed() < settings.secs {
        let from: [u8; 16] = key(rng.below(settings.keys));
        let begin: Instant = Instant::now();
        let (low, high): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Included(&from), Bound::Unbounded);
        let entries = exec.block_on(store.scan(low, high, Direction::Forward, SCAN_LEN));
        assert!(entries.unwrap().len() <= SCAN_LEN);
        samples.push(begin.elapsed().as_nanos() as u64);
        scans += 1;
    }
    let rate: f64 = scans as f64 / start.elapsed().as_secs_f64();
    println!("  {rate:.0} scans/s, {}", percentiles(&mut samples));
}

/// Prints the line of an interval of the soak, since the `last` counts of reads and writes.
fn print_interval(
    store: &DiskStore,
    start: Instant,
    counters: &Counters,
    last: &mut (u64, u64, u64),
) {
    let (reads, writes, checkpoints): (u64, u64, u64) = (
        counters.reads.load(Ordering::Relaxed),
        counters.writes.load(Ordering::Relaxed),
        counters.checkpoints.load(Ordering::Relaxed),
    );
    let mut samples: Vec<u64> = std::mem::take(&mut *counters.samples.lock().unwrap());
    let longest: u64 = counters.longest_checkpoint_nanos.swap(0, Ordering::Relaxed);
    let stats: DiskStats = store.stats();
    println!(
        "  {:>5.0}s writes {:>8} reads {:>8} ({}) checkpoints {} (longest {})",
        start.elapsed().as_secs_f64(),
        writes - last.1,
        reads - last.0,
        percentiles(&mut samples),
        checkpoints - last.2,
        duration(longest)
    );
    print_stats(&stats);
    *last = (reads, writes, checkpoints);
}

/// Sets, deletes and reads random keys beside the checkpoints and the background compaction.
fn soak_phase(store: &DiskStore, settings: &Settings, log_bytes: u64) {
    let (stop, counters): (AtomicBool, Counters) = (AtomicBool::new(false), Counters::default());
    let start: Instant = Instant::now();
    let compaction = thread::scope(|scope| {
        let compaction = scope.spawn(|| Executor::new().block_on(store.run_compaction()));
        scope.spawn(|| checkpoints(store, log_bytes, &stop, &counters));
        scope.spawn(|| read(store, settings, settings.readers, &stop, &counters));
        scope.spawn(|| write(store, settings, &stop, &counters));
        let mut last: (u64, u64, u64) = (0, 0, 0);
        while start.elapsed() < settings.soak {
            thread::sleep(
                settings
                    .interval
                    .min(settings.soak.saturating_sub(start.elapsed())),
            );
            print_interval(store, start, &counters, &mut last);
        }
        stop.store(true, Ordering::Relaxed);
        store.stop_compaction();
        compaction.join().unwrap()
    });
    compaction.unwrap();
    let checkpoints: u64 = counters.checkpoints.load(Ordering::Relaxed).max(1);
    let mean: u64 = counters.checkpoint_nanos.load(Ordering::Relaxed) / checkpoints;
    println!("  mean checkpoint {}", duration(mean));
}

/// Runs the phases of a scale run with the `settings`.
fn run(settings: &Settings) {
    let options: DiskOptions = DiskOptions {
        cache_bytes: settings.cache_bytes,
        ..DiskOptions::default()
    };
    let path: TempPath = match &settings.dir {
        Some(dir) => TempPath::in_dir(dir, "scale"),
        None => TempPath::new("scale"),
    };
    let exec: Executor = Executor::new();
    let store: DiskStore = exec
        .block_on(DiskStore::create_with(path.path(), options))
        .unwrap();
    let log_bytes: u64 = options.checkpoint_log_bytes;

    println!("load");
    let stop: AtomicBool = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| checkpoints(&store, log_bytes, &stop, &Counters::default()));
        load(&store, settings);
        stop.store(true, Ordering::Relaxed);
    });
    print_stats(&store.stats());
    println!("random reads on {} threads", settings.readers);
    read_phase(&store, settings);
    println!("scans of {SCAN_LEN} keys");
    scan_phase(&store, settings);
    println!(
        "soak with {} writers and {} readers",
        settings.writers, settings.readers
    );
    soak_phase(&store, settings, log_bytes);

    println!("compact");
    let start: Instant = Instant::now();
    exec.block_on(store.compact()).unwrap();
    println!("  took {:?}", start.elapsed());
    print_stats(&store.stats());
    println!("verify");
    let start: Instant = Instant::now();
    exec.block_on(store.verify()).unwrap();
    println!("  took {:?}", start.elapsed());
    exec.block_on(store.close()).unwrap();
}

/// Runs a scale run if the arguments name a number of keys.
fn main() {
    let Some(settings) = settings() else {
        println!(
            "disk_scale runs only with --keys, as in: cargo bench --bench disk_scale -- --keys 5000000"
        );
        println!("  --value-len 100 --cache-mib 64 --secs 10 --soak-secs 60 --interval-secs 10");
        println!("  --readers 4 --writers 2 --dir <a folder for the store's file>");
        return;
    };
    println!(
        "{} keys of {} bytes, {} of cache",
        settings.keys,
        settings.value_len,
        mib(settings.cache_bytes as u64)
    );
    run(&settings);
}
