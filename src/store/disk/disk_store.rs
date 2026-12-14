use crate::disk::{
    BlockAllocator, BlockBuf, BlockFile, BlockId, BlockRuns, CheckpointTurn, Checkpoints,
    CompactRun, CompactStep, DiskOptions, DiskSnapshot, DiskStats, DiskTransaction, EarlyPlan,
    FlushHold, FreeMap, ImagePlan, Log, LogPosition, LogReader, LogRecord, LogSegment, MapImage,
    MissingPage, Page, PendingImage, StdFile, StoreFile, StoreHeader, Tree, TreeImage, ValueRun,
};
use crate::transact::{self, Isolation, TransactGuard, TransactOptions};
use crate::{
    Bounds, Buffers, CountRange, Direction, Error, Exists, Get, GetMany, Index, IndexRead,
    IndexStore, IndexValue, KeyRange, KeyValue, KeyWrites, PinnedVersion, ReadStop, Scan, ScanKeys,
    Snapshot, Store, ValueRead,
};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::mem;
use std::ops::{Bound, Range};
use std::path::Path;

/// A key-value store in a file.
///
/// # Note
/// - The file holds the pages of a tree of the entries, and a log of the commits after the tree.
/// - A value over a quarter of a block has blocks of its own, which later checkpoints reuse.
/// - Once a checkpoint writes such a value, it's read from the file each time it's read.
/// - A commit appends its writes to the log.
/// - A checkpoint writes the changed pages and a map of the free blocks while commits go on.
/// - Then the log before the checkpoint is freed.
/// - A task that runs [DiskStore::run_checkpoints] writes one each time the log is long.
/// - Closing the store writes a checkpoint. So does opening it, if its log has commits.
/// - The new pages and log take free blocks of the file. The old ones are freed after them.
/// - The file grows when too few blocks are free, and shrinks when a close or open frees its end.
/// - Opening the store reads the root page. A page is read once a read or commit needs it.
/// - Pages are dropped from memory past the bytes it keeps. See [DiskOptions::cache_bytes].
/// - A page that isn't whole fails the read or commit that needs it. So does a value.
/// - A file is open in one store at a time.
/// - A failed write to the log fails the store for good. A failed store still reads.
/// - The reads of a failed store can see the commits whose log writes failed.
#[derive(Debug)]
pub struct DiskStore {
    store: IndexStore<Tree>,
    log: Log<StoreFile>,
    checkpoints: Checkpoints,
    options: DiskOptions,
}

/// A file that [DiskStore::create_with] created, which is removed on drop unless it is kept.
struct CreatedFile<'a> {
    path: Option<&'a Path>,
}

impl Drop for CreatedFile<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl DiskStore {
    //! Constants

    /// The number of bytes of pages that an early write encodes while the tree is locked, at most.
    const EARLY_BYTES: usize = 1 << 20;

    /// The number of entries scanned per batch while writing a backup.
    const BACKUP_BATCH: usize = 64;

    /// The number of leaves that a step of compaction goes through, at most.
    const COMPACT_LEAVES: usize = 64;

    /// The number of pages that a step of compaction touches, at most.
    const COMPACT_PAGES: usize = 128;

    /// The number of passes through the tree that a compaction makes, at most.
    const COMPACT_PASSES: usize = 32;
}

impl DiskStore {
    //! Construction

    /// Creates the [DiskStore] in a new file at the `path`, with the default options.
    ///
    /// # Note
    /// - The file is durable once this returns.
    ///
    /// # Errors
    /// - An I/O error with `AlreadyExists` if there is a file at the `path`.
    pub async fn create(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::create_with(path, DiskOptions::default()).await
    }

    /// Creates the [DiskStore] in a new file at the `path`, with the `options`.
    ///
    /// # Note
    /// - The file is durable once this returns.
    ///
    /// # Errors
    /// - [Error::InvalidOptions] if the `options` aren't valid.
    /// - An I/O error with `AlreadyExists` if there is a file at the `path`.
    pub async fn create_with(path: impl AsRef<Path>, options: DiskOptions) -> Result<Self, Error> {
        options.validate()?;
        let path: &Path = path.as_ref();
        let file: StdFile = StdFile::create_async(path.to_path_buf()).await?;
        let mut created: CreatedFile<'_> = CreatedFile { path: Some(path) };
        let store: Self = Self::create_in_with(StoreFile::Std(file), options).await?;
        created.path = None;
        Ok(store)
    }

    /// Creates the [DiskStore] in the `file`, which has no blocks, with the default options.
    #[cfg(test)]
    pub(crate) async fn create_in(file: StoreFile) -> Result<Self, Error> {
        Self::create_in_with(file, DiskOptions::default()).await
    }

    /// Creates the [DiskStore] in the `file`, which has no blocks, with the `options`.
    pub(crate) async fn create_in_with(
        file: StoreFile,
        options: DiskOptions,
    ) -> Result<Self, Error> {
        options.validate()?;
        let mut allocator: BlockAllocator = BlockAllocator::new(StoreHeader::END);
        let store: IndexStore<Tree> = IndexStore::default();
        store.write().set_cache_bytes(options.cache_bytes);
        store.write().set_compress_values(options.compress_values);
        let header: StoreHeader =
            Self::write_checkpoint(&file, &mut allocator, &store, 0, &[]).await?;
        Ok(Self::from_parts(store, file, allocator, header, options))
    }

    /// Opens the [DiskStore] in the file at the `path`, with the default options.
    ///
    /// # Note
    /// - It has the entries of the file's tree and log.
    /// - A crash can cut the log short. Then the commits before the cut are kept, and no others.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the tree's root page or the map isn't whole.
    /// - [Error::Corrupt] if a page that the log's commits change isn't whole.
    /// - [Error::FileInUse] if the file is open in another store.
    /// - [Error::UnknownFormat] if the file isn't a store.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, DiskOptions::default()).await
    }

    /// Opens the [DiskStore] in the file at the `path`, with the `options`.
    ///
    /// # Note
    /// - It opens the store as [DiskStore::open] does.
    ///
    /// # Errors
    /// - [Error::InvalidOptions] if the `options` aren't valid.
    /// - The errors of [DiskStore::open].
    pub async fn open_with(path: impl AsRef<Path>, options: DiskOptions) -> Result<Self, Error> {
        options.validate()?;
        let file: StdFile = StdFile::open_async(path.as_ref().to_path_buf()).await?;
        Self::open_in_with(StoreFile::Std(file), options).await
    }

    /// Opens the [DiskStore] at the `path`, or creates a new one if no file exists there.
    ///
    /// # Note
    /// - Uses the default options.
    /// - Returns [Error::UnknownFormat] rather than overwriting an existing non-store file.
    ///
    /// # Errors
    /// - The errors of [DiskStore::open] or [DiskStore::create].
    pub async fn open_or_create(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_or_create_with(path, DiskOptions::default()).await
    }

    /// Opens the [DiskStore] at the `path` with the `options`, or creates a new one if missing.
    ///
    /// # Note
    /// - Returns [Error::UnknownFormat] rather than overwriting an existing non-store file.
    ///
    /// # Errors
    /// - [Error::InvalidOptions] if the `options` aren't valid.
    /// - The errors of [DiskStore::open_with] or [DiskStore::create_with].
    pub async fn open_or_create_with(
        path: impl AsRef<Path>,
        options: DiskOptions,
    ) -> Result<Self, Error> {
        options.validate()?;
        let path: &Path = path.as_ref();
        match Self::open_with(path, options).await {
            Err(Error::Io {
                kind: ErrorKind::NotFound,
                ..
            }) => match Self::create_with(path, options).await {
                Err(Error::Io {
                    kind: ErrorKind::AlreadyExists,
                    ..
                }) => Self::open_with(path, options).await,
                result => result,
            },
            result => result,
        }
    }

    /// Opens the [DiskStore] in the `file`, with the default options.
    ///
    /// # Errors
    /// - The errors of [DiskStore::open_in_with].
    #[cfg(test)]
    pub(crate) async fn open_in(file: StoreFile) -> Result<Self, Error> {
        Self::open_in_with(file, DiskOptions::default()).await
    }

    /// Opens the [DiskStore] in the `file` with the `options`, as [DiskStore::open] does.
    ///
    /// # Errors
    /// - [Error::InvalidOptions] if the `options` aren't valid.
    /// - [Error::Corrupt] if the tree's root page or the map isn't whole.
    /// - [Error::Corrupt] if a page that the log's commits change isn't whole.
    /// - [Error::UnknownFormat] if the file isn't a store.
    pub(crate) async fn open_in_with(file: StoreFile, options: DiskOptions) -> Result<Self, Error> {
        options.validate()?;
        let opened: StoreHeader = StoreHeader::read(&file).await?;
        let map: FreeMap = FreeMap::read(&file, opened.map).await?;
        let mut tree: Tree = Tree::read(&file, opened.root, opened.sequence).await?;
        tree.set_cache_bytes(options.cache_bytes);
        tree.set_compress_values(options.compress_values);
        let store: IndexStore<Tree> = IndexStore::new(tree);
        let segments: Vec<BlockId> =
            LogReader::read_segments(&file, opened.log, opened.salt).await?;
        let mut map_blocks: BlockRuns = BlockRuns::default();
        for block in map.parts().blocks() {
            map_blocks.insert(block.index()..block.index() + 1);
        }
        let mut log_runs: BlockRuns = BlockRuns::default();
        for segment in &segments {
            if segment.index() < StoreHeader::END {
                return Err(Error::Corrupt);
            }
            let run: Range<u64> = LogSegment::run(*segment);
            if run.end > BlockId::MAX_INDEX + 1
                || log_runs.is_overlapping(&run)
                || map_blocks.is_overlapping(&run)
            {
                return Err(Error::Corrupt);
            }
            log_runs.insert(run);
        }
        let root_runs: Vec<Range<u64>> = store.read().root_runs();
        let held = segments.iter().map(|segment| LogSegment::run(*segment));
        let mut allocator: BlockAllocator = BlockAllocator::from_map(map, held);
        for run in &root_runs {
            if run.start < StoreHeader::END
                || allocator.is_free_or_past(run)
                || map_blocks.is_overlapping(run)
                || log_runs.is_overlapping(run)
            {
                return Err(Error::Corrupt);
            }
        }
        Self::replay(&file, &mut allocator, opened, &store).await?;
        let header: StoreHeader =
            if Self::is_clean_open(&file, &mut allocator, &store, opened, &segments).await? {
                opened
            } else {
                Self::reopen(&file, &mut allocator, &store, opened, &segments).await?
            };
        Ok(Self::from_parts(store, file, allocator, header, options))
    }

    /// Checks whether the `opened` store can start on its own log without writing a checkpoint.
    ///
    /// # Note
    /// - It can if the log had no commits, starts at its first segment, and has no blocks on disk.
    /// - It rewrites if a free run before the log fits a segment, so the file stays short.
    async fn is_clean_open(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        store: &IndexStore<Tree>,
        opened: StoreHeader,
        segments: &[BlockId],
    ) -> Result<bool, Error> {
        let is_unused: bool = store.sequence() == opened.sequence
            && opened.log.block == 0
            && opened.log.sequence == opened.sequence
            && segments.len() == 1;
        Ok(is_unused
            && opened.log.segment.index() >= file.blocks().await?
            && !allocator.has_free_run_before(LogSegment::BLOCKS, opened.log.segment))
    }

    /// Applies the commits of the log that the `header` names to the `store`, after its tree.
    ///
    /// # Note
    /// - It reads the pages that the commits change from the `file`.
    /// - It writes changed pages early, so the pages stay within the bytes that the tree keeps.
    /// - They take free blocks of the `allocator`, which holds the log's segments.
    async fn replay(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        header: StoreHeader,
        store: &IndexStore<Tree>,
    ) -> Result<(), Error> {
        let mut reader: LogReader<StoreFile> =
            LogReader::new(file, header.log, header.salt).await?;
        while let Some(record) = reader.next_record().await? {
            if record.sequence() > header.sequence {
                let (sequence, ranges, keys): (u64, Vec<KeyRange>, KeyWrites) = record.into_parts();
                store.replay(file, sequence, ranges, keys).await?;
                Self::write_replayed(file, allocator, store).await?;
            }
        }
        if reader.sequence() < header.sequence {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Writes changed pages of the `store` early, if its pages count for more than its tree keeps.
    ///
    /// # Note
    /// - It's for a replay, which has no log of its own yet. See [DiskStore::write_early].
    /// - The pages take free blocks of the `allocator`. The open's checkpoint syncs them.
    async fn write_replayed(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        store: &IndexStore<Tree>,
    ) -> Result<(), Error> {
        let images: usize = store.read().early_images(Self::EARLY_BYTES);
        for _ in 0..images {
            let Some(plan) = store.read().plan_early_image(Self::EARLY_BYTES) else {
                break;
            };
            let image: TreeImage = plan.encode(|count| allocator.alloc_run(count));
            if image.has_block_conflict() {
                return Err(Error::Corrupt);
            }
            image.write_pages(file).await?;
            store.write().save_early(image);
        }
        Ok(())
    }

    /// Creates the [DiskStore] of the `store` in the `file`, with its latest checkpoint's `header`.
    ///
    /// # Panics
    /// - If the header's log doesn't start at its first segment.
    fn from_parts(
        store: IndexStore<Tree>,
        file: StoreFile,
        allocator: BlockAllocator,
        header: StoreHeader,
        options: DiskOptions,
    ) -> Self {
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
            checkpoints: Checkpoints::new(header),
            options,
        }
    }
}

impl DiskStore {
    //! Properties

    /// Locks the tree for reading.
    #[cfg(test)]
    pub(super) fn tree(&self) -> IndexRead<'_, Tree> {
        self.store.read()
    }

    /// Gets the header of the latest checkpoint.
    #[cfg(test)]
    pub(super) fn latest(&self) -> StoreHeader {
        self.checkpoints.latest()
    }
}

impl DiskStore {
    //! Checkpoints

    /// Writes the pages that changed since the last checkpoint, then a header that names them.
    ///
    /// # Note
    /// - Commits go on while it writes. It has the commits made before it starts writing.
    /// - The commits made before it are durable once it returns.
    /// - One checkpoint is written at a time. Another one waits for it to end.
    /// - It writes nothing if there were no commits since the last checkpoint.
    /// - Then it frees the old blocks of the pages, and the log before it.
    /// - The log before a checkpoint is only freed by a checkpoint or a close.
    ///
    /// # Errors
    /// - The error that failed the store.
    /// - An I/O error if the checkpoint can't be written.
    pub async fn checkpoint(&self) -> Result<(), Error> {
        let turn: CheckpointTurn<'_> = self.checkpoints.turn().await;
        self.log.check()?;
        // The position comes before the image, so every commit after the image is after it.
        let start: LogPosition = self.log.position();
        let latest: StoreHeader = turn.header();
        let Some(image) = self
            .image(latest.sequence, turn.has_unconfirmed_header())
            .await?
        else {
            return Ok(());
        };
        let pending: PendingImage<'_> = PendingImage::new(&self.store, &image);
        self.log.flush_to(image.version()).await?;
        let header: StoreHeader = self.write_next(&turn, latest, start, &image).await?;
        let freed: Vec<BlockId> = pending.save(image);
        self.log.save_map();
        turn.replace(header);
        self.log.trim(start);
        self.log.free(&freed).await;
        Ok(())
    }

    /// Writes a checkpoint each time the log is long, until stopped, failed, or dropped.
    ///
    /// # Note
    /// - It's for a task of its own, beside the tasks that commit.
    /// - Call [DiskStore::stop_checkpoints] to end it gracefully after any active checkpoint.
    /// - It waits until the log after the latest checkpoint is as long as the options set.
    /// - Then it writes a checkpoint as [DiskStore::checkpoint] does, and waits again.
    /// - See [DiskOptions::checkpoint_log_bytes].
    ///
    /// # Errors
    /// - The error that failed the store.
    /// - An I/O error if a checkpoint can't be written.
    pub async fn run_checkpoints(&self) -> Result<(), Error> {
        let len: u64 = self.options.checkpoint_log_bytes;
        while self
            .log
            .grown(len, || {
                let latest: StoreHeader = self.checkpoints.latest();
                (latest.log, latest.sequence)
            })
            .await?
        {
            self.checkpoint().await?;
        }
        Ok(())
    }

    /// Stops [DiskStore::run_checkpoints] after any checkpoint it is writing finishes.
    ///
    /// # Note
    /// - A task waiting for the log to grow wakes and returns `Ok(())`.
    /// - Calling it more than once has no further effect.
    pub fn stop_checkpoints(&self) {
        self.log.stop_grown();
    }

    /// Gets runtime statistics for the store.
    ///
    /// # Note
    /// - Fields are sampled without blocking writes and reflect a recent point in time.
    pub fn stats(&self) -> DiskStats {
        let latest: StoreHeader = self.checkpoints.latest();
        let (durable, log_bytes, total_blocks, free_blocks): (u64, u64, u64, u64) =
            self.log.stats(latest.log.block);
        let cache_bytes: usize = self.store.read().memory_len();
        let checkpoint_sequence: u64 = latest.sequence;
        let durable_sequence: u64 = durable.max(checkpoint_sequence);
        let sequence: u64 = self.store.sequence().max(durable_sequence);
        let block_size: u64 = BlockBuf::BLOCK_SIZE as u64;
        DiskStats {
            sequence,
            durable_sequence,
            checkpoint_sequence,
            file_bytes: total_blocks.saturating_mul(block_size),
            free_bytes: free_blocks.saturating_mul(block_size),
            log_bytes,
            cache_bytes,
        }
    }

    /// Writes a consistent point-in-time backup of the store to a new file at `path`.
    ///
    /// # Note
    /// - Reads, writes, and checkpoints on this store continue while the backup runs.
    /// - The backup file is compacted, durable, and preserves the snapshot sequence number.
    /// - Returns the sequence number captured in the backup.
    /// - Removes the target file if the backup fails or is cancelled.
    ///
    /// # Errors
    /// - An I/O error with `AlreadyExists` if a file already exists at `path`.
    /// - [Error::Corrupt] if a page or value needed from this store isn't whole.
    /// - An I/O error if reading this store or writing the backup file fails.
    pub async fn backup(&self, path: impl AsRef<Path>) -> Result<u64, Error> {
        let path: &Path = path.as_ref();
        let file: StdFile = StdFile::create_async(path.to_path_buf()).await?;
        let mut created: CreatedFile<'_> = CreatedFile { path: Some(path) };
        let file: StoreFile = StoreFile::Std(file);
        let result: Result<u64, Error> = self.backup_to(&file).await;
        file.drain().await;
        drop(file);
        if result.is_ok() {
            created.path = None;
        }
        result
    }

    /// Writes a consistent point-in-time backup of the store into an empty `file`.
    async fn backup_to(&self, file: &StoreFile) -> Result<u64, Error> {
        let snapshot: DiskSnapshot<'_> = self.snapshot();
        let sequence: u64 = snapshot.sequence();
        let mut tree: Tree = Tree::new(sequence, BTreeMap::default());
        tree.set_cache_bytes(self.options.cache_bytes);
        tree.set_compress_values(self.options.compress_values);
        let backup_store: IndexStore<Tree> = IndexStore::new(tree);
        let mut allocator: BlockAllocator = BlockAllocator::new(StoreHeader::END);
        let mut cursor: Bound<Vec<u8>> = Bound::Unbounded;
        let mut batch: Vec<KeyValue> = Vec::default();
        loop {
            let start: Bound<&[u8]> = cursor.as_ref().map(Vec::as_slice);
            snapshot
                .scan_into(
                    start,
                    Bound::Unbounded,
                    Direction::Forward,
                    Self::BACKUP_BATCH,
                    &mut batch,
                )
                .await?;
            if batch.is_empty() {
                break;
            }
            let next_cursor: Vec<u8> = batch.last().expect("checked non-empty").0.clone();
            let mut pending: Option<Vec<KeyValue>> = Some(std::mem::take(&mut batch));
            backup_store
                .retry(file, || {
                    let mut tree = backup_store.write();
                    if let Some(entries) = pending.as_ref()
                        && let Some(missing) =
                            tree.missing(&[], entries.iter().map(|(key, _)| key.as_slice()))
                    {
                        return Err(ReadStop::Missing(missing));
                    }
                    if let Some(entries) = pending.take() {
                        tree.insert_batch(entries);
                    }
                    Ok(())
                })
                .await?;
            Self::write_replayed(file, &mut allocator, &backup_store).await?;
            cursor = Bound::Excluded(next_cursor);
        }
        let _: StoreHeader =
            Self::write_checkpoint(file, &mut allocator, &backup_store, 0, &[]).await?;
        Self::truncate_free(file, &allocator).await?;
        Ok(sequence)
    }

    /// Verifies the on-disk integrity of the latest durable checkpoint of this store.
    ///
    /// # Note
    /// - Reads and commits continue concurrently while verification runs.
    /// - Checks the header, free map, every tree page, every large value checksum, and block map.
    ///
    /// # Errors
    /// - The error that failed the store.
    /// - [Error::Corrupt] if any header, page, large value, or free map invariant is violated.
    /// - An I/O error if reading the store file fails.
    pub async fn verify(&self) -> Result<(), Error> {
        let turn: CheckpointTurn<'_> = self.checkpoints.turn().await;
        self.log.check()?;
        let latest: StoreHeader = turn.header();
        let next_number: u64 = turn.next_number();
        let file: &StoreFile = self.log.file();
        let on_disk: StoreHeader = StoreHeader::read(file).await.map_err(|error| match error {
            Error::UnknownFormat => Error::Corrupt,
            other => other,
        })?;
        let is_unconfirmed: bool = on_disk.number > latest.number
            && on_disk.number < next_number
            && (on_disk.number - latest.number) % StoreHeader::PLACES == 1;
        if on_disk != latest && !is_unconfirmed {
            return Err(Error::Corrupt);
        }
        let _: BlockRuns = Self::verify_checkpoint_in(file, on_disk).await?;
        Ok(())
    }

    /// Compacts fragmented free space online and shrinks the file on disk.
    ///
    /// # Note
    /// - Reads and commits continue concurrently while compaction runs.
    /// - Relocates live pages, large values, free map parts, and log segments into lower blocks.
    /// - Truncates trailing free blocks off the end of the file when done.
    /// - It passes through the tree in steps, until a pass doesn't shrink the file.
    ///
    /// # Errors
    /// - The error that failed the store.
    /// - [Error::Corrupt] if a page, value, or allocator invariant is violated.
    /// - An I/O error if reading, writing, or truncating the file fails.
    pub async fn compact(&self) -> Result<(), Error> {
        let turn: CheckpointTurn<'_> = self.checkpoints.turn().await;
        self.log.check()?;
        if self.store.sequence() > turn.header().sequence || turn.has_unconfirmed_header() {
            self.write_compact_checkpoint(&turn, false).await?;
        }
        for _ in 0..Self::COMPACT_PASSES {
            let len: u64 = self.log.allocator_len();
            let mut cursor: Option<Vec<u8>> = None;
            let mut moved: bool = false;
            loop {
                let (step_moved, is_pass_done): (bool, bool) =
                    self.compact_step(&turn, &mut cursor).await?;
                moved |= step_moved;
                if is_pass_done {
                    break;
                }
            }
            if !moved || self.log.allocator_len() >= len {
                break;
            }
        }
        self.compact_tail(&turn).await
    }

    /// Compacts the file in steps while much of it is free, until stopped, failed, or dropped.
    ///
    /// # Note
    /// - It's for a task of its own, beside the tasks that commit.
    /// - It looks at the file once it starts, then after each checkpoint.
    /// - It compacts while the free blocks are as many as both of the options set.
    /// - Each step takes the turn of checkpoints for a few leaves of the tree, then writes one.
    /// - So commits go on during a step, and checkpoints go on between steps.
    /// - At the end of each pass through the tree, it shrinks the file as [DiskStore::compact] does.
    /// - A pass that moves nothing isn't made again until the free blocks change.
    /// - Call [DiskStore::stop_compaction] to end it gracefully after any step it is taking.
    /// - See [DiskOptions::compact_free_bytes] and [DiskOptions::compact_free_percent].
    ///
    /// # Errors
    /// - The error that failed the store.
    /// - [Error::Corrupt] if a page, value, or allocator invariant is violated.
    /// - An I/O error if reading, writing, or truncating the file fails.
    pub async fn run_compaction(&self) -> Result<(), Error> {
        let mut cursor: Option<Vec<u8>> = None;
        let mut moved: bool = false;
        let mut idle: Option<(u64, u64)> = None;
        while !self.checkpoints.is_stopped() {
            let free: (u64, u64) = (self.log.allocator_len(), self.log.free_summary().1);
            if self.is_fragmented() && idle != Some(free) {
                let turn: CheckpointTurn<'_> = self.checkpoints.turn().await;
                self.log.check()?;
                let (step_moved, is_pass_done): (bool, bool) =
                    self.compact_step(&turn, &mut cursor).await?;
                moved |= step_moved;
                if !is_pass_done {
                    continue;
                }
                self.compact_tail(&turn).await?;
                if mem::take(&mut moved) {
                    continue;
                }
                idle = Some((self.log.allocator_len(), self.log.free_summary().1));
            }
            let latest: u64 = self.checkpoints.latest().number;
            if !self.checkpoints.newer(latest).await {
                break;
            }
        }
        Ok(())
    }

    /// Stops [DiskStore::run_compaction] after any step it is taking.
    ///
    /// # Note
    /// - A task waiting for a checkpoint wakes and returns `Ok(())`.
    /// - Calling it more than once has no further effect.
    pub fn stop_compaction(&self) {
        self.checkpoints.stop_newer();
    }

    /// Checks whether the free blocks are as many as both of the options set.
    fn is_fragmented(&self) -> bool {
        let len: u64 = self.log.allocator_len();
        let (_, free): (Option<u64>, u64) = self.log.free_summary();
        let free_bytes: u64 = free.saturating_mul(BlockBuf::BLOCK_SIZE as u64);
        let percent: u64 = self.options.compact_free_percent as u64;
        free > 0
            && free_bytes >= self.options.compact_free_bytes
            && free.saturating_mul(100) >= len.saturating_mul(percent)
    }

    /// Takes a step of compaction from the `cursor`, and writes a checkpoint if it moved anything.
    ///
    /// # Note
    /// - The pages and the large values at or past the block of the live blocks' count are moved.
    /// - That's as many as the free blocks before it, so they all fit there.
    /// - It gives whether it moved anything, and whether the pass through the tree is done.
    async fn compact_step(
        &self,
        turn: &CheckpointTurn<'_>,
        cursor: &mut Option<Vec<u8>>,
    ) -> Result<(bool, bool), Error> {
        let file: &StoreFile = self.log.file();
        let len: u64 = self.log.allocator_len();
        let (_, free): (Option<u64>, u64) = self.log.free_summary();
        let height: usize = self.store.read().height();
        let budget: usize = (free as usize)
            .saturating_sub(height)
            .min(Self::COMPACT_PAGES);
        if budget == 0 {
            *cursor = None;
            return Ok((false, true));
        }
        let mut step: CompactStep = CompactStep::new(
            cursor.take(),
            len.saturating_sub(free),
            Self::COMPACT_LEAVES,
            budget,
        );
        let attempt = || {
            let result: Result<(), MissingPage> = self.store.write().compact_step(&mut step);
            result.map_err(ReadStop::Missing)
        };
        self.store.retry(file, attempt).await?;
        let (touched, is_pass_done): (usize, bool) = (step.touched(), step.is_pass_done());
        let (next, runs): (Option<Vec<u8>>, Vec<CompactRun>) = step.into_parts();
        *cursor = next;
        let moved_values: usize = self.move_runs(runs).await?;
        let moved: bool = touched > 0 || moved_values > 0;
        if moved {
            self.write_compact_checkpoint(turn, false).await?;
        }
        Ok((moved, is_pass_done))
    }

    /// Moves the large values of the `runs` to free blocks before them, and gives how many moved.
    async fn move_runs(&self, runs: Vec<CompactRun>) -> Result<usize, Error> {
        struct PendingRun<'a> {
            store: &'a IndexStore<Tree>,
            run: Option<(BlockId, u64)>,
        }

        impl Drop for PendingRun<'_> {
            fn drop(&mut self) {
                if let Some((first, count)) = self.run.take()
                    && let Some(mut tree) = self.store.try_write()
                {
                    tree.retire(first.run(count));
                }
            }
        }

        let file: &StoreFile = self.log.file();
        let mut value_buf: Vec<u8> = Vec::default();
        let mut moved: usize = 0;
        for (key, version, old_run) in runs {
            let count: u64 = ValueRun::blocks_for(old_run.len());
            if !self.log.has_free_run_before(count, old_run.first()) {
                continue;
            }
            old_run.read_bytes(file, &mut value_buf).await?;
            let new_first: BlockId = self.log.alloc_run(count);
            let mut pending_run: PendingRun<'_> = PendingRun {
                store: &self.store,
                run: Some((new_first, count)),
            };
            if new_first.index() >= old_run.first().index() {
                pending_run.run = None;
                self.log.free(&new_first.run(count)).await;
                continue;
            }
            let new_run: ValueRun = old_run.moved_to(new_first);
            new_run.write(file, &value_buf).await?;
            let replaced: bool = self
                .store
                .write()
                .replace_run(&key, version, old_run, new_run);
            pending_run.run = None;
            match replaced {
                true => moved += 1,
                false => self.log.free(&new_run.blocks()).await,
            }
        }
        Ok(moved)
    }

    /// Moves the log and the free map to lower blocks if they can go there, then shrinks the file.
    async fn compact_tail(&self, turn: &CheckpointTurn<'_>) -> Result<(), Error> {
        if self.log.segment_to_relocate().is_some() {
            for _ in 0..2 {
                if self.log.segment_to_relocate().is_none() {
                    break;
                }
                self.relocate_log_and_map(turn).await?;
            }
        } else if self.log.map_needs_compaction() {
            self.write_compact_checkpoint(turn, true).await?;
            for _ in 0..2 {
                if self.log.segment_to_relocate().is_none() {
                    break;
                }
                self.relocate_log_and_map(turn).await?;
            }
        }
        let file: &StoreFile = self.log.file();
        let _hold: FlushHold<'_, StoreFile> = self.log.hold_flush().await?;
        let len: u64 = self.log.allocator_len();
        if file.blocks().await? > len {
            file.truncate(BlockId::new(len)).await?;
        }
        Ok(())
    }

    /// Writes a compaction checkpoint, optionally forcing a fresh free map base.
    async fn write_compact_checkpoint(
        &self,
        turn: &CheckpointTurn<'_>,
        force_base: bool,
    ) -> Result<(), Error> {
        let start: LogPosition = self.log.position();
        let latest: StoreHeader = turn.header();
        let plan: ImagePlan = self.store.read().plan_image();
        let mut image: TreeImage = plan.encode(|count| self.log.alloc_run(count));
        if image.has_block_conflict() {
            self.log.free(&image.blocks()).await;
            return Err(Error::Corrupt);
        }
        let map: MapImage = match self.log.map_image_with(image.freed(), &[], force_base) {
            Ok(map) => map,
            Err(error) => {
                self.log.free(&image.blocks()).await;
                return Err(error);
            }
        };
        image.add_map(map);
        let pending: PendingImage<'_> = PendingImage::new(&self.store, &image);
        self.log.flush_to(image.version()).await?;
        let header: StoreHeader = self.write_next(turn, latest, start, &image).await?;
        let freed: Vec<BlockId> = pending.save(image);
        self.log.save_map();
        turn.replace(header);
        self.log.trim(start);
        self.log.free(&freed).await;
        Ok(())
    }

    /// Relocates the active log segment and free map base into lower blocks atomically.
    async fn relocate_log_and_map(&self, turn: &CheckpointTurn<'_>) -> Result<(), Error> {
        struct PendingSegment<'a> {
            store: &'a IndexStore<Tree>,
            segment: Option<BlockId>,
        }

        impl Drop for PendingSegment<'_> {
            fn drop(&mut self) {
                if let Some(segment) = self.segment.take()
                    && let Some(mut tree) = self.store.try_write()
                {
                    tree.retire(segment.run(LogSegment::BLOCKS));
                }
            }
        }

        const MAX_ATTEMPTS: usize = 3;
        let file: &StoreFile = self.log.file();
        for _ in 0..MAX_ATTEMPTS {
            let (hold, durable): (FlushHold<'_, StoreFile>, u64) = self.log.hold_clean().await?;
            let plan: ImagePlan = self.store.read().plan_image();
            if plan.version() != durable {
                continue;
            }
            let Some((segment_count, highest)) = self.log.segment_to_relocate() else {
                return Ok(());
            };
            let new_segment: BlockId = self.log.alloc_run(LogSegment::BLOCKS);
            let mut pending_segment: PendingSegment<'_> = PendingSegment {
                store: &self.store,
                segment: Some(new_segment),
            };
            if segment_count == 1 && new_segment.index() >= highest.index() {
                pending_segment.segment = None;
                self.log.free(&new_segment.run(LogSegment::BLOCKS)).await;
                return Ok(());
            }
            let mut image: TreeImage = plan.encode(|count| self.log.alloc_run(count));
            if image.has_block_conflict() {
                self.log.free(&image.blocks()).await;
                pending_segment.segment = None;
                self.log.free(&new_segment.run(LogSegment::BLOCKS)).await;
                return Err(Error::Corrupt);
            }
            let extra: [Range<u64>; 1] = [LogSegment::run(new_segment)];
            let map: MapImage = match self.log.map_image_with(image.freed(), &extra, true) {
                Ok(map) => map,
                Err(error) => {
                    self.log.free(&image.blocks()).await;
                    pending_segment.segment = None;
                    self.log.free(&new_segment.run(LogSegment::BLOCKS)).await;
                    return Err(error);
                }
            };
            image.add_map(map);
            let latest: StoreHeader = turn.header();
            let (new_number, new_start): (u64, LogPosition) =
                hold.next_segment_position(new_segment, durable);
            let pending: PendingImage<'_> = PendingImage::new(&self.store, &image);
            // Clear the first block of the new segment so no stale header remains on disk.
            file.write(new_segment, BlockBuf::new(1)).await?;
            let header: StoreHeader = self.write_next(turn, latest, new_start, &image).await?;
            pending_segment.segment = None;
            let freed: Vec<BlockId> = pending.save(image);
            self.log.save_map();
            turn.replace(header);
            hold.finish_switch(new_segment, new_number, new_start.block);
            self.log.free(&freed).await;
            return Ok(());
        }
        Ok(())
    }

    /// Verifies the integrity of a closed store file at `path` without modifying it.
    ///
    /// # Note
    /// - Checks the header, free map, every tree page, every large value checksum, and the WAL.
    /// - Acquires an exclusive lock on the file so it does not race with an open store.
    ///
    /// # Errors
    /// - [Error::FileInUse] if another store holds the file open.
    /// - [Error::UnknownFormat] if the file does not contain a valid store header.
    /// - [Error::Corrupt] if any page, large value, free map, or log record is corrupt.
    /// - An I/O error if opening or reading the file fails.
    pub async fn verify_file(path: impl AsRef<Path>) -> Result<(), Error> {
        let file: StdFile = StdFile::open_async(path.as_ref().to_path_buf()).await?;
        let file: StoreFile = StoreFile::Std(file);
        let result: Result<(), Error> = Self::verify_in(&file).await;
        file.drain().await;
        result
    }

    /// Verifies every on-disk structure of `file`, including its WAL, without modifying it.
    pub(crate) async fn verify_in(file: &StoreFile) -> Result<(), Error> {
        let header: StoreHeader = StoreHeader::read(file).await?;
        let used: BlockRuns = Self::verify_checkpoint_in(file, header).await?;
        let segments: Vec<BlockId> =
            LogReader::read_segments(file, header.log, header.salt).await?;
        let mut log_runs: BlockRuns = BlockRuns::default();
        for segment in &segments {
            if segment.index() < StoreHeader::END {
                return Err(Error::Corrupt);
            }
            let run: Range<u64> = LogSegment::run(*segment);
            if run.end > BlockId::MAX_INDEX + 1
                || log_runs.is_overlapping(&run)
                || used.is_overlapping(&run)
            {
                return Err(Error::Corrupt);
            }
            log_runs.insert(run);
        }
        let mut reader: LogReader<StoreFile> =
            LogReader::new(file, header.log, header.salt).await?;
        while reader.next_record().await?.is_some() {}
        if reader.sequence() < header.sequence {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Verifies the free map, full tree, large values, and exact block partition of `header`.
    async fn verify_checkpoint_in(
        file: &StoreFile,
        header: StoreHeader,
    ) -> Result<BlockRuns, Error> {
        struct VerifyFrame {
            block: BlockId,
            level: Option<u8>,
            low: Option<Vec<u8>>,
            high: Option<Vec<u8>>,
        }

        let map: FreeMap = FreeMap::read(file, header.map).await?;
        let mut used: BlockRuns = BlockRuns::default();
        for block in map.parts().blocks() {
            let run: Range<u64> = block.index()..block.index() + 1;
            if block.index() < StoreHeader::END || used.is_overlapping(&run) {
                return Err(Error::Corrupt);
            }
            used.insert(run);
        }
        let allocator: BlockAllocator = BlockAllocator::from_map(map, Vec::default());
        let mut stack: Vec<VerifyFrame> = vec![VerifyFrame {
            block: header.root,
            level: None,
            low: None,
            high: None,
        }];
        let mut value_buf: Vec<u8> = Vec::default();
        while let Some(frame) = stack.pop() {
            let (page, children, blocks) = Tree::read_page(file, frame.block).await?;
            if frame.level.is_some_and(|expected| page.level() != expected) {
                return Err(Error::Corrupt);
            }
            if !Self::page_fits_bounds(
                &page,
                frame.low.as_deref(),
                frame.high.as_deref(),
                header.sequence,
            ) {
                return Err(Error::Corrupt);
            }
            for block in blocks {
                let run: Range<u64> = block.index()..block.index() + 1;
                if allocator.is_free_or_past(&run) || used.is_overlapping(&run) {
                    return Err(Error::Corrupt);
                }
                used.insert(run);
            }
            match page {
                Page::Leaf(leaf) => {
                    for run in leaf.runs() {
                        let start: u64 = run.first().index();
                        let end: u64 = start
                            .checked_add(ValueRun::blocks_for(run.len()))
                            .ok_or(Error::Corrupt)?;
                        let range: Range<u64> = start..end;
                        if allocator.is_free_or_past(&range) || used.is_overlapping(&range) {
                            return Err(Error::Corrupt);
                        }
                        used.insert(range);
                        run.read(file, &mut value_buf).await?;
                    }
                }
                Page::Inner(inner) => {
                    let child_level: u8 = inner.level() - 1;
                    let keys: &[Vec<u8>] = inner.keys();
                    for index in (0..children.len()).rev() {
                        let low: Option<Vec<u8>> = index
                            .checked_sub(1)
                            .map_or_else(|| frame.low.clone(), |at| Some(keys[at].clone()));
                        let high: Option<Vec<u8>> = keys
                            .get(index)
                            .map_or_else(|| frame.high.clone(), |key| Some(key.clone()));
                        stack.push(VerifyFrame {
                            block: children[index],
                            level: Some(child_level),
                            low,
                            high,
                        });
                    }
                }
            }
        }
        let total: u64 = allocator.len() - StoreHeader::END;
        if used.blocks() + allocator.free_blocks() != total {
            return Err(Error::Corrupt);
        }
        Ok(used)
    }

    /// Checks whether a verified `page` lies within `[low, high)` and `max_version`.
    fn page_fits_bounds(
        page: &Page,
        low: Option<&[u8]>,
        high: Option<&[u8]>,
        max_version: u64,
    ) -> bool {
        match page {
            Page::Leaf(leaf) => {
                if leaf.max_version().is_some_and(|max| max > max_version) {
                    return false;
                }
                let (Some(first), Some(last)) = (leaf.entries().first(), leaf.entries().last())
                else {
                    return true;
                };
                low.is_none_or(|low| first.key.as_slice() >= low)
                    && high.is_none_or(|high| last.key.as_slice() < high)
            }
            Page::Inner(inner) => {
                let (Some(first), Some(last)) = (inner.keys().first(), inner.keys().last()) else {
                    return true;
                };
                low.is_none_or(|low| first.as_slice() > low)
                    && high.is_none_or(|high| last.as_slice() < high)
            }
        }
    }

    /// Runs `action` in a transaction, retrying on [Error::Conflict].
    pub async fn transact<'s, T, F, Fut>(&'s self, action: F) -> Result<T, Error>
    where
        F: FnMut(TransactGuard<DiskTransaction<'s>>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        transact::run(self, action).await
    }

    /// Runs `action` in a transaction with `options`, retrying on [Error::Conflict].
    pub async fn transact_with<'s, T, F, Fut>(
        &'s self,
        options: TransactOptions,
        action: F,
    ) -> Result<T, Error>
    where
        F: FnMut(TransactGuard<DiskTransaction<'s>>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        transact::run_with(self, options, action).await
    }

    /// Makes an image of the changed pages, unless there were no commits after the `latest` one.
    ///
    /// # Note
    /// - Its pages take free blocks of the file. So does its map of the free blocks.
    /// - The map is made once the tree is unlocked, so commits don't wait for it.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the retired blocks disagree with the block allocator.
    async fn image(&self, latest: u64, force: bool) -> Result<Option<TreeImage>, Error> {
        let Some(mut image) = self.pages_image(latest, force) else {
            return Ok(None);
        };
        if image.has_block_conflict() {
            self.log.free(&image.blocks()).await;
            return Err(Error::Corrupt);
        }
        let map: MapImage = match self.log.map_image(image.freed()) {
            Ok(map) => map,
            Err(error) => {
                self.log.free(&image.blocks()).await;
                return Err(error);
            }
        };
        image.add_map(map);
        Ok(Some(image))
    }

    /// Makes an image of the changed pages without a map, as [DiskStore::image] does.
    ///
    /// # Note
    /// - Captures the changed page handles under the tree's read lock, then encodes off-lock.
    fn pages_image(&self, latest: u64, force: bool) -> Option<TreeImage> {
        let plan: ImagePlan = {
            let tree: IndexRead<Tree> = self.store.read();
            if !force && tree.version() == latest {
                return None;
            }
            tree.plan_image()
        };
        Some(plan.encode(|count| self.log.alloc_run(count)))
    }

    /// Writes the checkpoint of the `image` after the `latest` one.
    ///
    /// # Note
    /// - Its header names the image's root page, and the log from the `start` on.
    async fn write_next(
        &self,
        turn: &CheckpointTurn<'_>,
        latest: StoreHeader,
        start: LogPosition,
        image: &TreeImage,
    ) -> Result<StoreHeader, Error> {
        let file: &StoreFile = self.log.file();
        image.write(file).await?;
        let header: StoreHeader = StoreHeader {
            number: turn.take_number(),
            sequence: image.version(),
            root: image.root(),
            map: image.map(),
            log: start,
            salt: latest.salt,
        };
        header.write(file).await?;
        Ok(header)
    }

    /// Writes a checkpoint of the tree of the `store`, whose header has the `number`.
    ///
    /// # Note
    /// - Its pages, its map of the free blocks and a new log take free blocks of the `allocator`.
    /// - The old log's `segments` are free in its map. Free them once it returns.
    /// - Its pages are synced before the header is written. Then the header is synced.
    /// - The blocks that it frees go back to the `allocator`.
    async fn write_checkpoint(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        store: &IndexStore<Tree>,
        number: u64,
        segments: &[BlockId],
    ) -> Result<StoreHeader, Error> {
        let image: TreeImage = Self::image_with_map(allocator, store, segments)?;
        image.write(file).await?;
        let header: StoreHeader = Self::write_header(file, allocator, number, &image).await?;
        let free: Vec<BlockId> = store.write().save(image);
        for block in free {
            allocator.free_run(block.index()..block.index() + 1);
        }
        allocator.save_map();
        Ok(header)
    }

    /// Makes an image of the changed pages of the tree of the `store`, with a map of free blocks.
    ///
    /// # Note
    /// - Its pages and its map take free blocks of the `allocator`.
    /// - The old log's `segments` are free in the map.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the retired blocks or segments disagree with the block allocator.
    fn image_with_map(
        allocator: &mut BlockAllocator,
        store: &IndexStore<Tree>,
        segments: &[BlockId],
    ) -> Result<TreeImage, Error> {
        let plan: ImagePlan = store.read().plan_image();
        let mut image: TreeImage = plan.encode(|count| allocator.alloc_run(count));
        if image.has_block_conflict() {
            return Err(Error::Corrupt);
        }
        let freed = image
            .freed()
            .iter()
            .map(|block| block.index()..block.index() + 1);
        let log = segments.iter().map(|segment| LogSegment::run(*segment));
        let map: MapImage = allocator.try_map_image(freed.chain(log))?;
        image.add_map(map);
        Ok(image)
    }

    /// Writes the header with the `number`, which names the root page and the map of the `image`.
    ///
    /// # Note
    /// - The header also names a new log, whose first segment takes free blocks of the `allocator`.
    /// - The header is synced.
    async fn write_header(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        number: u64,
        image: &TreeImage,
    ) -> Result<StoreHeader, Error> {
        let log: LogPosition = LogPosition {
            segment: allocator.alloc_run(LogSegment::BLOCKS),
            block: 0,
            sequence: image.version(),
        };
        let header: StoreHeader = StoreHeader {
            number,
            sequence: image.version(),
            root: image.root(),
            map: image.map(),
            log,
            salt: LogRecord::new_salt()?,
        };
        header.write(file).await?;
        Ok(header)
    }

    /// Writes a checkpoint of the `store` with a new log, after the `opened` one.
    ///
    /// # Note
    /// - It only writes pages if the old log has commits after the opened checkpoint.
    /// - Then it frees the old log's `segments`.
    async fn reopen(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        store: &IndexStore<Tree>,
        opened: StoreHeader,
        segments: &[BlockId],
    ) -> Result<StoreHeader, Error> {
        let number: u64 = opened.number + 1;
        let header: StoreHeader =
            Self::write_checkpoint(file, allocator, store, number, segments).await?;
        Self::free(file, allocator, segments).await?;
        Ok(header)
    }

    /// Frees the `segments` of an old log, then cuts the free blocks at the end off the `file`.
    async fn free(
        file: &StoreFile,
        allocator: &mut BlockAllocator,
        segments: &[BlockId],
    ) -> Result<(), Error> {
        for segment in segments {
            allocator.free_run(LogSegment::run(*segment));
        }
        Self::truncate_free(file, allocator).await
    }

    /// Cuts the free blocks at the end off the `file`.
    async fn truncate_free(file: &StoreFile, allocator: &BlockAllocator) -> Result<(), Error> {
        if file.blocks().await? > allocator.len() {
            file.truncate(BlockId::new(allocator.len())).await?;
        }
        Ok(())
    }
}

impl DiskStore {
    //! Early Writes

    /// Writes changed pages early, if the tree's pages count for more bytes than it keeps.
    ///
    /// # Note
    /// - It waits for no checkpoint. A checkpoint that is being written writes the pages.
    /// - It writes them an image at a time. Each is small, so the tree is locked for a short time.
    /// - Once they're written, they can be dropped from memory. A crash leaves them unnamed.
    /// - A failed write leaves them in memory, for the next checkpoint to write.
    pub(super) async fn write_early(&self) {
        let images: usize = self.store.read().early_images(Self::EARLY_BYTES);
        if images == 0 {
            return;
        }
        let Some(_turn) = self.checkpoints.try_turn() else {
            return;
        };
        for _ in 0..images {
            if !self.write_early_image().await {
                return;
            }
        }
    }

    /// Writes an image of changed pages early, as [DiskStore::write_early] does.
    ///
    /// # Note
    /// - It gives false if there was no page to write, or the write failed.
    async fn write_early_image(&self) -> bool {
        let Some(plan): Option<EarlyPlan> = self.store.read().plan_early_image(Self::EARLY_BYTES)
        else {
            return false;
        };
        let image: TreeImage = plan.encode(|count| self.log.alloc_run(count));
        if image.has_block_conflict() {
            self.log.free(&image.blocks()).await;
            return false;
        }
        let pending: PendingImage<'_> = PendingImage::new(&self.store, &image);
        let written: Result<(), Error> = image.write_pages(self.log.file()).await;
        if written.is_ok() {
            pending.save_early(image);
        }
        written.is_ok()
    }

    /// Gets the log.
    pub(super) fn log(&self) -> &Log<StoreFile> {
        &self.log
    }
}

impl DiskStore {
    //! Close

    /// Makes every commit durable, writes a checkpoint, then closes the store's file.
    ///
    /// # Note
    /// - The checkpoint is only written if there were commits since the last one.
    /// - The file is closed, and free for another store, even if this gives an error.
    ///
    /// # Errors
    /// - The error that failed the store, unless every commit was durable before it failed.
    /// - An I/O error if the checkpoint can't be written.
    pub async fn close(self) -> Result<(), Error> {
        let result: Result<(), Error> = self.log.sync().await;
        let (latest, next_number): (StoreHeader, u64) = self.checkpoints.into_parts();
        let (file, mut allocator, segments) = self.log.into_parts();
        let closed: Result<(), Error> = match result {
            Err(error) => Err(error),
            Ok(())
                if self.store.sequence() == latest.sequence && next_number == latest.number + 1 =>
            {
                Self::truncate_free(&file, &allocator).await
            }
            Ok(()) => {
                match Self::write_checkpoint(
                    &file,
                    &mut allocator,
                    &self.store,
                    next_number,
                    &segments,
                )
                .await
                {
                    Ok(_) => Self::free(&file, &mut allocator, &segments).await,
                    Err(error) => Err(error),
                }
            }
        };
        file.drain().await;
        closed
    }
}

impl Store for DiskStore {
    type Transaction<'a> = DiskTransaction<'a>;
    type Snapshot<'a> = DiskSnapshot<'a>;

    fn begin_with_isolation(&self, isolation: Isolation) -> DiskTransaction<'_> {
        DiskTransaction::new(self.store.begin(isolation, self.log.file()), self)
    }

    fn snapshot(&self) -> DiskSnapshot<'_> {
        DiskSnapshot::new(&self.store, self.log.file())
    }

    fn sequence(&self) -> u64 {
        self.store.sequence()
    }

    async fn sync(&self) -> Result<(), Error> {
        self.log.sync().await
    }
}

impl DiskStore {
    //! Fast-Path Reads

    /// Reads one `key` under a single read lock, pinning only when loading a stored large value.
    async fn read_one(&self, key: &[u8], mut buffer: Option<&mut Vec<u8>>) -> Result<bool, Error> {
        let fast: Option<ValueRead<(ValueRun, PinnedVersion<'_, Tree>)>> = {
            let tree: IndexRead<Tree> = self.store.read();
            match tree.get(key) {
                Ok(entry) => Some(ValueRead::new(
                    entry.map(|entry| entry.value),
                    buffer.as_deref_mut(),
                    |run| (run, PinnedVersion::new(&self.store, &tree)),
                )),
                Err(_) => None,
            }
        };
        let read: ValueRead<(ValueRun, PinnedVersion<'_, Tree>)> = match fast {
            Some(read) => read,
            None => {
                let attempt = || {
                    let tree: IndexRead<Tree> = self.store.read();
                    let entry = tree.get(key).map_err(ReadStop::Missing)?;
                    Ok(ValueRead::new(
                        entry.map(|entry| entry.value),
                        buffer.as_deref_mut(),
                        |run| (run, PinnedVersion::new(&self.store, &tree)),
                    ))
                };
                self.store.retry(self.log.file(), attempt).await?
            }
        };
        match (read, buffer) {
            (ValueRead::Stored((run, pinned)), Some(buf)) => {
                Tree::read_value(self.log.file(), run, buf).await?;
                drop(pinned);
                Ok(true)
            }
            (ValueRead::Stored(_), None) => Ok(true),
            (ValueRead::Done(exists), _) => Ok(exists),
        }
    }
}

impl Get for DiskStore {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read_one(key, Some(value)).await
    }
}

impl Exists for DiskStore {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read_one(key, None).await
    }
}

impl GetMany for DiskStore {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        if keys.is_empty() {
            values.clear();
            return Ok(());
        }
        {
            let tree: IndexRead<Tree> = self.store.read();
            let mut inline: Vec<Option<&[u8]>> = Vec::with_capacity(keys.len());
            let mut fast: bool = true;
            for key in keys {
                match tree.get(key) {
                    Ok(Some(entry)) => match entry.value {
                        IndexValue::Bytes(bytes) => inline.push(Some(bytes)),
                        IndexValue::Stored(_) => {
                            fast = false;
                            break;
                        }
                    },
                    Ok(None) => inline.push(None),
                    Err(_) => {
                        fast = false;
                        break;
                    }
                }
            }
            if fast {
                for (index, found) in inline.into_iter().enumerate() {
                    Buffers::set_value(values, index, found);
                }
                values.truncate(keys.len());
                return Ok(());
            }
        }
        self.snapshot().get_many_into(keys, values).await
    }
}

impl Scan for DiskStore {
    async fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> Result<(), Error> {
        if limit == 0 || Bounds::is_empty(start, end) {
            entries.clear();
            return Ok(());
        }
        {
            let tree: IndexRead<Tree> = self.store.read();
            let mut found: Vec<(&[u8], &[u8])> = Vec::with_capacity(limit.min(1024));
            let mut fast: bool = true;
            for item in tree.range(start, end, direction).take(limit) {
                match item {
                    Ok((key, entry)) => match entry.value {
                        IndexValue::Bytes(bytes) => found.push((key, bytes)),
                        IndexValue::Stored(_) => {
                            fast = false;
                            break;
                        }
                    },
                    Err(_) => {
                        fast = false;
                        break;
                    }
                }
            }
            if fast {
                let count: usize = found.len();
                for (index, (key, value)) in found.into_iter().enumerate() {
                    Buffers::set_entry(entries, index, key, value);
                }
                entries.truncate(count);
                return Ok(());
            }
        }
        self.snapshot()
            .scan_into(start, end, direction, limit, entries)
            .await
    }
}

impl ScanKeys for DiskStore {
    async fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        if limit == 0 || Bounds::is_empty(start, end) {
            keys.clear();
            return Ok(());
        }
        {
            let tree: IndexRead<Tree> = self.store.read();
            let mut found: Vec<&[u8]> = Vec::with_capacity(limit.min(1024));
            let mut fast: bool = true;
            for item in tree.range(start, end, direction).take(limit) {
                match item {
                    Ok((key, _)) => found.push(key),
                    Err(_) => {
                        fast = false;
                        break;
                    }
                }
            }
            if fast {
                let count: usize = found.len();
                for (index, key) in found.into_iter().enumerate() {
                    Buffers::set_key(keys, index, key);
                }
                keys.truncate(count);
                return Ok(());
            }
        }
        self.snapshot()
            .scan_keys_into(start, end, direction, limit, keys)
            .await
    }
}

impl CountRange for DiskStore {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        if Bounds::is_empty(start, end) {
            return Ok(0);
        }
        {
            let tree: IndexRead<Tree> = self.store.read();
            let mut count: u64 = 0;
            let mut fast: bool = true;
            for item in tree.range(start, end, Direction::Forward) {
                match item {
                    Ok(_) => count += 1,
                    Err(_) => {
                        fast = false;
                        break;
                    }
                }
            }
            if fast {
                return Ok(count);
            }
        }
        self.snapshot().count_range(start, end).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BlockBuf, BlockChain, FaultFile, TempPath, ValueRun};
    use crate::store::suite::block_on;
    use crate::transact::{Durability, Transaction};
    use crate::{
        Delete, DeleteRange, Direction, Exists, Get, GetMany, KeyValue, Scan, ScanKeys, Set,
        SetStamped,
    };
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

    /// Creates a store in a new file in memory, with a small cache.
    fn new_small_cache_store() -> DiskStore {
        let file: StoreFile = StoreFile::Fault(FaultFile::new());
        block_on(DiskStore::create_in_with(file, DiskOptions::SMALL_CACHE)).unwrap()
    }

    /// Gets the number of blocks of the file at the `path`.
    fn blocks(path: &TempPath) -> usize {
        std::fs::metadata(path.path()).unwrap().len() as usize / BlockBuf::BLOCK_SIZE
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
        assert!(block_on(store.set_stamped(b"s", b"", b"2")).is_ok());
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
    fn invalid_options_fail_before_opening_file() {
        let path: TempPath = TempPath::new("invalid_options_fail_before_opening_file");
        let bad_cache: DiskOptions = DiskOptions {
            cache_bytes: 0,
            ..DiskOptions::default()
        };
        let bad_log: DiskOptions = DiskOptions {
            checkpoint_log_bytes: 0,
            ..DiskOptions::default()
        };
        assert_eq!(
            block_on(DiskStore::create_with(path.path(), bad_cache)).unwrap_err(),
            Error::InvalidOptions
        );
        assert!(!path.path().exists());
        assert_eq!(
            block_on(DiskStore::open_with(path.path(), bad_log)).unwrap_err(),
            Error::InvalidOptions
        );
        let file: FaultFile = FaultFile::new();
        assert_eq!(
            block_on(DiskStore::create_in_with(
                StoreFile::Fault(file.clone()),
                bad_cache
            ))
            .unwrap_err(),
            Error::InvalidOptions
        );
        assert_eq!(
            block_on(DiskStore::open_in_with(StoreFile::Fault(file), bad_log)).unwrap_err(),
            Error::InvalidOptions
        );
    }

    #[test]
    fn create_writes_a_header_a_root_and_a_map() {
        let path: TempPath = TempPath::new("create_writes_a_header_a_root_and_a_map");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let StoreFile::Std(file) = store.log().file() else {
            panic!("the store isn't of a file on the file system");
        };
        let bytes: Vec<u8> = file.contents();
        assert_eq!(bytes.len(), 4 * BlockBuf::BLOCK_SIZE);
        assert_eq!(&bytes[..4], b"kvio");
        for block in [2, 3] {
            let mark: &[u8] = &bytes[block * BlockBuf::BLOCK_SIZE + 4..][..4];
            assert_eq!(mark, b"kvch", "block: {block}");
        }
        assert_eq!(store.header().map, BlockId::new(3));
    }

    #[test]
    fn immediate_commit_is_logged() {
        let path: TempPath = TempPath::new("immediate_commit_is_logged");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
        assert_eq!(blocks(&path), 6);
    }

    #[test]
    fn deferred_commit_is_logged_by_sync() {
        let path: TempPath = TempPath::new("deferred_commit_is_logged_by_sync");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
        assert_eq!(blocks(&path), 4);
        assert_eq!(block_on(store.sync()), Ok(()));
        assert_eq!(blocks(&path), 6);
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
        assert_eq!(blocks(&path), 4);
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
        assert!(blocks(&path) > len, "the open writes a checkpoint");
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!((store.sequence(), entries(&store)), (8, before));
    }

    #[test]
    fn reopen_keeps_large_values() {
        let path: TempPath = TempPath::new("reopen_keeps_large_values");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let large: Vec<u8> = (0..50_000).map(|index| index as u8).collect();
        assert_eq!(block_on(store.set(b"a", &large)), Ok(()));
        assert_eq!(block_on(store.set(b"b", b"1")), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let expected: Vec<KeyValue> = vec![entry(b"a", &large), entry(b"b", b"2")];
        for _ in 0..2 {
            let store: DiskStore = open(&path).unwrap();
            assert_eq!(entries(&store), expected);
        }
    }

    #[test]
    fn reopen_without_commits_doesnt_grow_the_file() {
        let path: TempPath = TempPath::new("reopen_without_commits_doesnt_grow_the_file");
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
        assert!(
            blocks(&path) <= len,
            "len: {}, before: {len}",
            blocks(&path)
        );
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), vec![entry(b"a", b"1"), entry(b"b", b"2")]);
    }

    #[test]
    fn open_an_empty_store_doesnt_grow_the_file() {
        let path: TempPath = TempPath::new("open_an_empty_store_doesnt_grow_the_file");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.close()), Ok(()));
        let len: usize = blocks(&path);
        assert!(len < LogSegment::BLOCKS as usize, "len: {len}");
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(blocks(&path), len);
        assert_eq!(store.latest().number, 0);
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), vec![entry(b"a", b"1")]);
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
    fn close_cuts_off_free_blocks_after_a_checkpoint() {
        let path: TempPath = TempPath::new("close_cuts_off_free_blocks_after_a_checkpoint");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let large: Vec<u8> = vec![1; 2 * LogSegment::RECORD_BLOCKS as usize * BlockBuf::BLOCK_SIZE];
        assert_eq!(block_on(store.set(b"a", &large)), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(block_on(store.delete(b"a")), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let before: usize = blocks(&path);
        assert!(before > 3 * LogSegment::BLOCKS as usize, "before: {before}");
        assert_eq!(block_on(store.close()), Ok(()));
        let after: usize = blocks(&path);
        assert!(after < before, "before: {before}, after: {after}");
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), Vec::<KeyValue>::default());
    }

    #[test]
    fn replay_keeps_the_pages_within_the_cache() {
        let options: DiskOptions = DiskOptions::SMALL_CACHE;
        let fault: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(fault.clone()))).unwrap();
        for round in 0..10_u64 {
            let transaction: DiskTransaction<'_> = store.begin();
            for number in round * 100..(round + 1) * 100 {
                let (key, value): ([u8; 8], [u8; 100]) = (number.to_be_bytes(), [round as u8; 100]);
                assert_eq!(block_on(transaction.set(&key, &value)), Ok(()));
            }
            assert!(block_on(transaction.commit()).is_ok());
        }
        let expected: Vec<KeyValue> = entries(&store);
        drop(store);
        let file: StoreFile = StoreFile::Fault(fault);
        let opened: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
        let map: FreeMap = block_on(FreeMap::read(&file, opened.map)).unwrap();
        let read = Tree::read(&file, opened.root, opened.sequence);
        let mut tree: Tree = block_on(read).unwrap();
        tree.set_cache_bytes(options.cache_bytes);
        let store: IndexStore<Tree> = IndexStore::new(tree);
        let segments = LogReader::read_segments(&file, opened.log, opened.salt);
        let segments: Vec<BlockId> = block_on(segments).unwrap();
        let held = segments.iter().map(|segment| LogSegment::run(*segment));
        let mut allocator: BlockAllocator = BlockAllocator::from_map(map, held);
        let replay = DiskStore::replay(&file, &mut allocator, opened, &store);
        assert_eq!(block_on(replay), Ok(()));
        let len: usize = store.read().memory_len();
        assert!(store.read().is_counted() && store.read().is_placed());
        assert!(len <= options.cache_bytes, "len: {len}");
        assert_eq!(store.read().version(), 10);
        drop(store);
        let store: DiskStore = block_on(DiskStore::open_in_with(file, options)).unwrap();
        assert_eq!(entries(&store), expected);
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
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(b"a".to_vec(), Some(b"fake".to_vec()));
        let mut fake_record: Vec<u8> = Vec::default();
        LogRecord::encode(&mut fake_record, 0, 2, &[], &keys);
        let mut fake: Vec<u8> = Vec::default();
        LogRecord::encode_flush(&mut fake, 0, &fake_record);
        let pad: usize = BlockBuf::BLOCK_SIZE - LogRecord::FLUSH_HEADER_LEN - 54;
        let value: Vec<u8> = [vec![1; pad], fake].concat();
        assert_eq!(block_on(store.set(b"v", &value)), Ok(()));
        tear(&file, BlockId::new(store.records().index() + 1), 100);
        drop(store);
        let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap();
        assert_eq!(
            (store.sequence(), entries(&store)),
            (1, vec![entry(b"a", b"1")])
        );
    }

    #[test]
    fn open_fails_on_mid_log_corruption() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
        let middle: BlockId = BlockId::new(store.records().index() + 1);
        drop(store);
        tear(&file, middle, 30);
        let broken = block_on(DiskStore::open_in(StoreFile::Fault(file)));
        assert_eq!(broken.unwrap_err(), Error::Corrupt);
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
    fn open_a_broken_root() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        let root: BlockId = store.header().root;
        drop(store);
        tear(&file, root, 100);
        let broken = block_on(DiskStore::open_in(StoreFile::Fault(file)));
        assert_eq!(broken.unwrap_err(), Error::Corrupt);
    }

    /// Reads the run of the first large value of the root of the store in the `file`.
    fn first_run(file: &FaultFile) -> ValueRun {
        let header: StoreHeader = block_on(StoreHeader::read(file)).unwrap();
        let (bytes, _): (Vec<u8>, Vec<BlockId>) =
            block_on(BlockChain::read(file, header.root)).unwrap();
        let Some((Page::Leaf(leaf), _)) = Page::decode(&bytes) else {
            panic!("the root isn't a leaf");
        };
        leaf.runs().next().unwrap()
    }

    #[test]
    fn open_a_broken_map() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let map: BlockId = store.header().map;
        drop(store);
        tear(&file, map, 30);
        let broken = block_on(DiskStore::open_in(StoreFile::Fault(file)));
        assert_eq!(broken.unwrap_err(), Error::Corrupt);
    }

    #[test]
    fn a_broken_value_fails_only_its_reads() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        assert_eq!(block_on(store.set(b"a", &[7; 10_000])), Ok(()));
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let run: ValueRun = first_run(&file);
        assert_eq!(run.blocks().len(), 3);
        tear(&file, run.blocks()[1], 100);
        let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap();
        let all: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
        let broken: [Result<(), Error>; 2] = [
            block_on(store.get(b"a")).map(drop),
            block_on(store.scan(all.0, all.1, Direction::Forward, 10)).map(drop),
        ];
        assert_eq!(broken, [Err(Error::Corrupt); 2]);
        assert_eq!(block_on(store.exists(b"a")), Ok(true));
        assert_eq!(block_on(store.get(b"b")), Ok(Some(b"2".to_vec())));
        let keys = block_on(store.scan_keys(all.0, all.1, Direction::Forward, 10));
        assert_eq!(keys, Ok(vec![b"a".to_vec(), b"b".to_vec()]));
        let snapshot: DiskSnapshot<'_> = store.snapshot();
        let mut values: Vec<Option<Vec<u8>>> = vec![Some(b"keep".to_vec())];
        let failed: Error =
            block_on(snapshot.get_many_into(&[b"b", b"a"], &mut values)).unwrap_err();
        assert_eq!(failed, Error::Corrupt);
        assert_eq!(values, vec![Some(b"keep".to_vec())]);
        let mut scanned: Vec<KeyValue> = vec![entry(b"keep", b"value")];
        let failed: Error =
            block_on(snapshot.scan_into(all.0, all.1, Direction::Forward, 10, &mut scanned))
                .unwrap_err();
        assert_eq!(failed, Error::Corrupt);
        assert_eq!(scanned, vec![entry(b"keep", b"value")]);
    }

    #[test]
    fn open_a_missing_file() {
        let path: TempPath = TempPath::new("open_a_missing_file");
        let missing: Error = open(&path).unwrap_err();
        assert_eq!(kind(missing), Some(ErrorKind::NotFound));
    }

    #[test]
    fn one_shot_reads_do_not_hold_recent_writes() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore = block_on(DiskStore::create_in_with(
            StoreFile::Fault(file.clone()),
            DiskOptions::SMALL_CACHE,
        ))
        .unwrap();
        for i in 0..400u32 {
            assert_eq!(block_on(store.set(&i.to_be_bytes(), &[1; 100])), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let target: [u8; 4] = 0u32.to_be_bytes();
        let Err(missing) = Index::get(&*store.tree(), &target) else {
            panic!("expected key 0 leaf to be evicted");
        };
        file.stall_reads_at(Some(missing.block));
        let mut get = std::pin::pin!(store.get(&target));
        let mut context: std::task::Context =
            std::task::Context::from_waker(std::task::Waker::noop());
        assert!(get.as_mut().poll(&mut context).is_pending());
        assert!(!store.store.has_later_holders());
        file.stall_reads_at(None);
        assert_eq!(block_on(get), Ok(Some(vec![1; 100])));
    }

    #[test]
    fn multi_block_keys_survive_checkpoints_and_reopens() {
        let path: TempPath = TempPath::new("multi_block_keys_survive_checkpoints_and_reopens");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let mut key_a: Vec<u8> = vec![b'a'; BlockBuf::BLOCK_SIZE + 512];
        key_a[0] = b'a';
        let mut key_b: Vec<u8> = vec![b'b'; BlockBuf::BLOCK_SIZE * 3 + 100];
        key_b[0] = b'b';
        let key_c: Vec<u8> = vec![b'c'; BlockBuf::BLOCK_SIZE * 2];
        assert_eq!(block_on(store.set(&key_a, b"alpha")), Ok(()));
        assert_eq!(block_on(store.set(&key_b, &[9; 10_000])), Ok(()));
        assert_eq!(block_on(store.set(&key_c, b"gamma")), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(block_on(store.set(&key_a, b"alpha-2")), Ok(()));
        assert_eq!(block_on(store.delete(&key_c)), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(block_on(store.get(&key_a)), Ok(Some(b"alpha-2".to_vec())));
        assert_eq!(block_on(store.get(&key_b)), Ok(Some(vec![9; 10_000])));
        assert_eq!(block_on(store.get(&key_c)), Ok(None));
        assert_eq!(
            entries(&store),
            vec![entry(&key_a, b"alpha-2"), entry(&key_b, &[9; 10_000])]
        );
    }

    #[test]
    fn created_file_guard_removes_file_unless_kept() {
        let path: TempPath = TempPath::new("created_file_guard_removes_file_unless_kept");
        std::fs::write(path.path(), b"1").unwrap();
        {
            let _guard: CreatedFile<'_> = CreatedFile {
                path: Some(path.path()),
            };
        }
        assert!(!path.path().exists());
        std::fs::write(path.path(), b"2").unwrap();
        {
            let mut guard: CreatedFile<'_> = CreatedFile {
                path: Some(path.path()),
            };
            guard.path = None;
        }
        assert_eq!(std::fs::read(path.path()).unwrap(), b"2");
        let existing: Error = block_on(DiskStore::create(path.path())).unwrap_err();
        assert_eq!(kind(existing), Some(ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(path.path()).unwrap(), b"2");
    }

    #[test]
    fn open_fails_when_log_stops_before_header_sequence() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        drop(store);

        let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
        assert!(header.log.sequence < header.sequence);
        let record_block: BlockId = BlockId::new(
            header.log.segment.index() + 1 + header.log.block % LogSegment::RECORD_BLOCKS,
        );
        block_on(file.write(record_block, BlockBuf::new(1))).unwrap();
        block_on(file.sync()).unwrap();

        assert_eq!(
            block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap_err(),
            Error::Corrupt
        );
    }

    #[test]
    fn open_or_create_creates_then_reopens_and_rejects_bad_files() {
        let path: TempPath =
            TempPath::new("open_or_create_creates_then_reopens_and_rejects_bad_files");
        let invalid: DiskOptions = DiskOptions {
            cache_bytes: 0,
            ..DiskOptions::default()
        };
        assert_eq!(
            block_on(DiskStore::open_or_create_with(path.path(), invalid)).unwrap_err(),
            Error::InvalidOptions
        );
        assert!(!path.path().exists());

        let store: DiskStore = block_on(DiskStore::open_or_create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"k", b"v")), Ok(()));
        assert_eq!(
            block_on(DiskStore::open_or_create(path.path())).unwrap_err(),
            Error::FileInUse
        );
        assert_eq!(block_on(store.close()), Ok(()));

        let store: DiskStore = block_on(DiskStore::open_or_create(path.path())).unwrap();
        assert_eq!(block_on(store.get(b"k")), Ok(Some(b"v".to_vec())));
        assert_eq!(block_on(store.close()), Ok(()));

        let non_store: TempPath = TempPath::new("open_or_create_non_store");
        std::fs::write(non_store.path(), b"not a store").unwrap();
        assert_eq!(
            block_on(DiskStore::open_or_create(non_store.path())).unwrap_err(),
            Error::UnknownFormat
        );
        assert_eq!(std::fs::read(non_store.path()).unwrap(), b"not a store");
    }

    #[test]
    fn stats_track_commits_durability_checkpoints_and_cache() {
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        let initial: DiskStats = store.stats();
        assert_eq!(initial.sequence, 0);
        assert_eq!(initial.durable_sequence, 0);
        assert_eq!(initial.checkpoint_sequence, 0);
        assert_eq!(initial.log_bytes, 0);
        assert!(initial.file_bytes >= StoreHeader::END * BlockBuf::BLOCK_SIZE as u64);
        assert!(initial.cache_bytes > 0);

        // Deferred commit advances sequence and log_bytes before durable_sequence.
        let tx: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(tx.set(b"a", &[1; 500])), Ok(()));
        assert_eq!(
            block_on(tx.commit_with_durability(Durability::Deferred)),
            Ok(1)
        );
        let deferred: DiskStats = store.stats();
        assert_eq!(deferred.sequence, 1);
        assert_eq!(deferred.durable_sequence, 0);
        assert_eq!(deferred.checkpoint_sequence, 0);
        assert!(deferred.log_bytes > 0);

        // Immediate commit flushes both commits into the log.
        assert_eq!(block_on(store.set(b"b", &[2; 500])), Ok(()));
        let synced: DiskStats = store.stats();
        assert_eq!(synced.sequence, 2);
        assert_eq!(synced.durable_sequence, 2);
        assert_eq!(synced.checkpoint_sequence, 0);
        assert!(synced.log_bytes >= BlockBuf::BLOCK_SIZE as u64);

        // Checkpoint advances checkpoint_sequence and resets pending log bytes.
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let checkpointed: DiskStats = store.stats();
        assert_eq!(checkpointed.sequence, 2);
        assert_eq!(checkpointed.durable_sequence, 2);
        assert_eq!(checkpointed.checkpoint_sequence, 2);
        assert_eq!(checkpointed.log_bytes, 0);
        assert!(checkpointed.free_bytes <= checkpointed.file_bytes);
    }

    #[test]
    fn backup_preserves_entries_sequence_and_compacts_under_small_cache() {
        let source_path: TempPath = TempPath::new("backup_source");
        let backup_path: TempPath = TempPath::new("backup_target");
        let empty_backup: TempPath = TempPath::new("backup_empty");
        let store: DiskStore = block_on(DiskStore::create_with(
            source_path.path(),
            DiskOptions::SMALL_CACHE,
        ))
        .unwrap();

        // Backing up an empty store preserves sequence 0.
        assert_eq!(block_on(store.backup(empty_backup.path())), Ok(0));
        let empty: DiskStore = open(&empty_backup).unwrap();
        assert_eq!(empty.sequence(), 0);
        assert!(entries(&empty).is_empty());
        assert_eq!(block_on(empty.close()), Ok(()));

        // Populate empty key, multi-block key, large values, and deleted keys to leave holes.
        assert_eq!(block_on(store.set(b"", b"empty-key")), Ok(()));
        let big_key: Vec<u8> = vec![b'z'; BlockBuf::BLOCK_SIZE + 200];
        let big_val: Vec<u8> = vec![7; 12_000];
        assert_eq!(block_on(store.set(&big_key, &big_val)), Ok(()));
        for i in 0..200u32 {
            assert_eq!(
                block_on(store.set(&i.to_be_bytes(), &[i as u8; 300])),
                Ok(())
            );
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        for i in 0..100u32 {
            assert_eq!(block_on(store.delete(&i.to_be_bytes())), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let expected_sequence: u64 = store.sequence();
        let expected_entries: Vec<KeyValue> = entries(&store);

        let backed_up: u64 = block_on(store.backup(backup_path.path())).unwrap();
        assert_eq!(backed_up, expected_sequence);

        // Refusing to overwrite an existing file leaves it intact.
        let exists: Error = block_on(store.backup(backup_path.path())).unwrap_err();
        assert_eq!(kind(exists), Some(ErrorKind::AlreadyExists));

        // Later writes on the live store do not affect the backup.
        assert_eq!(block_on(store.set(b"after", b"live-only")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));

        let restored: DiskStore = open(&backup_path).unwrap();
        assert_eq!(restored.sequence(), expected_sequence);
        assert_eq!(entries(&restored), expected_entries);
        assert_eq!(block_on(restored.get(b"after")), Ok(None));
        assert_eq!(block_on(restored.close()), Ok(()));
    }

    #[test]
    fn backup_cleans_up_on_failure() {
        let source: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(source.clone()))).unwrap();
        assert_eq!(block_on(store.set(b"a", &[9; 8 * 1024])), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));

        let target: FaultFile = FaultFile::new();
        target.fail_with(
            0,
            Error::from(std::io::Error::from(ErrorKind::PermissionDenied)),
        );
        let error: Error = block_on(store.backup_to(&StoreFile::Fault(target))).unwrap_err();
        assert_eq!(kind(error), Some(ErrorKind::PermissionDenied));

        // Failing mid-backup on a real target path removes the partial file.
        let target_path: TempPath = TempPath::new("backup_cleans_up_target");
        source.fail_reads(Some(FaultFile::FAILED));
        assert_eq!(
            block_on(store.backup(target_path.path())),
            Err(FaultFile::FAILED)
        );
        assert!(!target_path.path().exists());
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

    #[test]
    fn open_rejects_cross_structure_block_conflicts() {
        use crate::disk::BlockChange;

        let make_store = || -> (FaultFile, StoreHeader) {
            let file: FaultFile = FaultFile::new();
            let store: DiskStore =
                block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
            assert_eq!(block_on(store.set(b"k", b"v")), Ok(()));
            assert_eq!(block_on(store.close()), Ok(()));
            let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
            (file, header)
        };

        // Reject overlapping log segments when segment 0 names segment 0 + 1 as next.
        {
            let (file, header): (FaultFile, StoreHeader) = make_store();
            let seg0: LogSegment = LogSegment {
                salt: header.salt,
                number: 0,
                next: BlockId::new(header.log.segment.index() + 1),
            };
            block_on(file.write(header.log.segment, seg0.to_block())).unwrap();
            block_on(file.sync()).unwrap();
            assert_eq!(
                block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap_err(),
                Error::Corrupt
            );
        }

        // Reject a log segment that overlaps the free map block.
        {
            let (file, mut header): (FaultFile, StoreHeader) = make_store();
            header.log.segment = BlockId::new(header.map.index());
            header.number += 1;
            block_on(header.write(&file)).unwrap();
            assert_eq!(
                block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap_err(),
                Error::Corrupt
            );
        }

        // Reject a root block that is marked free in the free map.
        {
            let (file, header): (FaultFile, StoreHeader) = make_store();
            let root: u64 = header.root.index();
            let len: u64 = header.log.segment.index() + LogSegment::BLOCKS;
            let changes: [BlockChange; 1] = [BlockChange::Freed(root..root + 1)];
            let bytes: Vec<u8> =
                FreeMap::encode(None, len, changes.into_iter(), &BlockRuns::default());
            block_on(BlockChain::write(&file, &[header.map], &bytes)).unwrap();
            block_on(file.sync()).unwrap();
            assert_eq!(
                block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap_err(),
                Error::Corrupt
            );
        }
    }

    #[test]
    fn checkpoint_returns_corrupt_when_lazy_page_was_marked_free() {
        use crate::disk::BlockChange;

        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        // Insert enough keys to create a two-level tree with multiple leaf pages.
        for i in 0u32..200 {
            let key: String = format!("k{i:04}");
            assert_eq!(block_on(store.set(key.as_bytes(), &[7; 80])), Ok(()));
        }
        assert_eq!(block_on(store.close()), Ok(()));
        let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
        let (root_bytes, _): (Vec<u8>, Vec<BlockId>) =
            block_on(BlockChain::read(&file, header.root)).unwrap();
        let (_, children): (Page, Vec<BlockId>) = Page::decode(&root_bytes).unwrap();
        assert!(!children.is_empty());
        let victim: u64 = children[0].index();
        // Rewrite FreeMap so the unread child leaf is marked free while root stays allocated.
        let len: u64 = header.log.segment.index() + LogSegment::BLOCKS;
        let changes: [BlockChange; 1] = [BlockChange::Freed(victim..victim + 1)];
        let bytes: Vec<u8> = FreeMap::encode(None, len, changes.into_iter(), &BlockRuns::default());
        block_on(BlockChain::write(&file, &[header.map], &bytes)).unwrap();
        block_on(file.sync()).unwrap();

        let store: DiskStore = block_on(DiskStore::open_in(StoreFile::Fault(file))).unwrap();
        // Modifying a key in the victim leaf and checkpointing must return Corrupt, not panic.
        assert_eq!(block_on(store.set(b"k0000", b"updated")), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Err(Error::Corrupt));
    }

    #[test]
    fn verify_and_verify_file_detect_cold_page_value_map_and_wal_corruption() {
        // Build a multi-level store with large values and uncheckpointed WAL writes.
        let path: TempPath = TempPath::new("verify_file");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        for i in 0u32..200 {
            let key: String = format!("k{i:04}");
            let value: Vec<u8> = if i == 50 {
                vec![0xAB; 6000]
            } else {
                vec![(i % 251) as u8; 80]
            };
            assert_eq!(block_on(store.set(key.as_bytes(), &value)), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(block_on(store.verify()), Ok(()));
        // Uncheckpointed writes stay valid alongside online verify.
        assert_eq!(block_on(store.set(b"wal_key", b"wal_value")), Ok(()));
        assert_eq!(block_on(store.verify()), Ok(()));
        // verify_file refuses to race with an open store.
        assert_eq!(
            block_on(DiskStore::verify_file(path.path())),
            Err(Error::FileInUse)
        );
        // Drop without closing so WAL records remain for offline verification.
        drop(store);
        let original: Vec<u8> = std::fs::read(path.path()).unwrap();
        assert_eq!(block_on(DiskStore::verify_file(path.path())), Ok(()));
        // Offline verification must not modify the file.
        assert_eq!(std::fs::read(path.path()).unwrap(), original);

        // Now test corruption detection on an in-memory FaultFile.
        let file: FaultFile = FaultFile::new();
        let store: DiskStore =
            block_on(DiskStore::create_in(StoreFile::Fault(file.clone()))).unwrap();
        for i in 0u32..200 {
            let key: String = format!("k{i:04}");
            let value: Vec<u8> = if i == 50 {
                vec![0xCD; 6000]
            } else {
                vec![(i % 251) as u8; 80]
            };
            assert_eq!(block_on(store.set(key.as_bytes(), &value)), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(block_on(store.verify()), Ok(()));

        // Corrupt a cold child leaf block on disk while store is open.
        let header: StoreHeader = block_on(StoreHeader::read(&file)).unwrap();
        let (root_bytes, _): (Vec<u8>, Vec<BlockId>) =
            block_on(BlockChain::read(&file, header.root)).unwrap();
        let (_, children): (Page, Vec<BlockId>) = Page::decode(&root_bytes).unwrap();
        let cold: BlockId = children[children.len() - 1];
        let saved: BlockBuf = block_on(file.read(cold, BlockBuf::new(1))).unwrap();
        let mut damaged: BlockBuf = BlockBuf::new(1);
        damaged.as_bytes_mut().copy_from_slice(saved.as_bytes());
        damaged.as_bytes_mut()[32] ^= 0xff;
        block_on(file.write(cold, damaged)).unwrap();
        block_on(file.sync()).unwrap();
        assert_eq!(block_on(store.verify()), Err(Error::Corrupt));
        assert_eq!(
            block_on(DiskStore::verify_in(&StoreFile::Fault(file.clone()))),
            Err(Error::Corrupt)
        );

        // Restore the cold leaf and corrupt a stored ValueRun block instead.
        block_on(file.write(cold, saved)).unwrap();
        block_on(file.sync()).unwrap();
        assert_eq!(block_on(store.verify()), Ok(()));
        let mut value_block: Option<BlockId> = None;
        for child in &children {
            let (leaf_bytes, _): (Vec<u8>, Vec<BlockId>) =
                block_on(BlockChain::read(&file, *child)).unwrap();
            if let Some((Page::Leaf(leaf), _)) = Page::decode(&leaf_bytes)
                && let Some(run) = leaf.runs().next()
            {
                value_block = Some(run.first());
                break;
            }
        }
        let value_block: BlockId = value_block.expect("expected a stored large value");
        let saved_val: BlockBuf = block_on(file.read(value_block, BlockBuf::new(1))).unwrap();
        let mut damaged_val: BlockBuf = BlockBuf::new(1);
        damaged_val
            .as_bytes_mut()
            .copy_from_slice(saved_val.as_bytes());
        damaged_val.as_bytes_mut()[10] ^= 0xff;
        block_on(file.write(value_block, damaged_val)).unwrap();
        block_on(file.sync()).unwrap();
        assert_eq!(block_on(store.verify()), Err(Error::Corrupt));
        block_on(file.write(value_block, saved_val)).unwrap();
        block_on(file.sync()).unwrap();
        assert_eq!(block_on(store.verify()), Ok(()));
    }

    #[test]
    fn compact_shrinks_fragmented_file_and_preserves_data() {
        let path: TempPath = TempPath::new("compact_shrinks");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        // Insert many inline keys and large values so the file grows significantly.
        for i in 0u32..400 {
            let key: String = format!("k{i:04}");
            let value: Vec<u8> = if i % 20 == 0 {
                vec![(i % 251) as u8; 12 * 1024]
            } else {
                vec![(i % 251) as u8; 100]
            };
            assert_eq!(block_on(store.set(key.as_bytes(), &value)), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        // Append one more large value near the tail and delete almost everything before it.
        let tail_val: Vec<u8> = vec![0xEE; 16 * 1024];
        assert_eq!(block_on(store.set(b"zzzz_tail", &tail_val)), Ok(()));
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(
            block_on(store.delete_range(Bound::Included(b"k0000"), Bound::Included(b"k0389"))),
            Ok(())
        );
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        let before_len: u64 = std::fs::metadata(path.path()).unwrap().len();
        let before_stats: DiskStats = store.stats();
        assert!(before_stats.free_bytes > 0);

        assert_eq!(block_on(store.compact()), Ok(()));
        let after_len: u64 = std::fs::metadata(path.path()).unwrap().len();
        let after_stats: DiskStats = store.stats();
        assert!(
            after_len < before_len,
            "before: {before_len}, after: {after_len}"
        );
        assert!(
            after_stats.file_bytes < before_stats.file_bytes,
            "before: {:?}, after: {:?}",
            before_stats,
            after_stats
        );
        assert_eq!(block_on(store.verify()), Ok(()));

        // Writes after compaction continue working cleanly into the relocated log segment.
        assert_eq!(block_on(store.set(b"after_compact", b"ok")), Ok(()));
        assert_eq!(
            block_on(store.get(b"zzzz_tail")),
            Ok(Some(tail_val.clone()))
        );
        assert_eq!(block_on(store.verify()), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));

        assert_eq!(block_on(DiskStore::verify_file(path.path())), Ok(()));
        let reopened: DiskStore = block_on(DiskStore::open(path.path())).unwrap();
        assert_eq!(block_on(reopened.get(b"zzzz_tail")), Ok(Some(tail_val)));
        assert_eq!(
            block_on(reopened.get(b"after_compact")),
            Ok(Some(b"ok".to_vec()))
        );
        assert_eq!(block_on(reopened.get(b"k0000")), Ok(None));
        assert_eq!(
            block_on(reopened.get(b"k0395")),
            Ok(Some(vec![(395 % 251) as u8; 100]))
        );
        assert_eq!(block_on(reopened.close()), Ok(()));
    }

    #[test]
    fn compact_is_safe_during_concurrent_writes() {
        let path: TempPath = TempPath::new("compact_concurrent");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        for i in 0u32..300 {
            let key: String = format!("init{i:04}");
            assert_eq!(block_on(store.set(key.as_bytes(), &[1; 120])), Ok(()));
        }
        assert_eq!(block_on(store.checkpoint()), Ok(()));
        assert_eq!(
            block_on(
                store.delete_range(Bound::Included(b"init0000"), Bound::Included(b"init0280"))
            ),
            Ok(())
        );
        assert_eq!(block_on(store.checkpoint()), Ok(()));

        thread::scope(|scope| {
            let store_ref: &DiskStore = &store;
            let writer = scope.spawn(move || {
                for i in 0u32..60 {
                    let key: String = format!("live{i:04}");
                    block_on(store_ref.set(key.as_bytes(), &[2; 64])).unwrap();
                }
            });
            block_on(store_ref.compact()).unwrap();
            writer.join().unwrap();
        });
        assert_eq!(block_on(store.verify()), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        assert_eq!(block_on(DiskStore::verify_file(path.path())), Ok(()));
        let reopened: DiskStore = block_on(DiskStore::open(path.path())).unwrap();
        for i in 0u32..60 {
            let key: String = format!("live{i:04}");
            assert_eq!(
                block_on(reopened.get(key.as_bytes())),
                Ok(Some(vec![2; 64]))
            );
        }
        assert_eq!(block_on(reopened.close()), Ok(()));
    }

    crate::store::suite::store_suite!(new_store());

    mod in_memory {
        use super::*;

        crate::store::suite::store_suite!(new_memory_store());
    }

    mod small_cache {
        use super::*;

        crate::store::suite::store_suite!(new_small_cache_store());
    }
}
