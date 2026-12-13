use crate::disk::{
    BlockBuf, BlockChain, BlockFile, BlockId, DiskOptions, DiskStore, DiskTransaction, FaultFile,
    FreeMap, LogRecord, LogSegment, MapParts, MemoryFile, Page, StoreFile, StoreHeader, Tree,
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
const BLOCK_VALUE: usize = BlockBuf::BLOCK_SIZE - 54 - LogRecord::FLUSH_HEADER_LEN;

/// The bytes of records of a log segment.
const SEGMENT_LEN: usize = LogSegment::RECORD_BLOCKS as usize * BlockBuf::BLOCK_SIZE;

/// The value length and durability of each commit of a run across log segments.
///
/// # Note
/// - The first two commits fill the first segment. So the third one starts the second segment.
/// - Then a checkpoint frees the first segment.
/// - The next two commits are flushed together, and the second one crosses into the third segment.
/// - That reserves the freed segment as the fourth one. The last commit crosses into it.
const ACROSS_SEGMENTS: [(usize, Durability); 6] = [
    (0, Durability::Immediate),
    (
        SEGMENT_LEN - BlockBuf::BLOCK_SIZE - 54 - LogRecord::FLUSH_HEADER_LEN,
        Durability::Immediate,
    ),
    (0, Durability::Immediate),
    (SEGMENT_LEN / 2, Durability::Deferred),
    (SEGMENT_LEN / 2, Durability::Immediate),
    (SEGMENT_LEN, Durability::Immediate),
];

/// The number of the commit of [ACROSS_SEGMENTS] that a checkpoint comes after.
const ACROSS_CHECKPOINT: u64 = 2;

/// The number of keys that the first commit of a run of [run_tree] sets.
const TREE_KEYS: u64 = 300;

/// The number of commits of a run of [run_tree].
const TREE_COMMITS: u64 = 6;

/// The number of keys with a large value that the store of a [fragmented] file starts with.
const PARTS_KEYS: u64 = 1000;

/// The number of commits of a run of [run_parts].
const PARTS_COMMITS: u64 = 4;

/// Gets every entry of the `store`.
fn entries(store: &DiskStore) -> Vec<KeyValue> {
    let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
    block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
}

/// Opens the store in the `file`, once its map of the free blocks checks out.
fn open(file: &FaultFile) -> Result<DiskStore, Error> {
    open_with(file, DiskOptions::default())
}

/// Opens the store in the `file` with the `options`, once its map of the free blocks checks out.
fn open_with(file: &FaultFile, options: DiskOptions) -> Result<DiskStore, Error> {
    check_map(file);
    block_on(DiskStore::open_in_with(
        StoreFile::Fault(file.clone()),
        options,
    ))
}

/// Checks that the map of the free blocks of the `file` has each block that its tree doesn't.
///
/// # Note
/// - A file without a header has nothing to check.
fn check_map(file: &FaultFile) {
    let Ok(header) = block_on(StoreHeader::read(file)) else {
        return;
    };
    let map: FreeMap = block_on(FreeMap::read(file, header.map)).unwrap();
    let read = Tree::read_all(file, header.root, header.sequence);
    let tree: Tree = block_on(read).unwrap();
    map.assert_partition(tree.held_blocks());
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

/// Syncs, checkpoints, or reopens, the `store` in the `file` after the commit with the `number`.
///
/// # Note
/// - Calls `mark` with the sequence number once commits become durable.
/// - Each checkpoint comes after a deferred commit, so its log starts before the commit's record.
/// - One reopen drops the store, so the open replays the log and writes a checkpoint.
/// - Another reopen closes the store, so the open only reads the tree.
fn after_commit(
    store: DiskStore,
    file: &FaultFile,
    number: u64,
    mark: &mut dyn FnMut(u64),
) -> DiskStore {
    if number % 6 == 5 {
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        mark(store.sequence());
        return store;
    }
    if number == COMMITS / 3 {
        assert_eq!(block_on(store.sync()), Ok(()));
        mark(store.sequence());
        drop(store);
        return open(file).unwrap();
    }
    if number == COMMITS / 2 {
        let sequence: u64 = store.sequence();
        assert_eq!(block_on(store.close()), Ok(()));
        mark(sequence);
        return open(file).unwrap();
    }
    if number % 8 == 7 {
        assert_eq!(block_on(store.sync()), Ok(()));
        mark(store.sequence());
    }
    store
}

/// Runs the commits on a store in the `file`.
///
/// # Note
/// - It gives the entries after each number of commits, from none on.
/// - It also gives the number of commits that were durable before the `crash` op, if the store was.
fn run(file: &FaultFile, crash: u64) -> (Vec<Vec<KeyValue>>, Option<u64>) {
    run_commits(
        file,
        crash,
        (COMMITS, DiskOptions::default()),
        |store, number, mark| {
            if commit(&store, number) {
                mark(store.sequence());
            }
            after_commit(store, file, number, mark)
        },
    )
}

/// Runs the commits of [ACROSS_SEGMENTS] on a store in the `file`.
///
/// # Note
/// - It gives what [run] gives.
fn run_across_segments(file: &FaultFile, crash: u64) -> (Vec<Vec<KeyValue>>, Option<u64>) {
    let commits: u64 = ACROSS_SEGMENTS.len() as u64;
    let options: DiskOptions = DiskOptions::default();
    run_commits(file, crash, (commits, options), |store, number, mark| {
        let (len, durability): (usize, Durability) = ACROSS_SEGMENTS[number as usize];
        let transaction: DiskTransaction<'_> = store.begin();
        let key: [u8; 1] = [b'a' + (number % 2) as u8];
        let value: Vec<u8> = vec![number as u8; len];
        assert_eq!(block_on(transaction.set(&key, &value)), Ok(()));
        assert!(block_on(transaction.commit_with_durability(durability)).is_ok());
        if durability == Durability::Immediate {
            mark(store.sequence());
        }
        if number == ACROSS_CHECKPOINT {
            assert_eq!(block_on(store.checkpoint()), Ok(()));
            mark(store.sequence());
        }
        store
    })
}

/// Writes the keys of the commit with the `number` of a run of [run_tree] in the `transaction`.
///
/// # Note
/// - The first commit sets every key. Each other one sets or deletes a few keys across them.
fn write_tree(transaction: &DiskTransaction<'_>, number: u64) {
    let keys: Vec<u64> = match number {
        0 => (0..TREE_KEYS).collect(),
        _ => (0..4)
            .map(|at| (at * 71 + number * 13) % TREE_KEYS)
            .collect(),
    };
    for key in keys {
        let key: [u8; 8] = key.to_be_bytes();
        let written: Result<(), Error> = match number % 3 {
            2 => block_on(transaction.delete(&key)),
            _ => block_on(transaction.set(&key, &[number as u8; 100])),
        };
        assert_eq!(written, Ok(()));
    }
}

/// Runs the commits of a store in the `file`, whose tree has more than one level.
///
/// # Note
/// - The store has the `options`.
/// - A checkpoint comes after each even commit. The store is closed and opened after the third.
/// - It gives what [run] gives.
fn run_tree(
    file: &FaultFile,
    crash: u64,
    options: DiskOptions,
) -> (Vec<Vec<KeyValue>>, Option<u64>) {
    run_commits(
        file,
        crash,
        (TREE_COMMITS, options),
        |store, number, mark| {
            let transaction: DiskTransaction<'_> = store.begin();
            write_tree(&transaction, number);
            assert!(block_on(transaction.commit()).is_ok());
            mark(store.sequence());
            if number % 2 == 0 {
                assert_eq!(block_on(store.checkpoint()), Ok(()));
            }
            if number == 3 {
                assert_eq!(block_on(store.close()), Ok(()));
                return open_with(file, options).unwrap();
            }
            store
        },
    )
}

/// Runs the number of `commits` on a store in the `file`, each with the `commit`.
///
/// # Note
/// - The store has the `options`.
/// - The `commit` gets the store, the commit's number, and a callback to mark durable sequences.
/// - It gives what [run] gives.
fn run_commits(
    file: &FaultFile,
    crash: u64,
    (commits, options): (u64, DiskOptions),
    mut commit: impl FnMut(DiskStore, u64, &mut dyn FnMut(u64)) -> DiskStore,
) -> (Vec<Vec<KeyValue>>, Option<u64>) {
    let created = DiskStore::create_in_with(StoreFile::Fault(file.clone()), options);
    let mut store: DiskStore = block_on(created).unwrap();
    let mut states: Vec<Vec<KeyValue>> = vec![Vec::default()];
    let mut durable: Option<u64> = (file.ops() <= crash).then_some(0);
    for number in 0..commits {
        let mut mark = |sequence: u64| {
            if file.ops() <= crash {
                durable = Some(sequence);
            }
        };
        store = commit(store, number, &mut mark);
        states.push(entries(&store));
    }
    (states, durable)
}

/// Checks that the `crashed` file has a store with the entries after some number of commits.
///
/// # Note
/// - The number is at least the `durable` commits. There can be no store if it isn't durable.
fn check(crashed: MemoryFile, states: &[Vec<KeyValue>], durable: Option<u64>, case: &str) {
    check_with(crashed, (states, durable), DiskOptions::default(), case);
}

/// Checks the `crashed` file as [check] does, with a store opened with the `options`.
///
/// # Note
/// - The `run` is the entries after each number of commits, and the number that were durable.
fn check_with(
    crashed: MemoryFile,
    (states, durable): (&[Vec<KeyValue>], Option<u64>),
    options: DiskOptions,
    case: &str,
) {
    let file: FaultFile = FaultFile::over(crashed);
    let store: DiskStore = match open_with(&file, options) {
        Err(Error::UnknownFormat) if durable.is_none() => return,
        opened => opened.unwrap(),
    };
    let sequence: u64 = store.sequence();
    assert!(
        sequence >= durable.unwrap_or(0),
        "{case}, sequence: {sequence}"
    );
    assert_eq!(entries(&store), states[sequence as usize], "{case}");
    check_goes_on(store, &file, options, case);
}

/// Checks that the `store` in the `file` goes on after a crash, through another crash.
///
/// # Note
/// - The store is opened again with the `options`.
///
/// # Note
/// - The second crash comes before the sync of a new commit, and keeps its write.
/// - It must not bring back a commit that the first crash dropped.
fn check_goes_on(store: DiskStore, file: &FaultFile, options: DiskOptions, case: &str) {
    let mut expected: Vec<KeyValue> = entries(&store);
    file.crash_before(file.ops() + 1, 1);
    assert_eq!(block_on(store.set(b"after", b"crash")), Ok(()));
    let sequence: u64 = store.sequence();
    drop(store);
    let crashed: FaultFile = FaultFile::over(file.take_crashed().unwrap());
    let store: DiskStore = open_with(&crashed, options).unwrap();
    expected.push((b"after".to_vec(), b"crash".to_vec()));
    expected.sort();
    assert_eq!(store.sequence(), sequence, "{case}");
    assert_eq!(entries(&store), expected, "{case}");
}

/// Checks that a crash at each op of the open of the `crashed` file keeps the store it opens.
///
/// # Note
/// - An open after a crash writes a checkpoint, so a crash can come in the middle of it.
fn check_crashed_opens(crashed: MemoryFile, case: &str) {
    check_crashed_opens_with(crashed, DiskOptions::default(), case);
}

/// Checks the `crashed` file as [check_crashed_opens] does, with stores opened with the `options`.
fn check_crashed_opens_with(crashed: MemoryFile, options: DiskOptions, case: &str) {
    let file: FaultFile = FaultFile::over(crashed);
    let copy: FaultFile = FaultFile::over(file.crash(0));
    let store: DiskStore = match open_with(&copy, options) {
        Err(Error::UnknownFormat) => return,
        opened => opened.unwrap(),
    };
    let expected: (u64, Vec<KeyValue>) = (store.sequence(), entries(&store));
    for op in 0..copy.ops() {
        for seed in SEEDS {
            let copy: FaultFile = FaultFile::over(file.crash(0));
            copy.crash_before(op, seed);
            drop(open_with(&copy, options).unwrap());
            let crashed: FaultFile = FaultFile::over(copy.take_crashed().unwrap());
            let store: DiskStore = open_with(&crashed, options).unwrap();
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

/// Checks that the root page of the store in the `file` is an inner page.
fn assert_root_is_inner(file: &FaultFile) {
    let header: StoreHeader = block_on(StoreHeader::read(file)).unwrap();
    let (bytes, _): (Vec<u8>, Vec<BlockId>) =
        block_on(BlockChain::read(file, header.root)).unwrap();
    let root: Option<Page> = Page::decode(&bytes).map(|(page, _)| page);
    assert!(root.is_some_and(|root| !root.is_leaf()));
}

/// Crashes a run of [run_tree] with the `options` before each write and sync.
fn crash_each_op_of_a_tree(options: DiskOptions) {
    let ops: u64 = {
        let file: FaultFile = FaultFile::new();
        run_tree(&file, u64::MAX, options);
        assert_root_is_inner(&file);
        file.ops()
    };
    for crash in 0..ops {
        for seed in SEEDS {
            let file: FaultFile = FaultFile::new();
            file.crash_before(crash, seed);
            let run: (Vec<Vec<KeyValue>>, Option<u64>) = run_tree(&file, crash, options);
            let crashed: MemoryFile = file.take_crashed().unwrap();
            let case: String = format!("{options:?}, crash: {crash}, seed: {seed}");
            check_with(crashed, (&run.0, run.1), options, &case);
        }
    }
}

#[test]
fn crash_in_a_tree_of_more_than_one_level() {
    crash_each_op_of_a_tree(DiskOptions::default());
}

#[test]
fn crash_in_a_tree_whose_pages_dont_fit_in_memory() {
    crash_each_op_of_a_tree(DiskOptions::SMALL_CACHE);
}

#[test]
fn crash_across_segments() {
    let ops: u64 = {
        let file: FaultFile = FaultFile::new();
        run_across_segments(&file, u64::MAX);
        file.ops()
    };
    for crash in 0..ops {
        for seed in SEEDS {
            let file: FaultFile = FaultFile::new();
            file.crash_before(crash, seed);
            let (states, durable): (Vec<Vec<KeyValue>>, Option<u64>) =
                run_across_segments(&file, crash);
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
fn across_segments_starts_and_crosses_segments() {
    let file: FaultFile = FaultFile::new();
    run_across_segments(&file, u64::MAX);
    let salt: u64 = block_on(StoreHeader::read(&file)).unwrap().salt;
    let read = |block: u64| -> BlockBuf {
        block_on(file.read(BlockId::new(block), BlockBuf::new(1))).unwrap()
    };
    // The first segment comes after the root page and the map.
    let first: u64 = StoreHeader::END + 2;
    let segments: [(u64, u64); 3] = [
        (1, first + LogSegment::BLOCKS),
        (2, first + 2 * LogSegment::BLOCKS),
        (3, StoreHeader::END),
    ];
    for (number, block) in segments {
        let header: BlockBuf = read(block);
        let segment: Option<LogSegment> = LogSegment::decode(header.as_bytes(), salt, number);
        assert!(segment.is_some(), "number: {number}");
    }
    let records: BlockBuf = read(first + LogSegment::BLOCKS + 1);
    let (payload_len, checksum): (u64, u32) =
        LogRecord::decode_flush_header(records.as_bytes(), salt).unwrap();
    let payload: &[u8] = &records.as_bytes()
        [LogRecord::FLUSH_HEADER_LEN..LogRecord::FLUSH_HEADER_LEN + payload_len as usize];
    let decoded: Vec<LogRecord> = LogRecord::decode_flush_payload(payload, salt, checksum)
        .unwrap()
        .unwrap();
    assert_eq!(decoded[0].sequence(), 3);
}

/// Makes a file whose store has free blocks in many runs, so that its map takes a few blocks.
///
/// # Note
/// - Each key gets a large value, which is in a block of its own.
/// - Then every other key is deleted, so every other one of the blocks is free.
fn fragmented() -> MemoryFile {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    for round in 0..3 {
        let transaction: DiskTransaction<'_> = store.begin();
        for number in (0..PARTS_KEYS).filter(|number| round == 1 && number % 2 == 1) {
            assert_eq!(block_on(transaction.delete(&number.to_be_bytes())), Ok(()));
        }
        for number in (0..PARTS_KEYS).filter(|_| round == 0) {
            let value: [u8; 2000] = [number as u8; 2000];
            assert_eq!(
                block_on(transaction.set(&number.to_be_bytes(), &value)),
                Ok(())
            );
        }
        assert_eq!(block_on(transaction.set(b"parts", &[round])), Ok(()));
        assert!(block_on(transaction.commit()).is_ok());
        assert_eq!(block_on(store.checkpoint()), Ok(()));
    }
    assert_eq!(block_on(store.close()), Ok(()));
    file.crash(0)
}

/// Makes the commit with the `number` of a run of [run_parts] in the `store`.
///
/// # Note
/// - It deletes a key with a large value, so the checkpoint after it frees the value's block.
fn commit_parts(store: &DiskStore, number: u64) {
    let transaction: DiskTransaction<'_> = store.begin();
    let key: [u8; 8] = (4 * number + 2).to_be_bytes();
    assert_eq!(block_on(transaction.delete(&key)), Ok(()));
    assert_eq!(block_on(transaction.set(b"parts", &[number as u8])), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

/// Gets the number of blocks of the map of the free blocks of the `file`, and of its last part.
fn map_blocks(file: &FaultFile) -> (usize, usize) {
    let header: StoreHeader = block_on(StoreHeader::read(file)).unwrap();
    let map: FreeMap = block_on(FreeMap::read(file, header.map)).unwrap();
    let parts: &MapParts = map.parts();
    (parts.blocks().count(), parts.last_blocks().len())
}

/// Runs the commits of a store in the `file`, which is a copy of a [fragmented] one.
///
/// # Note
/// - A checkpoint comes after each commit.
/// - The `check` gets the store before the commits, and after each checkpoint.
/// - It gives the number of the commits that were durable before the `crash` op.
fn run_parts(file: &FaultFile, crash: u64, mut check: impl FnMut(&DiskStore)) -> u64 {
    let store: DiskStore = open(file).unwrap();
    check(&store);
    let mut durable: u64 = 0;
    for number in 0..PARTS_COMMITS {
        commit_parts(&store, number);
        if file.ops() <= crash {
            durable = number + 1;
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        check(&store);
    }
    durable
}

#[test]
fn crash_while_the_map_is_in_parts() {
    let fragmented: FaultFile = FaultFile::over(fragmented());
    let file: FaultFile = FaultFile::over(fragmented.crash(0));
    let mut states: Vec<(u64, Vec<KeyValue>)> = Vec::default();
    let mut maps: Vec<(usize, usize)> = Vec::default();
    run_parts(&file, u64::MAX, |store| {
        states.push((store.sequence(), entries(store)));
        maps.push(map_blocks(&file));
    });
    // A part after the base, then two parts. Then a new base, a part after it, then two parts.
    assert_eq!(maps, [(4, 1), (5, 1), (3, 3), (4, 1), (5, 1)]);
    for crash in 0..file.ops() {
        for seed in 0..4 {
            let file: FaultFile = FaultFile::over(fragmented.crash(0));
            file.crash_before(crash, seed);
            let durable: u64 = run_parts(&file, crash, |_| {});
            let crashed: FaultFile = FaultFile::over(file.take_crashed().unwrap());
            let case: String = format!("crash: {crash}, seed: {seed}");
            let store: DiskStore = open(&crashed).unwrap();
            let commits: u64 = store.sequence() - states[0].0;
            assert!(commits >= durable, "{case}, commits: {commits}");
            assert_eq!(entries(&store), states[commits as usize].1, "{case}");
            check_goes_on(store, &crashed, DiskOptions::default(), &case);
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
    let blocks: u64 = block_on(file.blocks()).unwrap();
    // The root page and the map, the segment's header, then the records of each commit.
    assert_eq!(blocks, StoreHeader::END + 2 + 1 + 1 + 2);
}

#[test]
fn crash_while_an_open_writes_pages_early() {
    let options: DiskOptions = DiskOptions::SMALL_CACHE;
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    for number in 0..3 {
        let transaction: DiskTransaction<'_> = store.begin();
        write_tree(&transaction, number);
        assert!(block_on(transaction.commit()).is_ok());
    }
    let expected: Vec<KeyValue> = entries(&store);
    drop(store);
    let opened: DiskStore = open_with(&FaultFile::over(file.crash(1)), options).unwrap();
    assert_eq!(entries(&opened), expected);
    check_crashed_opens_with(file.crash(1), options, "early");
}

#[test]
fn crash_after_recycled_log_segments() {
    let file: FaultFile = FaultFile::new();
    let store: DiskStore = block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
    let filling: Vec<u8> = vec![7; LogSegment::RECORD_BLOCKS as usize * BlockBuf::BLOCK_SIZE / 2];
    for _ in 0..4 {
        for _ in 0..3 {
            assert_eq!(block_on(store.set(b"k", &filling)), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
    }
    let blocks: u64 = block_on(file.blocks()).unwrap();
    assert!(
        store.latest().log.block > blocks,
        "log block: {}, file blocks: {blocks}",
        store.latest().log.block
    );
    assert_eq!(block_on(store.set(b"after", b"durable")), Ok(()));
    let expected: Vec<KeyValue> = entries(&store);
    let sequence: u64 = store.sequence();
    drop(store);
    for seed in [0, 1, 2] {
        let crashed: FaultFile = FaultFile::over(file.crash(seed));
        let opened: DiskStore = open(&crashed).unwrap();
        assert_eq!(opened.sequence(), sequence, "seed: {seed}");
        assert_eq!(entries(&opened), expected, "seed: {seed}");
    }
}

#[test]
fn crash_during_concurrent_threads() {
    for seed in 0..4u64 {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        file.crash_before(10 + seed * 7, seed + 3);
        std::thread::scope(|scope| {
            let store_ref: &DiskStore = &store;
            for worker in 0..3u8 {
                scope.spawn(move || {
                    for round in 0..15u8 {
                        let key: [u8; 2] = [worker, round];
                        assert_eq!(block_on(store_ref.set(&key, &[worker; 500])), Ok(()));
                    }
                });
            }
            scope.spawn(move || {
                for _ in 0..4 {
                    assert_eq!(block_on(store_ref.checkpoint()), Ok(()));
                }
            });
        });
        drop(store);
        let crashed: MemoryFile = file.take_crashed().unwrap_or_else(|| file.crash(seed + 3));
        let crashed_file: FaultFile = FaultFile::over(crashed);
        let opened: DiskStore = open(&crashed_file).unwrap();
        check_goes_on(
            opened,
            &crashed_file,
            DiskOptions::default(),
            &format!("concurrent seed: {seed}"),
        );
    }
}
