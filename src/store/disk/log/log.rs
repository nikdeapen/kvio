use crate::Error;
use crate::disk::{
    BlockAllocator, BlockBuf, BlockFile, BlockId, EncodedRecord, LogPosition, LogRecord,
    LogSegment, MapImage, MapStart, Waiters,
};
#[cfg(test)]
use crate::{KeyRange, KeyWrites};
use std::future::poll_fn;
use std::ops::Range;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::task::{Poll, Waker};

/// The write-ahead log of a store, in segments of its file.
///
/// # Note
/// - A commit appends its record. A flush writes the records to new blocks, then syncs them.
/// - Each log has its own salt, which its records' checksums start with.
/// - A flush only writes blocks past the synced ones. So a torn write can't harm a durable record.
/// - A flush that starts a segment writes its header, and reserves the next segment.
/// - The log holds the allocator of its file's blocks, since its flushes reserve segments.
/// - The allocator has a lock of its own. So an append doesn't wait for a task that frees blocks.
/// - A checkpoint trims the segments before its position off the log.
/// - One task flushes at a time. The tasks that wait meanwhile share the next flush.
/// - A dropped flush's writes can go on. So the next flush writes the same bytes to its blocks.
/// - The records after those of a dropped flush start at the next block, as if it had ended.
/// - A failed flush fails the log for good.
/// - A task can wait for the log to grow long, to write the next checkpoint then.
#[derive(Debug)]
pub(crate) struct Log<F: BlockFile> {
    file: F,
    salt: u64,
    state: Mutex<LogState>,

    /// The allocator of the file's blocks.
    ///
    /// # Note
    /// - A task that locks it and the state locks it first.
    allocator: Mutex<BlockAllocator>,

    /// Coordinates frees so a flush reserving segments gets the allocator without spinning.
    free_gate: Mutex<FreeGate>,
    failure: OnceLock<Error>,
}

/// Gate state for yielding block frees while a flush is reserving segments.
#[derive(Debug, Default)]
struct FreeGate {
    reserving: bool,
    waiters: Waiters,
}

/// Releases the reserve gate when dropped, waking any tasks waiting to free blocks.
struct ReserveGuard<'a, F: BlockFile> {
    log: &'a Log<F>,
}

impl<F: BlockFile> Drop for ReserveGuard<'_, F> {
    fn drop(&mut self) {
        self.log.set_reserving(false);
    }
}

/// Frees remaining block runs on drop if an async [Log::free] call is cancelled mid-way.
struct FreeRuns<'a, F: BlockFile> {
    log: &'a Log<F>,
    runs: Vec<Range<u64>>,
    index: usize,
}

impl<F: BlockFile> Drop for FreeRuns<'_, F> {
    fn drop(&mut self) {
        if self.index < self.runs.len()
            && let Ok(mut allocator) = self.log.allocator.lock()
        {
            for run in &self.runs[self.index..] {
                allocator.free_run(run.clone());
            }
        }
    }
}

/// The records of a [Log] that aren't durable yet, its segments, and its flushes.
#[derive(Debug)]
struct LogState {
    /// The block-aligned flush frame currently being written, or left from a dropped flush.
    framed: Vec<u8>,

    /// The sequence number of the last record in `framed`.
    framed_sequence: u64,

    /// The newly appended records that are yet to be framed into a flush.
    unframed: Vec<u8>,

    /// The sequence number of the last record appended.
    appended: u64,

    /// The sequence number of the last durable record.
    durable: u64,

    /// The block of records after the durable records, where the next flush writes.
    ///
    /// # Note
    /// - The blocks of records are counted over the segments, from the first one on.
    end: u64,

    /// The number of the first of the segments.
    first: u64,

    /// The first block of each segment, from the one with the `first` number on.
    ///
    /// # Note
    /// - The last one is reserved.
    segments: Vec<BlockId>,

    /// Whether a task flushes.
    flushing: bool,

    /// The tasks that wait for a flush to end.
    waiters: Waiters,

    /// The least length that a task waits for the log to grow to, unless none waits.
    grown_len: Option<u64>,

    /// The tasks that wait for the log to grow.
    grown: Waiters,

    /// Whether tasks waiting for the log to grow should stop.
    stopped: bool,
}

/// What a task does next to make records durable.
enum Turn<'a, F: BlockFile> {
    /// Nothing, since the records are durable.
    Done,

    /// It flushes.
    Flush(Flush<'a, F>),
}

/// The turn of a task to flush a [Log].
///
/// # Note
/// - Dropping it lets another task flush, even if its flush didn't end.
struct Flush<'a, F: BlockFile> {
    log: &'a Log<F>,
}

/// Holds the exclusive flush turn on a [Log] for compaction and truncation.
pub(crate) struct FlushHold<'a, F: BlockFile> {
    log: &'a Log<F>,
}

impl<F: BlockFile> Drop for FlushHold<'_, F> {
    fn drop(&mut self) {
        let waiters: Waiters = {
            let Ok(mut state) = self.log.state.lock() else {
                return;
            };
            state.flushing = false;
            state.waiters.take()
        };
        waiters.wake_all();
    }
}

/// The records that a flush writes.
#[derive(Copy, Clone, Debug)]
struct Batch {
    /// The number of blocks of the flush frame.
    blocks: u64,

    /// The sequence number of the last record in the flush frame.
    sequence: u64,
}

impl<F: BlockFile> Log<F> {
    //! Constants

    /// The number of runs of blocks that a free of blocks frees before it lets a flush in.
    const FREE_RUNS: usize = 256;
}

impl<F: BlockFile> Log<F> {
    //! Construction

    /// Creates the [Log] with the `salt` in the `file`, with no records.
    ///
    /// # Note
    /// - The log's first segment is at the `first` block, which the `allocator` holds.
    /// - The log's first record is the one after the `sequence` number.
    pub(crate) fn new(
        file: F,
        allocator: BlockAllocator,
        first: BlockId,
        salt: u64,
        sequence: u64,
    ) -> Self {
        let state: LogState = LogState {
            framed: Vec::default(),
            framed_sequence: sequence,
            unframed: Vec::default(),
            appended: sequence,
            durable: sequence,
            end: 0,
            first: 0,
            segments: vec![first],
            flushing: false,
            waiters: Waiters::default(),
            grown_len: None,
            grown: Waiters::default(),
            stopped: false,
        };
        Self {
            file,
            salt,
            state: Mutex::new(state),
            allocator: Mutex::new(allocator),
            free_gate: Mutex::default(),
            failure: OnceLock::new(),
        }
    }
}

impl<F: BlockFile> Log<F> {
    //! Conversion

    /// Converts the log into its file, the file's allocator, and the first block of each segment.
    pub(crate) fn into_parts(self) -> (F, BlockAllocator, Vec<BlockId>) {
        let state: LogState = self.state.into_inner().expect("log state lock poisoned");
        let allocator: BlockAllocator = self
            .allocator
            .into_inner()
            .expect("allocator lock poisoned");
        (self.file, allocator, state.segments)
    }
}

impl<F: BlockFile> Log<F> {
    //! Properties

    /// Gets the log's file.
    pub(crate) fn file(&self) -> &F {
        &self.file
    }

    /// Gets the position where the next flush writes.
    pub(crate) fn position(&self) -> LogPosition {
        let state: MutexGuard<LogState> = self.state();
        let number: u64 = state.end / LogSegment::RECORD_BLOCKS;
        LogPosition {
            segment: state.segments[(number - state.first) as usize],
            block: state.end,
            sequence: state.durable,
        }
    }

    /// Gets the durable sequence, log bytes since `checkpoint_block`, spanned blocks, and free blocks.
    pub(crate) fn stats(&self, checkpoint_block: u64) -> (u64, u64, u64, u64) {
        let (durable, log_bytes): (u64, u64) = {
            let state: MutexGuard<LogState> = self.state();
            let start_bytes: u64 = checkpoint_block.saturating_mul(BlockBuf::BLOCK_SIZE as u64);
            (state.durable, state.len().saturating_sub(start_bytes))
        };
        let (total_blocks, free_blocks): (u64, u64) = {
            let allocator: MutexGuard<BlockAllocator> = self.allocator();
            (allocator.len(), allocator.free_blocks())
        };
        (durable, log_bytes, total_blocks, free_blocks)
    }
}

impl<F: BlockFile> Log<F> {
    //! Locks

    /// Locks the state.
    fn state(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().expect("log state lock poisoned")
    }

    /// Locks the allocator.
    fn allocator(&self) -> MutexGuard<'_, BlockAllocator> {
        self.allocator.lock().expect("allocator lock poisoned")
    }
}

impl<F: BlockFile> Log<F> {
    //! Append

    /// Appends the record of the commit with the `sequence` number.
    ///
    /// # Note
    /// - The commit deletes the `ranges`, then writes the `keys`.
    ///
    /// # Errors
    /// - The error that failed the log.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last record.
    #[cfg(test)]
    pub(crate) fn append(
        &self,
        sequence: u64,
        ranges: &[KeyRange],
        keys: &KeyWrites,
    ) -> Result<(), Error> {
        self.append_encoded(sequence, EncodedRecord::new(ranges, keys))
    }

    /// Appends the `record` as the one of the commit with the `sequence` number.
    ///
    /// # Note
    /// - The record was encoded before, so this sets its sequence number and checksum only.
    /// - An empty buffer too small for the record takes the record's bytes, so they aren't copied.
    ///
    /// # Errors
    /// - The error that failed the log.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last record.
    pub(crate) fn append_encoded(&self, sequence: u64, record: EncodedRecord) -> Result<(), Error> {
        let bytes: Vec<u8> = record.into_bytes(self.salt, sequence);
        let mut state: MutexGuard<LogState> = self.state();
        self.check()?;
        debug_assert_eq!(sequence, state.appended + 1);

        if state.unframed.is_empty() && state.unframed.capacity() < bytes.len() {
            state.unframed = bytes;
        } else {
            state.unframed.extend_from_slice(&bytes);
        }
        state.appended = sequence;
        let grown: Waiters = state.take_grown();
        drop(state);
        grown.wake_all();
        Ok(())
    }

    /// Checks that the log didn't fail.
    ///
    /// # Errors
    /// - The error that failed the log.
    pub(crate) fn check(&self) -> Result<(), Error> {
        match self.failure.get() {
            Some(error) => Err(*error),
            None => Ok(()),
        }
    }
}

impl<F: BlockFile> Log<F> {
    //! Durability

    /// Makes the records up to the `sequence` number durable.
    ///
    /// # Errors
    /// - The error that failed the log, unless the records were durable before it failed.
    pub(crate) async fn flush_to(&self, sequence: u64) -> Result<(), Error> {
        loop {
            match self.turn(sequence).await? {
                Turn::Done => return Ok(()),
                Turn::Flush(flush) => flush.run().await?,
            }
        }
    }

    /// Makes every record appended before it durable.
    ///
    /// # Errors
    /// - The error that failed the log, unless the records were durable before it failed.
    pub(crate) async fn sync(&self) -> Result<(), Error> {
        let appended: u64 = self.state().appended;
        self.flush_to(appended).await
    }

    /// Waits until the records up to the `sequence` number are durable, or until no task flushes.
    fn turn(&self, sequence: u64) -> impl Future<Output = Result<Turn<'_, F>, Error>> + Send {
        poll_fn(move |context| {
            let mut state: MutexGuard<LogState> = self.state();
            if state.durable >= sequence {
                return Poll::Ready(Ok(Turn::Done));
            }
            self.check()?;
            if !state.flushing {
                state.flushing = true;
                let flush: Flush<'_, F> = Flush { log: self };
                return Poll::Ready(Ok(Turn::Flush(flush)));
            }
            state.waiters.add_waker(context.waker());
            Poll::Pending
        })
    }

    /// Acquires the exclusive flush turn so no flush runs or reserves segments while held.
    pub(crate) fn hold_flush(
        &self,
    ) -> impl Future<Output = Result<FlushHold<'_, F>, Error>> + Send {
        poll_fn(move |context| {
            let mut state: MutexGuard<LogState> = self.state();
            self.check()?;
            if !state.flushing {
                state.flushing = true;
                return Poll::Ready(Ok(FlushHold { log: self }));
            }
            state.waiters.add_waker(context.waker());
            Poll::Pending
        })
    }

    /// Flushes all pending records and returns an exclusive flush hold with the durable sequence.
    pub(crate) async fn hold_clean(&self) -> Result<(FlushHold<'_, F>, u64), Error> {
        loop {
            let hold: FlushHold<'_, F> = self.hold_flush().await?;
            let (is_clean, durable): (bool, u64) = {
                let state: MutexGuard<LogState> = self.state();
                (
                    state.framed.is_empty() && state.unframed.is_empty(),
                    state.durable,
                )
            };
            if is_clean {
                return Ok((hold, durable));
            }
            std::mem::forget(hold);
            let flush: Flush<'_, F> = Flush { log: self };
            flush.run().await?;
        }
    }
}

impl<F: BlockFile> FlushHold<'_, F> {
    //! Segment Switch

    /// Computes a fresh unused segment number and [LogPosition] for `new_segment` at `sequence`.
    pub(crate) fn next_segment_position(
        &self,
        new_segment: BlockId,
        sequence: u64,
    ) -> (u64, LogPosition) {
        let state: MutexGuard<LogState> = self.log.state();
        let number: u64 = state.first + state.segments.len() as u64;
        let block: u64 = number * LogSegment::RECORD_BLOCKS;
        let position: LogPosition = LogPosition {
            segment: new_segment,
            block,
            sequence,
        };
        (number, position)
    }

    /// Switches the log to `new_segment` at `(number, block)` and frees the old segments.
    pub(crate) fn finish_switch(&self, new_segment: BlockId, number: u64, block: u64) {
        let mut allocator: MutexGuard<BlockAllocator> = self.log.allocator();
        let mut state: MutexGuard<LogState> = self.log.state();
        let old: Vec<BlockId> = std::mem::replace(&mut state.segments, vec![new_segment]);
        state.first = number;
        state.end = block;
        let grown: Waiters = state.take_grown();
        drop(state);
        for segment in old {
            allocator.free_run(LogSegment::run(segment));
        }
        drop(allocator);
        grown.wake_all();
    }
}

impl<F: BlockFile> Log<F> {
    //! Flush

    /// Writes each run of blocks to where it goes in the file, then syncs them.
    async fn write(&self, runs: Vec<(BlockId, BlockBuf)>) -> Result<(), Error> {
        for (first, blocks) in runs {
            self.file.write(first, blocks).await?;
        }
        self.file.sync().await
    }

    /// Ends the flush of the `batch`, which wrote and synced it unless it gave an error.
    ///
    /// # Errors
    /// - The error that failed the log.
    fn end_flush(&self, batch: Batch, written: Result<(), Error>) -> Result<(), Error> {
        let mut state: MutexGuard<LogState> = self.state();
        if let Err(error) = written {
            let _ = self.failure.set(error);
            let grown: Waiters = state.take_waiting();
            drop(state);
            grown.wake_all();
            return self.check();
        }
        state.framed.clear();
        state.end += batch.blocks;
        state.durable = batch.sequence;
        let grown: Waiters = state.take_grown();
        drop(state);
        grown.wake_all();
        Ok(())
    }
}

impl<F: BlockFile> Log<F> {
    //! Growth

    /// Waits until the log is long after a checkpoint, with a record that the checkpoint lacks.
    ///
    /// # Note
    /// - The `latest` function gives the checkpoint's log start and sequence number on each poll.
    /// - The log is long once its records end `len` bytes after the start, or more.
    /// - The records count for their blocks in the file, or for their bytes until they're written.
    /// - Returns `Ok(false)` once [Log::stop_grown] has been called.
    ///
    /// # Errors
    /// - The error that failed the log.
    pub(crate) fn grown(
        &self,
        len: u64,
        latest: impl Fn() -> (LogPosition, u64) + Send,
    ) -> impl Future<Output = Result<bool, Error>> + Send {
        poll_fn(move |context| {
            let (start, sequence): (LogPosition, u64) = latest();
            let target: u64 = (start.block * BlockBuf::BLOCK_SIZE as u64).saturating_add(len);
            let mut state: MutexGuard<LogState> = self.state();
            self.check()?;
            if state.stopped {
                return Poll::Ready(Ok(false));
            }
            if state.appended > sequence && state.len() >= target {
                return Poll::Ready(Ok(true));
            }
            state.add_grown(target, context.waker());
            Poll::Pending
        })
    }

    /// Stops tasks waiting for the log to grow, and wakes them.
    pub(crate) fn stop_grown(&self) {
        let grown: Waiters = {
            let mut state: MutexGuard<LogState> = self.state();
            state.stopped = true;
            state.take_waiting()
        };
        grown.wake_all();
    }
}

impl<F: BlockFile> Log<F> {
    //! Blocks

    /// Allocates `count` blocks of the file in a row, and gives the first one.
    ///
    /// # Note
    /// - They come from the lowest free run that has them. With no such run the file grows.
    ///
    /// # Panics
    /// - If the file can't grow.
    pub(crate) fn alloc_run(&self, count: u64) -> BlockId {
        self.allocator().alloc_run(count)
    }

    /// Frees the `blocks` of the file.
    ///
    /// # Note
    /// - It frees them as runs, in rising order.
    /// - It frees some runs at a time, yielding asynchronously if a flush is reserving segments.
    ///
    /// # Panics
    /// - If one of them isn't in use.
    pub(crate) async fn free(&self, blocks: &[BlockId]) {
        let mut pending: FreeRuns<'_, F> = FreeRuns {
            log: self,
            runs: BlockId::runs(blocks),
            index: 0,
        };
        while pending.index < pending.runs.len() {
            self.wait_reserve().await;
            let end: usize = (pending.index + Self::FREE_RUNS).min(pending.runs.len());
            let mut allocator: MutexGuard<BlockAllocator> = self.allocator();
            for run in &pending.runs[pending.index..end] {
                allocator.free_run(run.clone());
            }
            pending.index = end;
        }
    }

    /// Waits asynchronously until no flush is waiting to reserve segments on the allocator.
    fn wait_reserve(&self) -> impl Future<Output = ()> + Send {
        poll_fn(|context| {
            let mut gate: MutexGuard<FreeGate> =
                self.free_gate.lock().expect("free gate lock poisoned");
            if gate.reserving {
                gate.waiters.add_waker(context.waker());
                return Poll::Pending;
            }
            Poll::Ready(())
        })
    }

    /// Updates the reserving flag, waking tasks waiting to free blocks when cleared.
    fn set_reserving(&self, reserving: bool) {
        let waiters: Waiters = {
            let Ok(mut gate) = self.free_gate.lock() else {
                return;
            };
            gate.reserving = reserving;
            if reserving {
                Waiters::default()
            } else {
                gate.waiters.take()
            }
        };
        waiters.wake_all();
    }

    /// Checks whether a flush is currently waiting to reserve segments.
    #[cfg(test)]
    fn is_reserving(&self) -> bool {
        self.free_gate
            .lock()
            .expect("free gate lock poisoned")
            .reserving
    }

    /// Gets the lowest free block index and total free block count.
    pub(crate) fn free_summary(&self) -> (Option<u64>, u64) {
        let allocator: MutexGuard<BlockAllocator> = self.allocator();
        (allocator.lowest_free(), allocator.free_blocks())
    }

    /// Gets the block after the last block currently in use.
    pub(crate) fn allocator_len(&self) -> u64 {
        self.allocator().len()
    }

    /// Checks whether a free run of `count` blocks exists strictly before `block`.
    pub(crate) fn has_free_run_before(&self, count: u64, block: BlockId) -> bool {
        self.allocator().has_free_run_before(count, block)
    }

    /// Checks whether the saved free map holds any block above a free block.
    pub(crate) fn map_needs_compaction(&self) -> bool {
        let allocator: MutexGuard<BlockAllocator> = self.allocator();
        match (allocator.lowest_free(), allocator.map_max_block()) {
            (Some(lowest), Some(highest)) => highest > lowest,
            _ => false,
        }
    }

    /// Gets the active segment count and highest segment block if segments can be compacted.
    pub(crate) fn segment_to_relocate(&self) -> Option<(usize, BlockId)> {
        let mut allocator: MutexGuard<BlockAllocator> = self.allocator();
        let state: MutexGuard<LogState> = self.state();
        let count: usize = state.segments.len();
        let highest: BlockId = state.segments.iter().copied().max()?;
        let can_compact: bool =
            count > 1 || allocator.has_free_run_before(LogSegment::BLOCKS, highest);
        can_compact.then_some((count, highest))
    }

    /// Makes the image of the map of the file's blocks that are free once the `freed` ones are.
    ///
    /// # Note
    /// - The blocks of the log's segments are free in it.
    /// - Its blocks are free blocks of the file.
    /// - Save it once its checkpoint is on disk. See [Log::save_map].
    /// - A new base is encoded while the allocator is unlocked, so a flush doesn't wait for it.
    ///
    /// # Errors
    /// - [Error::Corrupt] if a freed block is invalid, already free, duplicated, or in the map.
    pub(crate) fn map_image(&self, freed: &[BlockId]) -> Result<MapImage, Error> {
        self.map_image_with(freed, &[], false)
    }

    /// Makes a map image as [Log::map_image] does, with extra freed runs and optional forced base.
    pub(crate) fn map_image_with(
        &self,
        freed: &[BlockId],
        extra: &[Range<u64>],
        force_base: bool,
    ) -> Result<MapImage, Error> {
        match self.start_map_with(freed, extra, force_base)? {
            MapStart::Part(image) => Ok(image),
            MapStart::Base(mut base) => {
                base.encode();
                Ok(self.allocator().end_base(base))
            }
        }
    }

    /// Starts the image of the map that [Log::map_image_with] makes.
    fn start_map_with(
        &self,
        freed: &[BlockId],
        extra: &[Range<u64>],
        force_base: bool,
    ) -> Result<MapStart, Error> {
        let mut allocator: MutexGuard<BlockAllocator> = self.allocator();
        let segments: Vec<BlockId> = self.state().segments.clone();
        let segments = segments.iter().map(|segment| LogSegment::run(*segment));
        let freed = freed.iter().map(|block| block.index()..block.index() + 1);
        let extra = extra.iter().cloned();
        allocator.try_start_map_with(freed.chain(segments).chain(extra), force_base)
    }

    /// Saves the map of the last image made, once its checkpoint is on disk.
    ///
    /// # Note
    /// - If the image is of a new base, it frees the blocks of the map that was saved before.
    pub(crate) fn save_map(&self) {
        self.allocator().save_map();
    }

    /// Trims the segments before the one of the `start` off the log, and frees them.
    ///
    /// # Panics
    /// - If the `start` is after the position where the next flush writes.
    pub(crate) fn trim(&self, start: LogPosition) {
        let mut allocator: MutexGuard<BlockAllocator> = self.allocator();
        let trimmed: Vec<BlockId> = self.state().trim(start);
        for segment in trimmed {
            allocator.free_run(LogSegment::run(segment));
        }
    }

    /// Reserves the segments that a flush of the `batch` names, which aren't reserved yet.
    ///
    /// # Note
    /// - A flush names the segment after each one that it starts.
    /// - The allocator stays locked until the log has them, so each map image has them as free.
    /// - A task that frees blocks lets it take the allocator first. See [Log::free].
    fn reserve(&self, batch: Batch) {
        let count: u64 = self.state().unreserved(batch);
        if count == 0 {
            return;
        }
        self.set_reserving(true);
        let _guard: ReserveGuard<'_, F> = ReserveGuard { log: self };
        let mut allocator: MutexGuard<BlockAllocator> = self.allocator();
        let segments = (0..count).map(|_| allocator.alloc_run(LogSegment::BLOCKS));
        let segments: Vec<BlockId> = segments.collect();
        self.state().segments.extend(segments);
    }
}

impl<F: BlockFile> Flush<'_, F> {
    //! Run

    /// Writes the pending records of the log, and syncs them.
    ///
    /// # Errors
    /// - The error that failed the log.
    async fn run(self) -> Result<(), Error> {
        let (batch, grown): (Batch, Waiters) = self.log.state().prepare_batch(self.log.salt);
        grown.wake_all();
        self.log.reserve(batch);
        let runs: Vec<(BlockId, BlockBuf)> = self.log.state().runs(self.log.salt, batch);
        let written: Result<(), Error> = self.log.write(runs).await;
        self.log.end_flush(batch, written)
    }
}

impl<F: BlockFile> Drop for Flush<'_, F> {
    fn drop(&mut self) {
        let waiters: Waiters = {
            let Ok(mut state) = self.log.state.lock() else {
                return;
            };
            state.flushing = false;
            state.waiters.take()
        };
        waiters.wake_all();
    }
}

impl LogState {
    //! Growth

    /// Gets the number of bytes from the log's first block of records to the end of its records.
    ///
    /// # Note
    /// - The pending records count for their bytes, and the ones before them for their blocks.
    fn len(&self) -> u64 {
        let unframed: usize = if self.unframed.is_empty() {
            0
        } else {
            LogRecord::FLUSH_HEADER_LEN + self.unframed.len()
        };
        self.end * BlockBuf::BLOCK_SIZE as u64 + (self.framed.len() + unframed) as u64
    }

    /// Adds the `waker` of a task that waits for the log to grow to the `len`.
    fn add_grown(&mut self, len: u64, waker: &Waker) {
        self.grown_len = Some(self.grown_len.map_or(len, |least| least.min(len)));
        self.grown.add_waker(waker);
    }

    /// Takes the tasks waiting for the log to grow, if it grew to the least length they wait for.
    fn take_grown(&mut self) -> Waiters {
        if self.grown_len.is_some_and(|len| self.len() >= len) {
            self.take_waiting()
        } else {
            Waiters::default()
        }
    }

    /// Takes every task waiting for the log to grow, so that each checks the log again.
    fn take_waiting(&mut self) -> Waiters {
        self.grown_len = None;
        self.grown.take()
    }
}

impl LogState {
    //! Segments

    /// Trims the segments before the one of the `start` off the log, and gives them.
    ///
    /// # Panics
    /// - If the `start` is after the position where the next flush writes.
    fn trim(&mut self, start: LogPosition) -> Vec<BlockId> {
        debug_assert!(start.block <= self.end);

        let count: u64 = start.number().saturating_sub(self.first);
        self.first += count;
        self.segments.drain(..count as usize).collect()
    }
}

impl LogState {
    //! Batch

    /// Prepares the single flush frame to write next.
    ///
    /// # Note
    /// - If a dropped flush already framed records, it reuses that exact frame first.
    /// - This guarantees a later flush frame is never written before the previous one is synced.
    fn prepare_batch(&mut self, salt: u64) -> (Batch, Waiters) {
        let grown: Waiters = if self.framed.is_empty() {
            debug_assert!(!self.unframed.is_empty());

            LogRecord::encode_flush(&mut self.framed, salt, &self.unframed);
            self.unframed.clear();
            self.framed_sequence = self.appended;
            self.take_grown()
        } else {
            Waiters::default()
        };
        debug_assert!(self.framed.len().is_multiple_of(BlockBuf::BLOCK_SIZE));

        let batch: Batch = Batch {
            blocks: (self.framed.len() / BlockBuf::BLOCK_SIZE) as u64,
            sequence: self.framed_sequence,
        };
        (batch, grown)
    }

    /// Gets the number of segments that a flush of the `batch` names, which aren't reserved yet.
    ///
    /// # Note
    /// - A flush names the segment after each one that it starts.
    /// - So it needs each segment up to the one after the last that the batch has blocks of.
    fn unreserved(&self, batch: Batch) -> u64 {
        let named: u64 = (self.end + batch.blocks).div_ceil(LogSegment::RECORD_BLOCKS);
        (named + 1 - self.first).saturating_sub(self.segments.len() as u64)
    }

    /// Copies the pending records of the `batch` to blocks padded with zeros.
    ///
    /// # Note
    /// - It gives the blocks in runs, each with the block it goes to.
    /// - A run doesn't leave its segment.
    /// - A run that starts a segment starts with the header of the log with the `salt`.
    ///
    /// # Panics
    /// - If a segment that the batch names isn't reserved.
    fn runs(&self, salt: u64, batch: Batch) -> Vec<(BlockId, BlockBuf)> {
        debug_assert_eq!(self.unreserved(batch), 0);

        let mut runs: Vec<(BlockId, BlockBuf)> = Vec::default();
        let mut done: u64 = 0;
        while done < batch.blocks {
            let room: u64 =
                LogSegment::RECORD_BLOCKS - (self.end + done) % LogSegment::RECORD_BLOCKS;
            let count: u64 = (batch.blocks - done).min(room);
            runs.push(self.run(salt, batch, done, count));
            done += count;
        }
        runs
    }

    /// Makes the run of the `count` blocks of the `batch` from the `done` one on.
    ///
    /// # Note
    /// - It gives the run with the block it goes to.
    /// - A run that starts a segment starts with the header of the log with the `salt`.
    fn run(&self, salt: u64, batch: Batch, done: u64, count: u64) -> (BlockId, BlockBuf) {
        let at: u64 = self.end + done;
        let (number, offset): (u64, u64) = (
            at / LogSegment::RECORD_BLOCKS,
            at % LogSegment::RECORD_BLOCKS,
        );
        let header: usize = usize::from(offset == 0);
        let mut run: BlockBuf = BlockBuf::new(header + count as usize);
        self.copy_pending(
            batch,
            done,
            &mut run.as_bytes_mut()[header * BlockBuf::BLOCK_SIZE..],
        );
        let segment: u64 = self.segments[(number - self.first) as usize].index();
        if offset > 0 {
            return (BlockId::new(segment + 1 + offset), run);
        }
        let next: BlockId = self.segments[(number + 1 - self.first) as usize];
        let block: BlockBuf = LogSegment { salt, number, next }.to_block();
        run.as_bytes_mut()[..BlockBuf::BLOCK_SIZE].copy_from_slice(block.as_bytes());
        (BlockId::new(segment), run)
    }

    /// Copies the bytes of the `batch` from the `done` block on into the `blocks`, as many as fit.
    fn copy_pending(&self, _batch: Batch, done: u64, blocks: &mut [u8]) {
        let start: usize = done as usize * BlockBuf::BLOCK_SIZE;
        let end: usize = start + blocks.len();
        blocks.copy_from_slice(&self.framed[start..end]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::LogReader;
    use crate::disk::{BlockChain, FaultFile, MemoryFile, StdFile, TempPath};
    use crate::store::suite::{WakeFlag, block_on};
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::Context;
    use std::time::{Duration, Instant};

    /// The salt of the log.
    const SALT: u64 = 0x5A17;

    /// Makes the written keys of a commit that sets the `key` to the `value`.
    fn set(key: &[u8], value: &[u8]) -> KeyWrites {
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(key.to_vec(), Some(value.to_vec()));
        keys
    }

    /// Makes the record of the commit with the `sequence` number, which sets the `key`.
    fn record(sequence: u64, key: &[u8], value: &[u8]) -> Vec<u8> {
        let mut record: Vec<u8> = Vec::default();
        LogRecord::encode(&mut record, SALT, sequence, &[], &set(key, value));
        record
    }

    /// The size of a block.
    const BLOCK: usize = BlockBuf::BLOCK_SIZE;

    /// The length of the value of a record that only sets a one-byte key, and fills `blocks`.
    fn filling(blocks: u64) -> usize {
        blocks as usize * BLOCK - 54 - LogRecord::FLUSH_HEADER_LEN
    }

    /// Creates a log in a new file at the `path`, with no records.
    ///
    /// # Note
    /// - The first block of the file is in use. The log's first segment is after it.
    fn new_log(path: &TempPath) -> Log<StdFile> {
        let file: StdFile = StdFile::create(path.path()).unwrap();
        let allocator: BlockAllocator = BlockAllocator::new(1 + LogSegment::BLOCKS);
        Log::new(file, allocator, BlockId::new(1), SALT, 0)
    }

    /// Gets the next segment that the header of the segment with the `number` names.
    ///
    /// # Note
    /// - The segment starts at the `first` block of the file with the `bytes`.
    fn next_segment(bytes: &[u8], first: u64, number: u64) -> Option<u64> {
        let block: &[u8] = &bytes[first as usize * BLOCK..][..BLOCK];
        let segment: Option<LogSegment> = LogSegment::decode(block, SALT, number);
        segment.map(|segment| segment.next.index())
    }

    /// Gets the indexes of the `blocks`.
    fn indexes(blocks: &[BlockId]) -> Vec<u64> {
        blocks.iter().map(|block| block.index()).collect()
    }

    /// Makes the position at the `block` of records, after the `sequence`.
    ///
    /// # Note
    /// - The `segment` is the first block of the block's segment.
    fn position(segment: u64, block: u64, sequence: u64) -> LogPosition {
        LogPosition {
            segment: BlockId::new(segment),
            block,
            sequence,
        }
    }

    /// Replays the log in the file at the `path`, and gives the sequence numbers of its records.
    fn replay(path: &TempPath) -> Vec<u64> {
        replay_from(path, position(1, 0, 0))
    }

    /// Replays the log in the file at the `path` from the `start` on, as [replay] does.
    fn replay_from(path: &TempPath, start: LogPosition) -> Vec<u64> {
        let file: StdFile = StdFile::open(path.path()).unwrap();
        replay_file(&file, start)
    }

    /// Replays the log in the `file` from the `start` on, as [replay] does.
    fn replay_file<F: BlockFile>(file: &F, start: LogPosition) -> Vec<u64> {
        let mut reader: LogReader<F> = block_on(LogReader::new(file, start, SALT)).unwrap();
        let mut sequences: Vec<u64> = Vec::default();
        while let Some(record) = block_on(reader.next_record()).unwrap() {
            sequences.push(record.sequence());
        }
        sequences
    }

    /// Appends the records of three commits whose flush crosses into the third segment.
    fn append_across_segments(log: &Log<StdFile>) {
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        let value: Vec<u8> = vec![7; filling(2 * LogSegment::RECORD_BLOCKS)];
        assert_eq!(log.append(2, &[], &set(b"b", &value)), Ok(()));
        assert_eq!(log.append(3, &[], &set(b"c", b"3")), Ok(()));
    }

    /// Reads the bytes of the file of the `log`.
    fn read(log: &Log<StdFile>) -> Vec<u8> {
        log.file().contents()
    }

    /// Checks that the `bytes` from the `block` on are the framed `records`, then zeros to the end.
    fn assert_records(bytes: &[u8], block: usize, records: &[Vec<u8>]) {
        let mut framed: Vec<u8> = Vec::default();
        LogRecord::encode_flush(&mut framed, SALT, &records.concat());
        let start: usize = block * BlockBuf::BLOCK_SIZE;
        let end: usize = start + framed.len();
        assert!(bytes[start..end] == framed, "block: {block}");
        assert!(bytes[end..].iter().all(|byte| *byte == 0), "block: {block}");
        assert_eq!(bytes.len() % BlockBuf::BLOCK_SIZE, 0);
    }

    #[test]
    fn append_writes_nothing() {
        let path: TempPath = TempPath::new("append_writes_nothing");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(read(&log), Vec::<u8>::default());
    }

    #[test]
    fn flush_writes_every_record() {
        let path: TempPath = TempPath::new("flush_writes_every_record");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.flush_to(1)), Ok(()));
        let records: [Vec<u8>; 2] = [record(1, b"a", b"1"), record(2, b"b", b"2")];
        let bytes: Vec<u8> = read(&log);
        assert_eq!(next_segment(&bytes, 1, 0), Some(1 + LogSegment::BLOCKS));
        assert_records(&bytes, 2, &records);
    }

    #[test]
    fn flush_starts_a_block() {
        let path: TempPath = TempPath::new("flush_starts_a_block");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.flush_to(1)), Ok(()));
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&log);
        assert_records(&bytes[..3 * BLOCK], 2, &[record(1, b"a", b"1")]);
        assert_records(&bytes, 3, &[record(2, b"b", b"2")]);
    }

    #[test]
    fn record_spans_blocks() {
        let path: TempPath = TempPath::new("record_spans_blocks");
        let log: Log<StdFile> = new_log(&path);
        let value: Vec<u8> = vec![7; 2 * BLOCK];
        assert_eq!(log.append(1, &[], &set(b"a", &value)), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&log);
        assert_eq!(bytes.len(), 5 * BLOCK);
        assert_records(&bytes, 2, &[record(1, b"a", &value)]);
    }

    #[test]
    fn replay_reads_flushed_records() {
        let path: TempPath = TempPath::new("replay_reads_flushed_records");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(log.append(3, &[], &set(b"c", b"3")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        drop(log);
        assert_eq!(replay(&path), [1, 2, 3]);
    }

    #[test]
    fn flush_of_durable_records() {
        let path: TempPath = TempPath::new("flush_of_durable_records");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(block_on(log.flush_to(0)), Ok(()));
        assert_eq!(read(&log), Vec::<u8>::default());
    }

    #[test]
    fn flush_reserves_the_next_segment() {
        let path: TempPath = TempPath::new("flush_reserves_the_next_segment");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let (_, allocator, segments) = log.into_parts();
        assert_eq!(indexes(&segments), [1, 257]);
        assert_eq!(allocator.len(), 513);
    }

    #[test]
    fn unreserved() {
        let blocks: u64 = LogSegment::RECORD_BLOCKS;
        // The log has the segments with the numbers 2 to 4. Its next flush writes at the `end`.
        let test_cases: &[(u64, u64, u64)] = &[
            (2 * blocks, 0, 0),
            (2 * blocks, 1, 0),
            (2 * blocks, 2 * blocks, 0),
            (2 * blocks, 2 * blocks + 1, 1),
            (3 * blocks - 1, 1, 0),
            (3 * blocks - 1, blocks + 1, 0),
            (3 * blocks - 1, blocks + 2, 1),
            (4 * blocks, 1, 1),
            (4 * blocks, 3 * blocks + 1, 4),
        ];
        for (end, batch, expected) in test_cases {
            let path: TempPath = TempPath::new("unreserved");
            let log: Log<StdFile> = new_log(&path);
            let mut state: MutexGuard<LogState> = log.state();
            (state.first, state.end) = (2, *end);
            state.segments = [1, 300, 600].map(BlockId::new).to_vec();
            let batch: Batch = Batch {
                blocks: *batch,
                sequence: 0,
            };
            assert_eq!(
                state.unreserved(batch),
                *expected,
                "end: {end}, batch: {batch:?}"
            );
        }
    }

    #[test]
    fn runs_have_the_records_of_their_batch() {
        let path: TempPath = TempPath::new("runs_have_the_records_of_their_batch");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        let (batch, _): (Batch, Waiters) = log.state().prepare_batch(SALT);
        log.reserve(batch);
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        let runs: Vec<(BlockId, BlockBuf)> = log.state().runs(SALT, batch);
        assert_eq!(runs.len(), 1);
        let (first, blocks): &(BlockId, BlockBuf) = &runs[0];
        let mut expected: Vec<u8> = Vec::default();
        LogRecord::encode_flush(&mut expected, SALT, &record(1, b"a", b"1"));
        let records: &[u8] = &blocks.as_bytes()[BLOCK..];
        assert_eq!((first.index(), records.len()), (1, BLOCK));
        assert_eq!(records, expected.as_slice());
    }

    #[test]
    fn append_and_flush_go_on_while_the_allocator_is_locked() {
        let path: TempPath = TempPath::new("append_and_flush_go_on_while_the_allocator_is_locked");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let allocator: MutexGuard<BlockAllocator> = log.allocator();
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(log.position().sequence, 2);
        drop(allocator);
        drop(log);
        assert_eq!(replay(&path), [1, 2]);
    }

    /// Waits until the `check` passes, for a while.
    fn wait_until(check: impl Fn() -> bool) -> bool {
        let start: Instant = Instant::now();
        while !check() && start.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        check()
    }

    #[test]
    fn a_flush_shows_that_it_waits_for_the_allocator() {
        let path: TempPath = TempPath::new("a_flush_shows_that_it_waits_for_the_allocator");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        let allocator: MutexGuard<BlockAllocator> = log.allocator();
        std::thread::scope(|scope| {
            let flush = scope.spawn(|| block_on(log.sync()));
            assert!(wait_until(|| log.is_reserving()));
            assert_eq!(log.state().segments.len(), 1);
            drop(allocator);
            assert_eq!(flush.join().unwrap(), Ok(()));
        });
        assert!(!log.is_reserving());
        assert_eq!(indexes(&log.state().segments), [1, 257]);
    }

    #[test]
    fn a_free_of_blocks_lets_a_flush_that_waits_go_first() {
        let path: TempPath = TempPath::new("a_free_of_blocks_lets_a_flush_that_waits_go_first");
        let log: Log<StdFile> = new_log(&path);
        let blocks: Vec<BlockId> = log.alloc_run(4).run(4);
        log.set_reserving(true);
        let (flag, waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&waker);
        let mut free = pin!(log.free(&blocks[..2]));
        assert!(free.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        assert_eq!(log.allocator().free(), []);
        log.set_reserving(false);
        assert!(flag.is_woken());
        assert_eq!(free.as_mut().poll(&mut context), Poll::Ready(()));
        assert_eq!(log.allocator().free(), [(257, 259)]);
    }

    #[test]
    fn reserve_wakes_free_waiters_after_releasing_allocator() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::Wake;

        struct Reentrant {
            log: Arc<Log<StdFile>>,
            woken: AtomicBool,
        }

        impl Wake for Reentrant {
            fn wake(self: Arc<Self>) {
                drop(self.log.allocator());
                self.woken.store(true, Ordering::Release);
            }
        }

        let path: TempPath = TempPath::new("reserve_wakes_free_waiters_after_releasing_allocator");
        let log: Arc<Log<StdFile>> = Arc::new(new_log(&path));
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        let (batch, _): (Batch, Waiters) = log.state().prepare_batch(SALT);
        let blocks: Vec<BlockId> = log.alloc_run(2).run(2);
        let allocator: MutexGuard<BlockAllocator> = log.allocator();
        let reentrant: Arc<Reentrant> = Arc::new(Reentrant {
            log: log.clone(),
            woken: AtomicBool::new(false),
        });
        let waker: Waker = Waker::from(reentrant.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut free = pin!(log.free(&blocks));
        std::thread::scope(|scope| {
            let log_ref: &Log<StdFile> = &log;
            let reserving = scope.spawn(move || log_ref.reserve(batch));
            assert!(wait_until(|| log.is_reserving()));
            assert!(free.as_mut().poll(&mut context).is_pending());
            drop(allocator);
            reserving.join().unwrap();
        });
        assert!(reentrant.woken.load(Ordering::Acquire));
        assert_eq!(free.as_mut().poll(&mut context), Poll::Ready(()));
    }

    #[test]
    fn map_image_frees_the_segments() {
        let path: TempPath = TempPath::new("map_image_frees_the_segments");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let first: BlockId = log.alloc_run(2);
        let image: MapImage = log.map_image(&[first]).unwrap();
        assert_eq!(image.first(), BlockId::new(515));
        block_on(image.write(log.file())).unwrap();
        let (part, _): (Vec<u8>, Vec<BlockId>) =
            block_on(BlockChain::read(log.file(), image.first())).unwrap();
        // No part before it, the length, no changes, then one freed run.
        let numbers: [u64; 5] = [u64::MAX, 515, 0, 1, 514];
        assert_eq!(part, numbers.map(u64::to_le_bytes).concat());
        log.save_map();
        let (_, allocator, _) = log.into_parts();
        assert_eq!(allocator.map(), image.parts());
    }

    #[test]
    fn flush_starts_a_segment() {
        let path: TempPath = TempPath::new("flush_starts_a_segment");
        let log: Log<StdFile> = new_log(&path);
        let value: Vec<u8> = vec![7; filling(LogSegment::RECORD_BLOCKS)];
        assert_eq!(log.append(1, &[], &set(b"a", &value)), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(read(&log).len(), 257 * BLOCK);
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&log);
        assert_eq!(next_segment(&bytes, 257, 1), Some(513));
        assert_records(&bytes, 258, &[record(2, b"b", b"2")]);
        drop(log);
        assert_eq!(replay(&path), [1, 2]);
    }

    #[test]
    fn flush_across_segments() {
        let path: TempPath = TempPath::new("flush_across_segments");
        let log: Log<StdFile> = new_log(&path);
        append_across_segments(&log);
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&log);
        let nexts: Vec<Option<u64>> = (0..3)
            .map(|n| next_segment(&bytes, 1 + 256 * n, n))
            .collect();
        assert_eq!(nexts, [Some(257), Some(513), Some(769)]);
        let (_, allocator, segments) = log.into_parts();
        assert_eq!(indexes(&segments), [1, 257, 513, 769]);
        assert_eq!(allocator.len(), 1025);
        assert_eq!(replay(&path), [1, 2, 3]);
    }

    #[test]
    fn position_follows_flushes() {
        let path: TempPath = TempPath::new("position_follows_flushes");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.position(), position(1, 0, 0));
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(log.position(), position(1, 0, 0));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(log.position(), position(1, 1, 1));
        let value: Vec<u8> = vec![7; filling(LogSegment::RECORD_BLOCKS - 1)];
        assert_eq!(log.append(2, &[], &set(b"b", &value)), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(log.position(), position(257, 255, 2));
    }

    #[test]
    fn trim_frees_the_segments_before_the_start() {
        let path: TempPath = TempPath::new("trim_frees_the_segments_before_the_start");
        let log: Log<StdFile> = new_log(&path);
        append_across_segments(&log);
        assert_eq!(block_on(log.sync()), Ok(()));
        let start: LogPosition = log.position();
        assert_eq!(start, position(513, 2 * LogSegment::RECORD_BLOCKS + 1, 3));
        log.trim(start);
        log.trim(start);
        let value: Vec<u8> = vec![7; filling(LogSegment::RECORD_BLOCKS)];
        assert_eq!(log.append(4, &[], &set(b"d", &value)), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let (_, allocator, segments) = log.into_parts();
        assert_eq!(indexes(&segments), [513, 769, 1]);
        assert_eq!(
            (allocator.len(), allocator.free()),
            (1025, vec![(257, 513)])
        );
        assert_eq!(replay_from(&path, start), [4]);
    }

    #[test]
    fn alloc_then_free() {
        let path: TempPath = TempPath::new("alloc_then_free");
        let log: Log<StdFile> = new_log(&path);
        let blocks: Vec<BlockId> = log.alloc_run(2).run(2);
        assert_eq!(indexes(&blocks), [257, 258]);
        block_on(log.free(&blocks[..1]));
        let (_, allocator, _) = log.into_parts();
        assert_eq!((allocator.len(), allocator.free()), (259, vec![(257, 258)]));
    }

    #[test]
    fn free_of_blocks_in_any_order() {
        let path: TempPath = TempPath::new("free_of_blocks_in_any_order");
        let log: Log<StdFile> = new_log(&path);
        let count: u64 = 2 * Log::<StdFile>::FREE_RUNS as u64 + 10;
        let blocks: Vec<BlockId> = log.alloc_run(2 * count).run(2 * count);
        let mut freed: Vec<BlockId> = blocks.iter().copied().step_by(2).collect();
        freed.reverse();
        freed.extend([blocks[3], blocks[1]]);
        block_on(log.free(&freed));
        let (_, allocator, _) = log.into_parts();
        let singles = (3..count).map(|index| (257 + 2 * index, 258 + 2 * index));
        let expected: Vec<(u64, u64)> = [(257, 262)].into_iter().chain(singles).collect();
        assert_eq!(allocator.len(), 257 + 2 * count);
        assert_eq!(allocator.free(), expected);
    }

    /// Makes a flag with a waker that sets it.
    fn flagged() -> (Arc<WakeFlag>, Waker) {
        let flag: Arc<WakeFlag> = Arc::default();
        let waker: Waker = Waker::from(flag.clone());
        (flag, waker)
    }

    #[test]
    fn grown_waits_for_the_length_after_the_start() {
        let path: TempPath = TempPath::new("log-grown-length");
        let log: Log<StdFile> = new_log(&path);
        log.append(1, &[], &set(b"a", b"1")).unwrap();
        block_on(log.sync()).unwrap();
        let start: LogPosition = log.position();
        let (flag, waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&waker);
        let mut grown = pin!(log.grown(2 * BLOCK as u64, move || (start, 1)));
        assert!(grown.as_mut().poll(&mut context).is_pending());
        log.append(2, &[], &set(b"b", b"2")).unwrap();
        block_on(log.sync()).unwrap();
        log.append(3, &[], &set(b"c", &vec![0; filling(1) - 1]))
            .unwrap();
        assert!(grown.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        block_on(log.sync()).unwrap();
        assert!(flag.is_woken());
        assert_eq!(block_on(grown), Ok(true));
    }

    #[test]
    fn grown_waits_for_a_record_after_the_sequence() {
        let path: TempPath = TempPath::new("log-grown-sequence");
        let log: Log<StdFile> = new_log(&path);
        let start: LogPosition = log.position();
        log.append(1, &[], &set(b"a", &vec![0; filling(2)]))
            .unwrap();
        let (flag, waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&waker);
        let mut grown = pin!(log.grown(BLOCK as u64, move || (start, 1)));
        assert!(grown.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        log.append(2, &[], &set(b"b", b"2")).unwrap();
        assert!(flag.is_woken());
        assert_eq!(block_on(grown), Ok(true));
    }

    #[test]
    fn grown_wakes_each_task_at_its_length() {
        let path: TempPath = TempPath::new("log-grown-each");
        let log: Log<StdFile> = new_log(&path);
        let start: LogPosition = log.position();
        let (near_flag, near_waker): (Arc<WakeFlag>, Waker) = flagged();
        let (_, far_waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut near = pin!(log.grown(BLOCK as u64, move || (start, 0)));
        let mut far = pin!(log.grown(2 * BLOCK as u64, move || (start, 0)));
        let mut context: Context = Context::from_waker(&near_waker);
        assert!(near.as_mut().poll(&mut context).is_pending());
        let mut context: Context = Context::from_waker(&far_waker);
        assert!(far.as_mut().poll(&mut context).is_pending());
        log.append(1, &[], &set(b"a", &vec![0; filling(1)]))
            .unwrap();
        assert!(near_flag.is_woken());
        assert_eq!(block_on(near), Ok(true));
        let (far_flag, far_waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&far_waker);
        assert!(far.as_mut().poll(&mut context).is_pending());
        log.append(
            2,
            &[],
            &set(b"b", &vec![0; filling(1) + LogRecord::FLUSH_HEADER_LEN]),
        )
        .unwrap();
        assert!(far_flag.is_woken());
        assert_eq!(block_on(far), Ok(true));
    }

    #[test]
    fn grown_gives_the_error_that_failed_the_log() {
        let file: FaultFile = FaultFile::new();
        let allocator: BlockAllocator = BlockAllocator::new(1 + LogSegment::BLOCKS);
        let log: Log<FaultFile> = Log::new(file.clone(), allocator, BlockId::new(1), SALT, 0);
        let (flag, waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&waker);
        let start: LogPosition = log.position();
        let mut grown = pin!(log.grown(BLOCK as u64, move || (start, 0)));
        assert!(grown.as_mut().poll(&mut context).is_pending());
        file.fail_from(0);
        log.append(1, &[], &set(b"a", b"1")).unwrap();
        assert_eq!(block_on(log.sync()), Err(FaultFile::FAILED));
        assert!(flag.is_woken());
        assert_eq!(block_on(grown), Err(FaultFile::FAILED));
        let start: LogPosition = log.position();
        let later = log.grown(BLOCK as u64, move || (start, 0));
        assert_eq!(block_on(later), Err(FaultFile::FAILED));
    }

    /// Creates a log in the `file` in memory, as [new_log] does.
    fn new_fault_log(file: &FaultFile) -> Log<FaultFile> {
        let allocator: BlockAllocator = BlockAllocator::new(1 + LogSegment::BLOCKS);
        Log::new(file.clone(), allocator, BlockId::new(1), SALT, 0)
    }

    /// Starts a flush of the `log` in the `file` whose writes never finish, and drops it.
    fn drop_flush(file: &FaultFile, log: &Log<FaultFile>) {
        file.stall_writes(true);
        {
            let mut context: Context = Context::from_waker(Waker::noop());
            let mut flush = pin!(log.sync());
            assert!(flush.as_mut().poll(&mut context).is_pending());
        }
        file.stall_writes(false);
    }

    /// Reads the bytes of the `file` that are durable.
    fn read_durable(file: &FaultFile) -> Vec<u8> {
        let durable: MemoryFile = file.crash(0);
        let blocks: usize = block_on(durable.blocks()).unwrap() as usize;
        let buffer: BlockBuf = BlockBuf::new(blocks);
        let buffer: BlockBuf = block_on(durable.read(BlockId::new(0), buffer)).unwrap();
        buffer.as_bytes().to_vec()
    }

    #[test]
    fn flush_after_a_dropped_flush_writes_its_blocks_the_same() {
        let test_cases: &[(usize, usize)] = &[
            (1, 1),
            (filling(1), 1),
            (filling(1) + 1, 2),
            (filling(2) - 1, 2),
        ];
        for finishing in [false, true] {
            for (len, blocks) in test_cases {
                let case: String = format!("len: {len}, finishing: {finishing}");
                let file: FaultFile = FaultFile::new();
                file.finish_dropped_writes(finishing);
                let log: Log<FaultFile> = new_fault_log(&file);
                let value: Vec<u8> = vec![7; *len];
                log.append(1, &[], &set(b"a", &value)).unwrap();
                drop_flush(&file, &log);
                log.append(2, &[], &set(b"b", b"2")).unwrap();
                assert_eq!(block_on(log.sync()), Ok(()), "{case}");
                let bytes: Vec<u8> = read_durable(&file);
                let next: usize = 2 + blocks;
                assert_records(&bytes[..next * BLOCK], 2, &[record(1, b"a", &value)]);
                assert_records(&bytes, next, &[record(2, b"b", b"2")]);
                let end: LogPosition = position(1, *blocks as u64 + 1, 2);
                assert_eq!(log.position(), end, "{case}");
                let replayed: Vec<u64> = replay_file(&file.crash(0), position(1, 0, 0));
                assert_eq!(replayed, [1, 2], "{case}");
            }
        }
    }

    #[test]
    fn flush_after_dropped_flushes() {
        for finishing in [false, true] {
            let file: FaultFile = FaultFile::new();
            file.finish_dropped_writes(finishing);
            let log: Log<FaultFile> = new_fault_log(&file);
            log.append(1, &[], &set(b"a", b"1")).unwrap();
            drop_flush(&file, &log);
            drop_flush(&file, &log);
            log.append(2, &[], &set(b"b", &vec![7; BLOCK])).unwrap();
            drop_flush(&file, &log);
            log.append(3, &[], &set(b"c", b"3")).unwrap();
            assert_eq!(block_on(log.sync()), Ok(()), "finishing: {finishing}");
            let bytes: Vec<u8> = read_durable(&file);
            assert_records(&bytes[..3 * BLOCK], 2, &[record(1, b"a", b"1")]);
            assert_records(
                &bytes,
                3,
                &[record(2, b"b", &vec![7; BLOCK]), record(3, b"c", b"3")],
            );
            assert_eq!(log.position(), position(1, 3, 3), "finishing: {finishing}");
            let replayed: Vec<u64> = replay_file(&file.crash(0), position(1, 0, 0));
            assert_eq!(replayed, [1, 2, 3], "finishing: {finishing}");
        }
    }

    #[test]
    fn dropped_flush_across_segments() {
        for finishing in [false, true] {
            let file: FaultFile = FaultFile::new();
            file.finish_dropped_writes(finishing);
            let log: Log<FaultFile> = new_fault_log(&file);
            let value: Vec<u8> = vec![7; filling(LogSegment::RECORD_BLOCKS) + 1];
            log.append(1, &[], &set(b"a", &value)).unwrap();
            drop_flush(&file, &log);
            log.append(2, &[], &set(b"b", b"2")).unwrap();
            assert_eq!(block_on(log.sync()), Ok(()), "finishing: {finishing}");
            let end: LogPosition = position(257, LogSegment::RECORD_BLOCKS + 2, 2);
            assert_eq!(log.position(), end, "finishing: {finishing}");
            let bytes: Vec<u8> = read_durable(&file);
            assert_records(&bytes, 259, &[record(2, b"b", b"2")]);
            let replayed: Vec<u64> = replay_file(&file.crash(0), position(1, 0, 0));
            assert_eq!(replayed, [1, 2], "finishing: {finishing}");
        }
    }

    #[test]
    fn append_checks_failure_under_the_state_lock() {
        let file: FaultFile = FaultFile::new();
        let log: Log<FaultFile> = new_fault_log(&file);
        let state: MutexGuard<LogState> = log.state();
        let appended: Result<(), Error> = std::thread::scope(|scope| {
            let thread = scope.spawn(|| log.append(1, &[], &set(b"a", b"1")));
            std::thread::sleep(Duration::from_millis(10));
            let _ = log.failure.set(FaultFile::FAILED);
            drop(state);
            thread.join().unwrap()
        });
        assert_eq!(appended, Err(FaultFile::FAILED));
        assert_eq!(log.state().appended, 0);
    }

    #[test]
    fn dropped_flush_wakes_the_tasks_that_wait_for_its_blocks() {
        let file: FaultFile = FaultFile::new();
        let log: Log<FaultFile> = new_fault_log(&file);
        let (flag, waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&waker);
        let start: LogPosition = log.position();
        let mut grown = pin!(log.grown(BLOCK as u64, move || (start, 0)));
        log.append(1, &[], &set(b"a", b"1")).unwrap();
        assert!(grown.as_mut().poll(&mut context).is_pending());
        drop_flush(&file, &log);
        assert!(flag.is_woken());
        assert_eq!(block_on(grown), Ok(true));
    }

    #[test]
    fn stop_grown_wakes_and_ends_waiters() {
        let file: FaultFile = FaultFile::new();
        let log: Log<FaultFile> = new_fault_log(&file);
        let (flag, waker): (Arc<WakeFlag>, Waker) = flagged();
        let mut context: Context = Context::from_waker(&waker);
        let start: LogPosition = log.position();
        let mut grown = pin!(log.grown(BLOCK as u64, move || (start, 0)));
        assert!(grown.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        log.stop_grown();
        assert!(flag.is_woken());
        assert_eq!(block_on(grown), Ok(false));
        assert_eq!(
            block_on(log.grown(BLOCK as u64, move || (start, 0))),
            Ok(false)
        );
    }
}
