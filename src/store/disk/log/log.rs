use crate::Error;
use crate::disk::{BlockAllocator, BlockBuf, BlockFile, BlockId, LogReader, LogRecord, LogSegment};
use crate::memory::{KeyRange, KeyWrites};
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Poll, Waker};

/// The write-ahead log of a store, in segments of its file.
///
/// # Note
/// - A commit appends its record. A flush writes the records to new blocks, then syncs them.
/// - Each log has its own salt, which its records' checksums start with.
/// - A flush only writes blocks past the synced ones. So a torn write can't harm a durable record.
/// - A flush that starts a segment writes its header, and reserves the next segment.
/// - The log holds the allocator of its file's blocks, since its flushes reserve segments.
/// - One task flushes at a time. The tasks that wait meanwhile share the next flush.
/// - A failed flush fails the log for good.
#[derive(Debug)]
pub(crate) struct Log<F: BlockFile> {
    file: F,
    salt: u64,
    state: Mutex<LogState>,
    failure: OnceLock<Error>,
}

/// The records of a [Log] that aren't durable yet, its segments, and its flushes.
#[derive(Debug)]
struct LogState {
    /// The records after the durable ones.
    pending: Vec<u8>,

    /// The sequence number of the last record appended.
    appended: u64,

    /// The sequence number of the last durable record.
    durable: u64,

    /// The block of records after the durable records, where the next flush writes.
    ///
    /// # Note
    /// - The blocks of records are counted over the segments, from the first one on.
    end: u64,

    /// The first block of each segment, from the first one on. The last one is reserved.
    segments: Vec<BlockId>,

    /// The allocator of the file's blocks.
    allocator: BlockAllocator,

    /// Whether a task flushes.
    flushing: bool,

    /// The tasks that wait for a flush to end.
    waiters: Vec<Waker>,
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

/// The records that a flush writes.
#[derive(Copy, Clone, Debug)]
struct Batch {
    /// The number of blocks of the records.
    blocks: u64,

    /// The bytes of the records.
    len: usize,

    /// The sequence number of the last record.
    sequence: u64,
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
            pending: Vec::default(),
            appended: sequence,
            durable: sequence,
            end: 0,
            segments: vec![first],
            allocator,
            flushing: false,
            waiters: Vec::default(),
        };
        Self {
            file,
            salt,
            state: Mutex::new(state),
            failure: OnceLock::new(),
        }
    }
}

impl<F: BlockFile> Log<F> {
    //! Conversion

    /// Converts the log into its file, the file's allocator, and the first block of each segment.
    pub(crate) fn into_parts(self) -> (F, BlockAllocator, Vec<BlockId>) {
        let state: LogState = self
            .state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        (self.file, state.allocator, state.segments)
    }
}

impl<F: BlockFile> Log<F> {
    //! Replay

    /// Gives each record of the log with the `salt` in the `file` to the `replay`, in order.
    ///
    /// # Note
    /// - The log's first segment is at the `first` block. Its first record is after the `sequence`.
    /// - It gives the first block of each segment it found, as [LogReader::into_segments] does.
    pub(crate) async fn replay(
        file: &F,
        first: BlockId,
        salt: u64,
        sequence: u64,
        mut replay: impl FnMut(LogRecord),
    ) -> Result<Vec<BlockId>, Error> {
        let mut reader: LogReader<F> = LogReader::new(file, first, salt, sequence).await?;
        while let Some(record) = reader.next_record().await? {
            replay(record);
        }
        Ok(reader.into_segments())
    }
}

impl<F: BlockFile> Log<F> {
    //! Locks

    /// Locks the state.
    fn state(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
    pub(crate) fn append(
        &self,
        sequence: u64,
        ranges: &[KeyRange],
        keys: &KeyWrites,
    ) -> Result<(), Error> {
        self.check()?;
        let mut state: MutexGuard<LogState> = self.state();
        debug_assert_eq!(sequence, state.appended + 1);

        LogRecord::encode(&mut state.pending, self.salt, sequence, ranges, keys);
        state.appended = sequence;
        Ok(())
    }

    /// Checks that the log didn't fail.
    ///
    /// # Errors
    /// - The error that failed the log.
    fn check(&self) -> Result<(), Error> {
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
                return Poll::Ready(Ok(Turn::Flush(Flush { log: self })));
            }
            state.add_waiter(context.waker());
            Poll::Pending
        })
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
        if let Err(error) = written {
            let _ = self.failure.set(error);
            return self.check();
        }
        let mut state: MutexGuard<LogState> = self.state();
        state.pending.drain(..batch.len);
        state.end += batch.blocks;
        state.durable = batch.sequence;
        Ok(())
    }
}

impl<F: BlockFile> Flush<'_, F> {
    //! Run

    /// Writes the pending records of the log, and syncs them.
    ///
    /// # Errors
    /// - The error that failed the log.
    async fn run(self) -> Result<(), Error> {
        let (batch, runs): (Batch, Vec<(BlockId, BlockBuf)>) =
            self.log.state().batch(self.log.salt);
        let written: Result<(), Error> = self.log.write(runs).await;
        self.log.end_flush(batch, written)
    }
}

impl<F: BlockFile> Drop for Flush<'_, F> {
    fn drop(&mut self) {
        let mut state: MutexGuard<LogState> = self.log.state();
        state.flushing = false;
        state.wake_all();
    }
}

impl LogState {
    //! Batch

    /// Copies the pending records to a batch, in blocks padded with zeros.
    ///
    /// # Note
    /// - It gives the blocks in runs, each with the block it goes to.
    /// - A run doesn't leave its segment.
    /// - A run that starts a segment starts with the header of the log with the `salt`.
    fn batch(&mut self, salt: u64) -> (Batch, Vec<(BlockId, BlockBuf)>) {
        let len: usize = self.pending.len();
        let blocks: u64 = len.div_ceil(BlockBuf::BLOCK_SIZE) as u64;
        let mut runs: Vec<(BlockId, BlockBuf)> = Vec::default();
        let mut done: u64 = 0;
        while done < blocks {
            let room: u64 =
                LogSegment::RECORD_BLOCKS - (self.end + done) % LogSegment::RECORD_BLOCKS;
            let count: u64 = (blocks - done).min(room);
            runs.push(self.run(salt, done, count));
            done += count;
        }
        let batch: Batch = Batch {
            blocks,
            len,
            sequence: self.appended,
        };
        (batch, runs)
    }

    /// Makes the run of the `count` pending blocks from the `done` one on.
    ///
    /// # Note
    /// - It gives the run with the block it goes to.
    /// - A run that starts a segment starts with the header of the log with the `salt`.
    fn run(&mut self, salt: u64, done: u64, count: u64) -> (BlockId, BlockBuf) {
        let at: u64 = self.end + done;
        let (number, offset): (u64, u64) = (
            at / LogSegment::RECORD_BLOCKS,
            at % LogSegment::RECORD_BLOCKS,
        );
        let header: usize = usize::from(offset == 0);
        let mut run: BlockBuf = BlockBuf::new(header + count as usize);
        self.copy_pending(
            done,
            &mut run.as_bytes_mut()[header * BlockBuf::BLOCK_SIZE..],
        );
        let segment: u64 = self.segments[number as usize].index();
        if offset > 0 {
            return (BlockId::new(segment + 1 + offset), run);
        }
        let next: BlockId = self.segment(number + 1);
        let block: BlockBuf = LogSegment { salt, number, next }.to_block();
        run.as_bytes_mut()[..BlockBuf::BLOCK_SIZE].copy_from_slice(block.as_bytes());
        (BlockId::new(segment), run)
    }

    /// Copies the pending bytes from the `done` block on into the `blocks`, as many as fit.
    fn copy_pending(&self, done: u64, blocks: &mut [u8]) {
        let start: usize = (done as usize * BlockBuf::BLOCK_SIZE).min(self.pending.len());
        let end: usize = (start + blocks.len()).min(self.pending.len());
        blocks[..end - start].copy_from_slice(&self.pending[start..end]);
    }

    /// Gets the first block of the segment with the `number`, and reserves it if it isn't.
    ///
    /// # Panics
    /// - If a segment before it isn't reserved.
    fn segment(&mut self, number: u64) -> BlockId {
        debug_assert!(number as usize <= self.segments.len());

        if let Some(segment) = self.segments.get(number as usize) {
            return *segment;
        }
        let segment: BlockId = self.allocator.alloc_run(LogSegment::BLOCKS);
        self.segments.push(segment);
        segment
    }
}

impl LogState {
    //! Waiters

    /// Adds the `waker` to the waiters, unless it would wake the same task as one of them.
    fn add_waiter(&mut self, waker: &Waker) {
        if !self.waiters.iter().any(|waiter| waiter.will_wake(waker)) {
            self.waiters.push(waker.clone());
        }
    }

    /// Wakes every waiter.
    fn wake_all(&mut self) {
        for waker in self.waiters.drain(..) {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{StdFile, TempPath};
    use crate::store::suite::block_on;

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
        blocks as usize * BLOCK - 54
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

    /// Replays the log in the file at the `path`, and gives the sequence numbers of its records.
    fn replay(path: &TempPath) -> Vec<u64> {
        let file: StdFile = StdFile::open(path.path()).unwrap();
        let mut sequences: Vec<u64> = Vec::default();
        let replay = |record: LogRecord| sequences.push(record.sequence());
        block_on(Log::replay(&file, BlockId::new(1), SALT, 0, replay)).unwrap();
        sequences
    }

    /// Reads the bytes of the file at the `path`.
    fn read(path: &TempPath) -> Vec<u8> {
        std::fs::read(path.path()).unwrap()
    }

    /// Checks that the `bytes` from the `block` on are the `records`, then zeros to the end.
    fn assert_records(bytes: &[u8], block: usize, records: &[Vec<u8>]) {
        let records: Vec<u8> = records.concat();
        let start: usize = block * BlockBuf::BLOCK_SIZE;
        let end: usize = start + records.len();
        assert!(bytes[start..end] == records, "block: {block}");
        assert!(bytes[end..].iter().all(|byte| *byte == 0), "block: {block}");
        assert_eq!(bytes.len() % BlockBuf::BLOCK_SIZE, 0);
    }

    #[test]
    fn append_writes_nothing() {
        let path: TempPath = TempPath::new("append_writes_nothing");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(read(&path), Vec::<u8>::default());
    }

    #[test]
    fn flush_writes_every_record() {
        let path: TempPath = TempPath::new("flush_writes_every_record");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.flush_to(1)), Ok(()));
        let records: [Vec<u8>; 2] = [record(1, b"a", b"1"), record(2, b"b", b"2")];
        let bytes: Vec<u8> = read(&path);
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
        let bytes: Vec<u8> = read(&path);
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
        let bytes: Vec<u8> = read(&path);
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
        assert_eq!(read(&path), Vec::<u8>::default());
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
    fn flush_starts_a_segment() {
        let path: TempPath = TempPath::new("flush_starts_a_segment");
        let log: Log<StdFile> = new_log(&path);
        let value: Vec<u8> = vec![7; filling(LogSegment::RECORD_BLOCKS)];
        assert_eq!(log.append(1, &[], &set(b"a", &value)), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(read(&path).len(), 257 * BLOCK);
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&path);
        assert_eq!(next_segment(&bytes, 257, 1), Some(513));
        assert_records(&bytes, 258, &[record(2, b"b", b"2")]);
        drop(log);
        assert_eq!(replay(&path), [1, 2]);
    }

    #[test]
    fn flush_across_segments() {
        let path: TempPath = TempPath::new("flush_across_segments");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        let value: Vec<u8> = vec![7; filling(2 * LogSegment::RECORD_BLOCKS)];
        assert_eq!(log.append(2, &[], &set(b"b", &value)), Ok(()));
        assert_eq!(log.append(3, &[], &set(b"c", b"3")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&path);
        let nexts: Vec<Option<u64>> = (0..3)
            .map(|n| next_segment(&bytes, 1 + 256 * n, n))
            .collect();
        assert_eq!(nexts, [Some(257), Some(513), Some(769)]);
        let (_, allocator, segments) = log.into_parts();
        assert_eq!(indexes(&segments), [1, 257, 513, 769]);
        assert_eq!(allocator.len(), 1025);
        assert_eq!(replay(&path), [1, 2, 3]);
    }
}
