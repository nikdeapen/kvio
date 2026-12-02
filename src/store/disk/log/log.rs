use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, LogReader, LogRecord};
use crate::memory::{KeyRange, KeyWrites};
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Poll, Waker};

/// The write-ahead log of a store, at the end of its file.
///
/// # Note
/// - A commit appends its record. A flush writes the records to new blocks, then syncs them.
/// - A flush only writes blocks past the synced ones. So a torn write can't harm a durable record.
/// - One task flushes at a time. The tasks that wait meanwhile share the next flush.
/// - A failed flush fails the log for good.
#[derive(Debug)]
pub(crate) struct Log<F: BlockFile> {
    file: F,
    state: Mutex<LogState>,
    failure: OnceLock<Error>,
}

/// The records of a [Log] that aren't durable yet, and its flushes.
#[derive(Debug, Default)]
struct LogState {
    /// The records after the durable ones.
    pending: Vec<u8>,

    /// The sequence number of the last record appended.
    appended: u64,

    /// The sequence number of the last durable record.
    durable: u64,

    /// The block after the durable records, where the next flush writes.
    end: u64,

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
    /// The first block of the records.
    first: u64,

    /// The number of blocks of the records.
    blocks: u64,

    /// The bytes of the records.
    len: usize,

    /// The sequence number of the last record.
    sequence: u64,
}

impl<F: BlockFile> Log<F> {
    //! Construction

    /// Creates the [Log] in the `file`.
    ///
    /// # Note
    /// - The durable records end at the record with the `sequence` number, before the `end` block.
    pub(crate) fn new(file: F, end: u64, sequence: u64) -> Self {
        let state: LogState = LogState {
            appended: sequence,
            durable: sequence,
            end,
            ..LogState::default()
        };
        Self {
            file,
            state: Mutex::new(state),
            failure: OnceLock::new(),
        }
    }

    /// Opens the [Log] in the `file` from the `first` block on. Each record goes to the `replay`.
    ///
    /// # Note
    /// - The file is cut off after the last record, and synced, before this returns.
    pub(crate) async fn open(
        file: F,
        first: u64,
        replay: impl FnMut(LogRecord),
    ) -> Result<Self, Error> {
        let (end, sequence): (u64, u64) = Self::replay(&file, first, replay).await?;
        file.truncate(BlockId::new(end)).await?;
        file.sync().await?;
        Ok(Self::new(file, end, sequence))
    }

    /// Gives each record of the log in the `file`, from the `first` block on, to the `replay`.
    ///
    /// # Note
    /// - It gives the block after the last record, and the record's sequence number.
    async fn replay(
        file: &F,
        first: u64,
        mut replay: impl FnMut(LogRecord),
    ) -> Result<(u64, u64), Error> {
        let mut reader: LogReader<F> = LogReader::new(file, first).await?;
        while let Some(record) = reader.next_record().await? {
            replay(record);
        }
        Ok((reader.end(), reader.sequence()))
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

        LogRecord::encode(&mut state.pending, sequence, ranges, keys);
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

    /// Writes the `blocks` of the `batch` to the file, and syncs them.
    async fn write(&self, batch: Batch, blocks: BlockBuf) -> Result<(), Error> {
        self.file.write(BlockId::new(batch.first), blocks).await?;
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
        let (batch, blocks): (Batch, BlockBuf) = self.log.state().batch();
        let written: Result<(), Error> = self.log.write(batch, blocks).await;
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
    fn batch(&self) -> (Batch, BlockBuf) {
        let len: usize = self.pending.len();
        let mut blocks: BlockBuf = BlockBuf::new(len.div_ceil(BlockBuf::BLOCK_SIZE));
        blocks.as_bytes_mut()[..len].copy_from_slice(&self.pending);
        let batch: Batch = Batch {
            first: self.end,
            blocks: blocks.blocks() as u64,
            len,
            sequence: self.appended,
        };
        (batch, blocks)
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

    /// Makes the written keys of a commit that sets the `key` to the `value`.
    fn set(key: &[u8], value: &[u8]) -> KeyWrites {
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(key.to_vec(), Some(value.to_vec()));
        keys
    }

    /// Makes the record of the commit with the `sequence` number, which sets the `key`.
    fn record(sequence: u64, key: &[u8], value: &[u8]) -> Vec<u8> {
        let mut record: Vec<u8> = Vec::default();
        LogRecord::encode(&mut record, sequence, &[], &set(key, value));
        record
    }

    /// Creates a log in a new file at the `path`, with no records.
    fn new_log(path: &TempPath) -> Log<StdFile> {
        Log::new(StdFile::create(path.path()).unwrap(), 1, 0)
    }

    /// Opens the log in the file at the `path`, and gives the sequence numbers of its records.
    fn open_log(path: &TempPath) -> (Log<StdFile>, Vec<u64>) {
        let file: StdFile = StdFile::open(path.path()).unwrap();
        let mut sequences: Vec<u64> = Vec::default();
        let replay = |record: LogRecord| sequences.push(record.sequence());
        let log: Log<StdFile> = block_on(Log::open(file, 1, replay)).unwrap();
        (log, sequences)
    }

    /// Appends the `bytes` to the file at the `path`.
    fn append_bytes(path: &TempPath, bytes: &[u8]) {
        let mut file: std::fs::File = std::fs::OpenOptions::new()
            .append(true)
            .open(path.path())
            .unwrap();
        std::io::Write::write_all(&mut file, bytes).unwrap();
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
        assert_records(&read(&path), 1, &records);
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
        assert_records(
            &bytes[..2 * BlockBuf::BLOCK_SIZE],
            1,
            &[record(1, b"a", b"1")],
        );
        assert_records(&bytes, 2, &[record(2, b"b", b"2")]);
    }

    #[test]
    fn record_spans_blocks() {
        let path: TempPath = TempPath::new("record_spans_blocks");
        let log: Log<StdFile> = new_log(&path);
        let value: Vec<u8> = vec![7; 2 * BlockBuf::BLOCK_SIZE];
        assert_eq!(log.append(1, &[], &set(b"a", &value)), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let bytes: Vec<u8> = read(&path);
        assert_eq!(bytes.len(), 4 * BlockBuf::BLOCK_SIZE);
        assert_records(&bytes, 1, &[record(1, b"a", &value)]);
    }

    #[test]
    fn open_replays_records() {
        let path: TempPath = TempPath::new("open_replays_records");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        drop(log);
        let (_, sequences): (Log<StdFile>, Vec<u64>) = open_log(&path);
        assert_eq!(sequences, [1, 2]);
    }

    #[test]
    fn open_cuts_off_the_tail() {
        let path: TempPath = TempPath::new("open_cuts_off_the_tail");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(log.append(1, &[], &set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        drop(log);
        append_bytes(&path, &[0xff; BlockBuf::BLOCK_SIZE * 3 / 2]);
        let (log, sequences): (Log<StdFile>, Vec<u64>) = open_log(&path);
        assert_eq!(sequences, [1]);
        assert_eq!(read(&path).len(), 2 * BlockBuf::BLOCK_SIZE);
        assert_eq!(log.append(2, &[], &set(b"b", b"2")), Ok(()));
        assert_eq!(block_on(log.sync()), Ok(()));
        let records: [Vec<u8>; 1] = [record(2, b"b", b"2")];
        assert_records(&read(&path), 2, &records);
        drop(log);
        assert_eq!(open_log(&path).1, [1, 2]);
    }

    #[test]
    fn flush_of_durable_records() {
        let path: TempPath = TempPath::new("flush_of_durable_records");
        let log: Log<StdFile> = new_log(&path);
        assert_eq!(block_on(log.sync()), Ok(()));
        assert_eq!(block_on(log.flush_to(0)), Ok(()));
        assert_eq!(read(&path), Vec::<u8>::default());
    }
}
