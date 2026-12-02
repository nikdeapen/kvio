use crate::disk::{
    BlockAllocator, BlockFile, BlockId, Checkpoint, CheckpointTurn, Checkpoints, DiskSnapshot,
    DiskTransaction, Log, LogPosition, LogRecord, LogSegment, StdFile, StoreFile, StoreHeader,
    StoreImage,
};
use crate::memory::MemoryIndex;
use crate::transact::Isolation;
use crate::{Error, IndexStore, KeyRange, KeyWrites, Store};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

/// A key-value store in a file.
///
/// # Note
/// - The file holds an image of the entries, and a log of the commits after the image.
/// - A commit appends its writes to the log.
/// - A checkpoint writes a new image while commits go on. Then the log before it is freed.
/// - Closing the store writes a new image. So does opening it, if its log has commits.
/// - The new image and log take free blocks of the file. The old ones are freed after them.
/// - The file grows when too few blocks are free, and shrinks when a close or open frees its end.
/// - The store keeps every entry in memory as well, so they must fit there.
/// - A file is open in one store at a time.
/// - A failed write to the log fails the store for good. A failed store still reads.
/// - The reads of a failed store can see the commits whose log writes failed.
#[derive(Debug)]
pub struct DiskStore {
    store: IndexStore<MemoryIndex>,
    log: Log<StoreFile>,
    checkpoints: Checkpoints,
}

impl DiskStore {
    //! Construction

    /// Creates the [DiskStore] in a new file at the `path`.
    ///
    /// # Note
    /// - The file is durable once this returns.
    ///
    /// # Errors
    /// - An I/O error with `AlreadyExists` if there is a file at the `path`.
    pub async fn create(path: impl AsRef<Path>) -> Result<Self, Error> {
        let file: StdFile = StdFile::create(path.as_ref())?;
        Self::create_in(StoreFile::Std(file)).await
    }

    /// Creates the [DiskStore] in the `file`, which has no blocks.
    pub(crate) async fn create_in(file: StoreFile) -> Result<Self, Error> {
        let mut allocator: BlockAllocator = BlockAllocator::new(StoreHeader::END);
        let values: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::default();
        let checkpoint: Checkpoint =
            Self::write_checkpoint(&file, &mut allocator, 0, 0, &values).await?;
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        Ok(Self::from_parts(store, file, allocator, checkpoint))
    }

    /// Opens the [DiskStore] in the file at the `path`, with the entries of its image and log.
    ///
    /// # Note
    /// - A crash can cut the log short. Then the commits before the cut are kept, and no others.
    ///
    /// # Errors
    /// - An I/O error with `NotFound` if there is no file at the `path`.
    /// - An I/O error with `InvalidData` if the file's image isn't whole.
    /// - [Error::FileInUse] if the file is open in another store.
    /// - [Error::UnknownFormat] if the file isn't a store.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let file: StdFile = StdFile::open(path.as_ref())?;
        Self::open_in(StoreFile::Std(file)).await
    }

    /// Opens the [DiskStore] in the `file`, with the entries of its image and log.
    ///
    /// # Errors
    /// - An I/O error with `InvalidData` if the file's image isn't whole.
    /// - [Error::UnknownFormat] if the file isn't a store.
    pub(crate) async fn open_in(file: StoreFile) -> Result<Self, Error> {
        let header: StoreHeader = StoreHeader::read(&file).await?;
        let (values, image) = StoreImage::read(&file, header.image).await?;
        let store: IndexStore<MemoryIndex> =
            IndexStore::new(MemoryIndex::new(header.sequence, values));
        let segments: Vec<BlockId> = Self::replay(&file, header, &store).await?;
        let opened: Checkpoint = Checkpoint { header, image };
        let mut allocator: BlockAllocator =
            BlockAllocator::with_held(StoreHeader::END, Self::held(&opened, &segments));
        let checkpoint: Checkpoint =
            Self::reopen(&file, &mut allocator, &store, opened, &segments).await?;
        Ok(Self::from_parts(store, file, allocator, checkpoint))
    }

    /// Applies the commits of the log that the `header` names to the `store`, after its image.
    ///
    /// # Note
    /// - It gives the first block of each segment of the log it found.
    async fn replay(
        file: &StoreFile,
        header: StoreHeader,
        store: &IndexStore<MemoryIndex>,
    ) -> Result<Vec<BlockId>, Error> {
        let replay = |record: LogRecord| {
            if record.sequence() > header.sequence {
                let (sequence, ranges, keys): (u64, Vec<KeyRange>, KeyWrites) = record.into_parts();
                store.replay(sequence, ranges, keys);
            }
        };
        Log::replay(file, header.log, header.salt, replay).await
    }

    /// Creates the [DiskStore] of the `store`, in the `file` with the `checkpoint`.
    ///
    /// # Panics
    /// - If the checkpoint's log doesn't start at its first segment.
    fn from_parts(
        store: IndexStore<MemoryIndex>,
        file: StoreFile,
        allocator: BlockAllocator,
        checkpoint: Checkpoint,
    ) -> Self {
        let header: StoreHeader = checkpoint.header;
        debug_assert_eq!(header.log.block, 0);

        let log: Log<StoreFile> = Log::new(
            file,
            allocator,
            header.log.segment,
            header.salt,
            header.log.sequence,
        );
        Self {
            store,
            log,
            checkpoints: Checkpoints::new(checkpoint),
        }
    }

    /// Gets the runs of blocks that the image of the `checkpoint` and the log's `segments` hold.
    fn held(checkpoint: &Checkpoint, segments: &[BlockId]) -> Vec<Range<u64>> {
        let image = checkpoint
            .image
            .iter()
            .map(|block| block.index()..block.index() + 1);
        let log = segments.iter().map(|segment| LogSegment::run(*segment));
        image.chain(log).collect()
    }
}

impl DiskStore {
    //! Checkpoints

    /// Writes an image of the entries, then frees the old image and the log before the new one.
    ///
    /// # Note
    /// - Commits go on while it writes. The image has the commits made before it starts writing.
    /// - The commits made before it are durable once it returns.
    /// - One checkpoint is written at a time. Another one waits for it to end.
    /// - It writes nothing if there were no commits since the last image.
    /// - The log before an image is only freed by a checkpoint or a close.
    ///
    /// # Errors
    /// - The error that failed the store.
    /// - An I/O error if the image can't be written.
    pub async fn checkpoint(&self) -> Result<(), Error> {
        let turn: CheckpointTurn<'_> = self.checkpoints.turn().await;
        // The position comes before the snapshot, so every commit after the snapshot is after it.
        let start: LogPosition = self.log.position();
        let (sequence, values): (u64, BTreeMap<Vec<u8>, Vec<u8>>) = self.store.entries();
        if sequence == turn.header().sequence {
            return Ok(());
        }
        self.log.flush_to(sequence).await?;
        let checkpoint: Checkpoint = self.write_next(&turn, start, sequence, &values).await?;
        let old: Checkpoint = turn.replace(checkpoint);
        self.log.free(&old.image);
        self.log.trim(start);
        Ok(())
    }

    /// Writes the checkpoint after the latest one of the `turn`.
    ///
    /// # Note
    /// - Its image has the `values` as of the `sequence`, and takes free blocks of the file.
    /// - Its header names the image, and the log from the `start` on.
    async fn write_next(
        &self,
        turn: &CheckpointTurn<'_>,
        start: LogPosition,
        sequence: u64,
        values: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<Checkpoint, Error> {
        let latest: StoreHeader = turn.header();
        let file: &StoreFile = self.log.file();
        let image: Vec<BlockId> =
            StoreImage::write(file, values, |count| self.log.alloc(count)).await?;
        let header: StoreHeader = StoreHeader {
            number: latest.number + 1,
            sequence,
            image: image[0],
            log: start,
            salt: latest.salt,
        };
        header.write(file).await?;
        Ok(Checkpoint { header, image })
    }

    /// Writes an image of the `values` as of the `sequence`, then the header with the `number`.
    ///
    /// # Note
    /// - The header names the image and a new log. They take free blocks of the `allocator`.
    /// - The image is synced before the header is written. Then the header is synced.
    async fn write_checkpoint(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        number: u64,
        sequence: u64,
        values: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<Checkpoint, Error> {
        let image: Vec<BlockId> =
            StoreImage::write(file, values, |count| allocator.alloc(count)).await?;
        let header: StoreHeader =
            Self::write_header(file, allocator, number, sequence, image[0]).await?;
        Ok(Checkpoint { header, image })
    }

    /// Writes the header with the `number`, which names the `image` as of the `sequence`.
    ///
    /// # Note
    /// - The header also names a new log, whose first segment takes free blocks of the `allocator`.
    /// - The header is synced.
    async fn write_header(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        number: u64,
        sequence: u64,
        image: BlockId,
    ) -> Result<StoreHeader, Error> {
        let log: LogPosition = LogPosition {
            segment: allocator.alloc_run(LogSegment::BLOCKS),
            block: 0,
            sequence,
        };
        let header: StoreHeader = StoreHeader {
            number,
            sequence,
            image,
            log,
            salt: LogRecord::new_salt()?,
        };
        header.write(file).await?;
        Ok(header)
    }

    /// Writes the header of a new log for the `store`, after the `opened` checkpoint.
    ///
    /// # Note
    /// - If the old log has commits after the image, it writes an image of the `store` first.
    /// - Then it frees the old log's `segments`, with the old image if there is a new one.
    async fn reopen(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        store: &IndexStore<MemoryIndex>,
        opened: Checkpoint,
        segments: &[BlockId],
    ) -> Result<Checkpoint, Error> {
        let number: u64 = opened.header.number + 1;
        if store.sequence() == opened.header.sequence {
            let (sequence, image): (u64, BlockId) = (opened.header.sequence, opened.header.image);
            let header: StoreHeader =
                Self::write_header(file, allocator, number, sequence, image).await?;
            Self::free(file, allocator, &[], segments).await?;
            return Ok(Checkpoint { header, ..opened });
        }
        let (sequence, values): (u64, BTreeMap<Vec<u8>, Vec<u8>>) = store.entries();
        let checkpoint: Checkpoint =
            Self::write_checkpoint(file, allocator, number, sequence, &values).await?;
        Self::free(file, allocator, &opened.image, segments).await?;
        Ok(checkpoint)
    }

    /// Frees the blocks of an old `image` and the `segments` of an old log.
    ///
    /// # Note
    /// - Then it cuts the free blocks at the end off the `file`.
    async fn free(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        image: &[BlockId],
        segments: &[BlockId],
    ) -> Result<(), Error> {
        for block in image {
            allocator.free_run(block.index()..block.index() + 1);
        }
        for segment in segments {
            allocator.free_run(LogSegment::run(*segment));
        }
        if file.blocks().await? > allocator.len() {
            file.truncate(BlockId::new(allocator.len())).await?;
        }
        Ok(())
    }
}

impl DiskStore {
    //! Close

    /// Makes every commit durable, writes an image of the entries, then closes the store's file.
    ///
    /// # Note
    /// - The image is only written if there were commits since the last one.
    /// - The file is closed, and free for another store, even if this gives an error.
    ///
    /// # Errors
    /// - The error that failed the store, unless every commit was durable before it failed.
    /// - An I/O error if the image can't be written.
    pub async fn close(self) -> Result<(), Error> {
        self.log.sync().await?;
        let latest: Checkpoint = self.checkpoints.into_latest();
        if self.store.sequence() == latest.header.sequence {
            return Ok(());
        }
        let (sequence, values): (u64, BTreeMap<Vec<u8>, Vec<u8>>) = self.store.entries();
        let (file, mut allocator, segments) = self.log.into_parts();
        let number: u64 = latest.header.number + 1;
        Self::write_checkpoint(&file, &mut allocator, number, sequence, &values).await?;
        Self::free(&file, &mut allocator, &latest.image, &segments).await
    }
}

impl Store for DiskStore {
    type Transaction<'a> = DiskTransaction<'a>;
    type Snapshot<'a> = DiskSnapshot;

    fn begin_with_isolation(&self, isolation: Isolation) -> DiskTransaction<'_> {
        DiskTransaction::new(self.store.begin(isolation), &self.log)
    }

    fn snapshot(&self) -> DiskSnapshot {
        let (sequence, values): (u64, BTreeMap<Vec<u8>, Vec<u8>>) = self.store.entries();
        DiskSnapshot::new(sequence, values)
    }

    fn sequence(&self) -> u64 {
        self.store.sequence()
    }

    async fn sync(&self) -> Result<(), Error> {
        self.log.sync().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BlockBuf, FaultFile, TempPath};
    use crate::store::suite::block_on;
    use crate::transact::{Durability, Transaction};
    use crate::{Delete, DeleteRange, Direction, Get, KeyValue, Scan, Set, SetStamped};
    use std::io::ErrorKind;
    use std::ops::Bound;
    use std::thread;

    /// Creates a store in a new file whose path is gone, so the file goes with the store.
    fn new_store() -> DiskStore {
        let path: TempPath = TempPath::new("suite");
        block_on(DiskStore::create(path.path())).unwrap()
    }

    /// Creates a store in a new file in memory.
    fn new_memory_store() -> DiskStore {
        let file: StoreFile = StoreFile::Fault(FaultFile::new());
        block_on(DiskStore::create_in(file)).unwrap()
    }

    /// Reads the number of blocks of the file at the `path`.
    fn blocks(path: &TempPath) -> usize {
        std::fs::read(path.path()).unwrap().len() / BlockBuf::BLOCK_SIZE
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

    /// Opens the store in the file at the `path`.
    fn open(path: &TempPath) -> Result<DiskStore, Error> {
        block_on(DiskStore::open(path.path()))
    }

    /// Gets the kind of the I/O `error`.
    fn kind(error: Error) -> Option<ErrorKind> {
        match error {
            Error::Io { kind, .. } => Some(kind),
            _ => None,
        }
    }

    /// Makes commits of each kind of write in the `store`. The last one isn't durable.
    fn write_each_kind(store: &DiskStore) {
        for key in [b"a", b"b", b"c", b"d"] {
            assert_eq!(block_on(store.set(key, b"1")), Ok(()));
        }
        assert_eq!(block_on(store.delete(b"a")), Ok(()));
        let range: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Excluded(b"b"), Bound::Included(b"c"));
        assert_eq!(block_on(store.delete_range(range.0, range.1)), Ok(()));
        assert_eq!(block_on(store.set_stamped(b"s", b"", b"2")), Ok(()));
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"e", b"3")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
    }

    #[test]
    fn create_over_a_file() {
        let path: TempPath = TempPath::new("create_over_a_file");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let again: Error = block_on(DiskStore::create(path.path())).unwrap_err();
        assert!(matches!(
            again,
            Error::Io {
                kind: ErrorKind::AlreadyExists,
                ..
            }
        ));
        drop(store);
    }

    #[test]
    fn create_writes_a_header_and_an_image() {
        let path: TempPath = TempPath::new("create_writes_a_header_and_an_image");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let bytes: Vec<u8> = std::fs::read(path.path()).unwrap();
        assert_eq!(bytes.len(), 3 * BlockBuf::BLOCK_SIZE);
        assert_eq!(&bytes[..4], b"kvio");
        assert_eq!(&bytes[2 * BlockBuf::BLOCK_SIZE + 4..][..4], b"kvch");
        drop(store);
    }

    #[test]
    fn immediate_commit_is_logged() {
        let path: TempPath = TempPath::new("immediate_commit_is_logged");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
        assert_eq!(blocks(&path), 5);
    }

    #[test]
    fn deferred_commit_is_logged_by_sync() {
        let path: TempPath = TempPath::new("deferred_commit_is_logged_by_sync");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
        assert_eq!(blocks(&path), 3);
        assert_eq!(block_on(store.sync()), Ok(()));
        assert_eq!(blocks(&path), 5);
    }

    #[test]
    fn empty_commit_logs_nothing() {
        let path: TempPath = TempPath::new("empty_commit_logs_nothing");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
        let empty: DiskTransaction<'_> = store.begin();
        assert!(block_on(empty.commit()).is_ok());
        assert_eq!(blocks(&path), 3);
    }

    #[test]
    fn reopen_keeps_commits() {
        let path: TempPath = TempPath::new("reopen_keeps_commits");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        write_each_kind(&store);
        let before: Vec<KeyValue> = entries(&store);
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), before);
        assert_eq!(store.sequence(), 8);
        let stamped: KeyValue = entry(&[b"s".as_slice(), &7u64.to_be_bytes()].concat(), b"2");
        let expected: Vec<KeyValue> = vec![
            entry(b"b", b"1"),
            entry(b"d", b"1"),
            entry(b"e", b"3"),
            stamped,
        ];
        assert_eq!(before, expected);
    }

    #[test]
    fn reopen_then_commit() {
        let path: TempPath = TempPath::new("reopen_then_commit");
        for (sequence, key) in [(1, b"a"), (2, b"b"), (3, b"c")] {
            let store: DiskStore = match sequence {
                1 => block_on(DiskStore::create(path.path())).unwrap(),
                _ => open(&path).unwrap(),
            };
            assert_eq!(store.sequence(), sequence - 1);
            assert_eq!(block_on(store.set(key, b"1")), Ok(()));
            assert_eq!(block_on(store.close()), Ok(()));
        }
        let store: DiskStore = open(&path).unwrap();
        let expected: Vec<KeyValue> = vec![entry(b"a", b"1"), entry(b"b", b"1"), entry(b"c", b"1")];
        assert_eq!(entries(&store), expected);
        assert_eq!(store.sequence(), 3);
    }

    #[test]
    fn reopen_replays_the_log() {
        let path: TempPath = TempPath::new("reopen_replays_the_log");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        write_each_kind(&store);
        assert_eq!(block_on(store.sync()), Ok(()));
        let before: Vec<KeyValue> = entries(&store);
        drop(store);
        let len: usize = blocks(&path);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!((store.sequence(), entries(&store)), (8, before.clone()));
        assert!(blocks(&path) > len, "the open writes an image");
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!((store.sequence(), entries(&store)), (8, before));
    }

    #[test]
    fn reopen_without_commits_keeps_the_file_len() {
        let path: TempPath = TempPath::new("reopen_without_commits_keeps_the_file_len");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let len: usize = blocks(&path);
        for closed in [true, false, true] {
            let store: DiskStore = open(&path).unwrap();
            if closed {
                assert_eq!(block_on(store.close()), Ok(()));
            }
        }
        assert_eq!(blocks(&path), len);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), vec![entry(b"a", b"1"), entry(b"b", b"2")]);
    }

    /// Opens the store at the `path` for the `cycle`, makes a commit, then closes or drops it.
    ///
    /// # Note
    /// - Every third cycle makes no commit.
    fn cycle(path: &TempPath, cycle: u64) {
        let store: DiskStore = match cycle {
            0 => block_on(DiskStore::create(path.path())).unwrap(),
            _ => open(path).unwrap(),
        };
        if cycle % 3 != 2 {
            let transaction: DiskTransaction<'_> = store.begin();
            for key in 0..20 {
                let value: Vec<u8> = vec![cycle as u8; 1000 + (cycle as usize * 997) % 3000];
                assert_eq!(block_on(transaction.set(&[key], &value)), Ok(()));
            }
            assert!(block_on(transaction.commit()).is_ok());
        }
        match cycle % 2 {
            0 => assert_eq!(block_on(store.close()), Ok(())),
            _ => drop(store),
        }
    }

    #[test]
    fn the_file_stays_bounded() {
        let path: TempPath = TempPath::new("the_file_stays_bounded");
        for number in 0..60 {
            cycle(&path, number);
            let len: usize = blocks(&path);
            let bound: usize = 3 * LogSegment::BLOCKS as usize;
            assert!(len <= bound, "cycle: {number}, len: {len}");
        }
        let store: DiskStore = open(&path).unwrap();
        let value: Vec<u8> = block_on(store.get(&[19])).unwrap().unwrap();
        assert_eq!((value.len(), value[0]), (1000 + (58 * 997) % 3000, 58));
    }

    /// Makes the commit of the `round` in the `store`, which sets 20 keys to large values.
    fn commit_round(store: &DiskStore, round: u64) {
        let transaction: DiskTransaction<'_> = store.begin();
        for key in 0..20 {
            let value: Vec<u8> = vec![round as u8; 6000 + (round as usize * 997) % 3000];
            assert_eq!(block_on(transaction.set(&[key], &value)), Ok(()));
        }
        assert!(block_on(transaction.commit()).is_ok());
    }

    #[test]
    fn checkpoints_keep_a_running_store_bounded() {
        let path: TempPath = TempPath::new("checkpoints_keep_a_running_store_bounded");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let mut lens: Vec<usize> = Vec::default();
        for round in 0..60 {
            commit_round(&store, round);
            if round % 3 == 2 {
                assert_eq!(block_on(store.checkpoint()), Ok(()));
            }
            lens.push(blocks(&path));
        }
        let (early, late): (&[usize], &[usize]) = lens.split_at(30);
        assert!(late.iter().max() <= early.iter().max(), "lens: {lens:?}");
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        let value: Vec<u8> = block_on(store.get(&[19])).unwrap().unwrap();
        assert_eq!((value.len(), value[0]), (6000 + (59 * 997) % 3000, 59));
    }

    #[test]
    fn checkpoint_skips_the_logged_commits_of_its_image() {
        let path: TempPath = TempPath::new("checkpoint_skips_the_logged_commits_of_its_image");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        write_each_kind(&store);
        let salt: u64 = store.header().salt;
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let header: StoreHeader = store.header();
        assert_eq!((header.number, header.sequence, header.salt), (1, 8, salt));
        assert_eq!(header.log.sequence, 7);
        assert_eq!(block_on(store.set(b"f", b"4")), Ok(()));
        let before: Vec<KeyValue> = entries(&store);
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!((store.sequence(), entries(&store)), (9, before));
    }

    #[test]
    fn checkpoint_without_commits_writes_nothing() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        let checkpoint = || block_on(store.checkpoint());
        let ops: u64 = file.ops();
        assert_eq!(checkpoint(), Ok(()));
        assert_eq!(file.ops(), ops);
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(checkpoint(), Ok(()));
        let ops: u64 = file.ops();
        assert_eq!(checkpoint(), Ok(()));
        assert_eq!(file.ops(), ops);
    }

    #[test]
    fn checkpoints_while_threads_commit() {
        let path: TempPath = TempPath::new("checkpoints_while_threads_commit");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        thread::scope(|scope| {
            for worker in 0..2 {
                let store: &DiskStore = &store;
                scope.spawn(move || {
                    for number in 0..100 {
                        let transaction: DiskTransaction<'_> = store.begin();
                        assert_eq!(
                            block_on(transaction.set(&[worker, number], &[1; 500])),
                            Ok(())
                        );
                        let durability: Durability = match number % 2 {
                            0 => Durability::Deferred,
                            _ => Durability::Immediate,
                        };
                        assert!(block_on(transaction.commit_with_durability(durability)).is_ok());
                    }
                });
            }
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..10 {
                        assert_eq!(block_on(store.checkpoint()), Ok(()));
                    }
                });
            }
        });
        assert_eq!(block_on(store.sync()), Ok(()));
        let before: (u64, Vec<KeyValue>) = (store.sequence(), entries(&store));
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!((store.sequence(), entries(&store)), before);
        assert_eq!(before.1.len(), 200);
    }

    #[test]
    fn close_cuts_off_the_free_blocks() {
        let path: TempPath = TempPath::new("close_cuts_off_the_free_blocks");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let large: Vec<u8> = vec![1; 2 * LogSegment::RECORD_BLOCKS as usize * BlockBuf::BLOCK_SIZE];
        assert_eq!(block_on(store.set(b"a", &large)), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let before: usize = blocks(&path);
        assert!(before > 3 * LogSegment::BLOCKS as usize, "before: {before}");
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(block_on(store.delete(b"a")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let after: usize = blocks(&path);
        assert!(after < before, "before: {before}, after: {after}");
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), Vec::<KeyValue>::default());
    }

    #[test]
    fn open_skips_a_torn_tail() {
        let path: TempPath = TempPath::new("open_skips_a_torn_tail");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let mut bytes: Vec<u8> = std::fs::read(path.path()).unwrap();
        bytes.extend_from_slice(&[0xff; BlockBuf::BLOCK_SIZE * 3 / 2]);
        std::fs::write(path.path(), bytes).unwrap();
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), vec![entry(b"a", b"1"), entry(b"b", b"2")]);
    }

    #[test]
    fn a_value_cant_fake_a_record() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        let first: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(first.set(b"a", b"1")), Ok(()));
        assert!(block_on(first.commit_with_durability(Durability::Deferred)).is_ok());
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(b"a".to_vec(), Some(b"fake".to_vec()));
        let mut fake: Vec<u8> = Vec::default();
        LogRecord::encode(&mut fake, 0, 2, &[], &keys);
        let value: Vec<u8> = [vec![1; BlockBuf::BLOCK_SIZE - 55 - 54], fake].concat();
        assert_eq!(block_on(store.set(b"v", &value)), Ok(()));
        tear(&file, store.records(), 55 + 54);
        drop(store);
        let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap();
        assert_eq!(
            (store.sequence(), entries(&store)),
            (1, vec![entry(b"a", b"1")])
        );
    }

    #[test]
    fn a_new_log_skips_the_records_of_the_old_one() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        let first: DiskTransaction<'_> = store.begin();
        assert_eq!(
            block_on(first.set(b"a", &[1; BlockBuf::BLOCK_SIZE - 54])),
            Ok(())
        );
        assert!(block_on(first.commit_with_durability(Durability::Deferred)).is_ok());
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        tear(&file, store.records(), 100);
        drop(store);
        let store: DiskStore =
            block_on(DiskStore::open_in(StoreFile::Fault(file.clone()))).unwrap();
        assert_eq!(store.sequence(), 0);
        assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
        drop(store);
        let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap();
        assert_eq!(
            (store.sequence(), entries(&store)),
            (1, vec![entry(b"c", b"3")])
        );
    }

    impl DiskStore {
        /// Reads the header of the store's file.
        fn header(&self) -> StoreHeader {
            block_on(StoreHeader::read(self.log.file())).unwrap()
        }

        /// Gets the first block of records of the store's log.
        ///
        /// # Panics
        /// - If the log doesn't start at its first segment.
        fn records(&self) -> BlockId {
            let log: LogPosition = self.header().log;
            assert_eq!(log.block, 0);
            BlockId::new(log.segment.index() + 1)
        }
    }

    /// Changes the byte at the `at` offset of the `block` in the `file`, and syncs it.
    fn tear(file: &FaultFile, block: BlockId, at: usize) {
        let mut buffer: BlockBuf = block_on(file.read(block, BlockBuf::new(1))).unwrap();
        buffer.as_bytes_mut()[at] ^= 1;
        block_on(file.write(block, buffer)).unwrap();
        block_on(file.sync()).unwrap();
    }

    #[test]
    fn open_a_broken_image() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        let image: BlockId = store.header().image;
        drop(store);
        tear(&file, image, 100);
        let broken = block_on(DiskStore::open_in(StoreFile::Fault(file)));
        assert_eq!(kind(broken.unwrap_err()), Some(ErrorKind::InvalidData));
    }

    #[test]
    fn open_a_missing_file() {
        let path: TempPath = TempPath::new("open_a_missing_file");
        let missing: Error = open(&path).unwrap_err();
        assert_eq!(kind(missing), Some(ErrorKind::NotFound));
    }

    #[test]
    fn open_a_file_in_use() {
        let path: TempPath = TempPath::new("open_a_file_in_use");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(open(&path).unwrap_err(), Error::FileInUse);
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(open(&path).unwrap_err(), Error::FileInUse);
        drop(store);
        assert!(open(&path).is_ok());
    }

    #[test]
    fn open_a_file_that_isnt_a_store() {
        let test_cases: &[(&str, &[u8])] = &[
            ("empty", b""),
            ("text", b"key = value\n"),
            ("zeros", &[0; BlockBuf::BLOCK_SIZE * 2]),
        ];
        for (name, bytes) in test_cases {
            let path: TempPath = TempPath::new("open_a_file_that_isnt_a_store");
            std::fs::write(path.path(), bytes).unwrap();
            assert_eq!(
                open(&path).unwrap_err(),
                Error::UnknownFormat,
                "case: {name}"
            );
            assert_eq!(std::fs::read(path.path()).unwrap(), *bytes, "case: {name}");
        }
    }

    crate::store::suite::store_suite!(new_store());

    mod in_memory {
        use super::*;

        crate::store::suite::store_suite!(new_memory_store());
    }
}
