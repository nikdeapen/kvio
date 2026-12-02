use crate::disk::{
    BlockBuf, DiskStore, DiskTransaction, FaultFile, MemoryFile, StoreFile, StoreHeader,
};
use crate::store::suite::block_on;
use crate::transact::{Durability, Transaction};
use crate::{Delete, DeleteRange, Direction, Error, KeyValue, Scan, Set, SetStamped, Store};
use std::ops::{Bound, Range};

/// The number of commits of a run.
const COMMITS: u64 = 24;

/// The seeds of the crashes of each staged op. See [FaultFile::crash].
const SEEDS: Range<u64> = 0..12;

/// The value length at which the record of a commit that only sets a one-byte key fills a block.
const BLOCK_VALUE: usize = BlockBuf::BLOCK_SIZE - 54;

/// Gets every entry of the `store`.
fn entries(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Opens the store in the `file`.
fn open(file: &FaultFile) -> Result<DiskStore, Error> {
    block_on(DiskStore::open_in(StoreFile::Fault(file.clone())))
}

/// Writes the keys of the commit with the `number` in the `transaction`.
///
/// # Note
/// - Some records fill a block, so the next record of their flush starts a block.
fn write(transaction: &DiskTransaction<'_>, number: u64) {
    let key: [u8; 1] = [b'a' + (number % 5) as u8];
    if number % 6 == 2 {
        assert_eq!(block_on(transaction.set(&key, &[1; BLOCK_VALUE])), Ok(()));
        return;
    }
    let value: Vec<u8> = vec![number as u8; (number as usize * 997) % 9000];
    assert_eq!(block_on(transaction.set(&key, &value)), Ok(()));
    if number % 4 == 3 {
        let deleted: [u8; 1] = [b'a' + (number % 3) as u8];
        assert_eq!(block_on(transaction.delete(&deleted)), Ok(()));
    }
    if number % 7 == 6 {
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) =
            (Bound::Included(b"b"), Bound::Excluded(b"d"));
        assert_eq!(block_on(transaction.delete_range(start, end)), Ok(()));
    }
    if number % 5 == 1 {
        let suffix: [u8; 1] = [number as u8];
        let stamped = transaction.set_stamped(b"s", &suffix, b"stamped");
        assert_eq!(block_on(stamped), Ok(()));
    }
}

/// Makes the commit with the `number` in the `store`, and gives whether it is durable.
fn commit(store: &DiskStore, number: u64) -> bool {
    let transaction: DiskTransaction<'_> = store.begin();
    write(&transaction, number);
    let immediate: bool = number % 3 != 2;
    let durability: Durability = match immediate {
        true => Durability::Immediate,
        false => Durability::Deferred,
    };
    assert!(block_on(transaction.commit_with_durability(durability)).is_ok());
    immediate
}

/// Syncs, or reopens, the `store` in the `file` after the commit with the `number`.
///
/// # Note
/// - It gives the store, and whether it synced.
/// - One reopen drops the store, so the open replays the log and writes an image.
/// - Another reopen closes the store, so the open only reads the image.
fn after_commit(store: DiskStore, file: &FaultFile, number: u64) -> (DiskStore, bool) {
    if number == COMMITS / 3 {
        assert_eq!(block_on(store.sync()), Ok(()));
        drop(store);
        return (open(file).unwrap(), true);
    }
    if number == COMMITS / 2 {
        assert_eq!(block_on(store.close()), Ok(()));
        return (open(file).unwrap(), true);
    }
    let synced: bool = number % 8 == 7;
    if synced {
        assert_eq!(block_on(store.sync()), Ok(()));
    }
    (store, synced)
}

/// Runs the commits on a store in the `file`.
///
/// # Note
/// - It gives the entries after each number of commits, from none on.
/// - It also gives the number of commits that were durable before the `crash` op, if the store was.
fn run(file: &FaultFile, crash: u64) -> (Vec<Vec<KeyValue>>, Option<u64>) {
    let created = DiskStore::create_in(StoreFile::Fault(file.clone()));
    let mut store: DiskStore = block_on(created).unwrap();
    let mut states: Vec<Vec<KeyValue>> = vec![Vec::default()];
    let mut durable: Option<u64> = (file.ops() <= crash).then_some(0);
    for number in 0..COMMITS {
        let immediate: bool = commit(&store, number);
        states.push(entries(&store));
        let synced: bool;
        (store, synced) = after_commit(store, file, number);
        if (immediate || synced) && file.ops() <= crash {
            durable = Some(store.sequence());
        }
    }
    (states, durable)
}

/// Checks that the `crashed` file has a store with the entries after some number of commits.
///
/// # Note
/// - The number is at least the `durable` commits. There can be no store if it isn't durable.
fn check(crashed: MemoryFile, states: &[Vec<KeyValue>], durable: Option<u64>, case: &str) {
    let file: FaultFile = FaultFile::over(crashed);
    let store: DiskStore = match open(&file) {
        Err(Error::UnknownFormat) if durable.is_none() => return,
        opened => opened.unwrap(),
    };
    let sequence: u64 = store.sequence();
    assert!(
        sequence >= durable.unwrap_or(0),
        "{case}, sequence: {sequence}"
    );
    assert_eq!(entries(&store), states[sequence as usize], "{case}");
    check_goes_on(store, &file, case);
}

/// Checks that the `store` in the `file` goes on after a crash, through another crash.
///
/// # Note
/// - The second crash comes before the sync of a new commit, and keeps its write.
/// - It must not bring back a commit that the first crash dropped.
fn check_goes_on(store: DiskStore, file: &FaultFile, case: &str) {
    let mut expected: Vec<KeyValue> = entries(&store);
    file.crash_before(file.ops() + 1, 1);
    assert_eq!(block_on(store.set(b"after", b"crash")), Ok(()));
    let sequence: u64 = store.sequence();
    drop(store);
    let crashed: FaultFile = FaultFile::over(file.take_crashed().unwrap());
    let store: DiskStore = open(&crashed).unwrap();
    expected.push((b"after".to_vec(), b"crash".to_vec()));
    expected.sort();
    assert_eq!(store.sequence(), sequence, "{case}");
    assert_eq!(entries(&store), expected, "{case}");
}

/// Checks that a crash at each op of the open of the `crashed` file keeps the store it opens.
///
/// # Note
/// - An open after a crash writes an image, so a crash can come in the middle of it.
fn check_crashed_opens(crashed: MemoryFile, case: &str) {
    let file: FaultFile = FaultFile::over(crashed);
    let copy: FaultFile = FaultFile::over(file.crash(0));
    let store: DiskStore = match open(&copy) {
        Err(Error::UnknownFormat) => return,
        opened => opened.unwrap(),
    };
    let expected: (u64, Vec<KeyValue>) = (store.sequence(), entries(&store));
    for op in 0..copy.ops() {
        for seed in SEEDS {
            let copy: FaultFile = FaultFile::over(file.crash(0));
            copy.crash_before(op, seed);
            drop(open(&copy).unwrap());
            let crashed: FaultFile = FaultFile::over(copy.take_crashed().unwrap());
            let store: DiskStore = open(&crashed).unwrap();
            let opened: (u64, Vec<KeyValue>) = (store.sequence(), entries(&store));
            assert_eq!(opened, expected, "{case}, op: {op}, seed: {seed}");
        }
    }
}

/// Counts the writes and syncs of a run without a crash.
fn ops_of_a_run() -> u64 {
    let file: FaultFile = FaultFile::new();
    run(&file, u64::MAX);
    file.ops()
}

#[test]
fn crash_before_each_write_and_sync() {
    let ops: u64 = ops_of_a_run();
    assert!(ops > COMMITS);
    for crash in 0..ops {
        for seed in SEEDS {
            let file: FaultFile = FaultFile::new();
            file.crash_before(crash, seed);
            let (states, durable): (Vec<Vec<KeyValue>>, Option<u64>) = run(&file, crash);
            let crashed: MemoryFile = file.take_crashed().unwrap();
            check(
                crashed,
                &states,
                durable,
                &format!("crash: {crash}, seed: {seed}"),
            );
        }
    }
}

#[test]
fn crash_while_opening_after_a_crash() {
    for crash in 0..ops_of_a_run() {
        for seed in 0..4 {
            let file: FaultFile = FaultFile::new();
            file.crash_before(crash, seed);
            run(&file, crash);
            let crashed: MemoryFile = file.take_crashed().unwrap();
            check_crashed_opens(crashed, &format!("crash: {crash}, seed: {seed}"));
        }
    }
}

#[test]
fn crash_after_every_op() {
    for seed in SEEDS {
        let file: FaultFile = FaultFile::new();
        let (states, durable): (Vec<Vec<KeyValue>>, Option<u64>) = run(&file, u64::MAX);
        assert_eq!(durable, Some(COMMITS));
        check(file.crash(seed), &states, durable, &format!("seed: {seed}"));
    }
}

#[test]
fn block_value_fills_a_block() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    assert_eq!(block_on(store.set(b"k", &[1; BLOCK_VALUE])), Ok(()));
    assert_eq!(block_on(store.set(b"k", &[1; BLOCK_VALUE + 1])), Ok(()));
    let blocks: u64 = block_on(crate::disk::BlockFile::blocks(&file)).unwrap();
    assert_eq!(blocks, StoreHeader::END + 1 + 1 + 2);
}
