use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, CrashWrite, MemoryFile};
use std::future;
use std::io::ErrorKind;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

/// A block file in memory for tests, with faults that a test stages.
///
/// # Note
/// - Writes, truncates and syncs can be made to fail.
/// - Writes can be made to never finish, all of them or the ones to one block.
/// - A write that never finishes can be made to happen once its future is dropped.
/// - Reads from one block can be made to wait, until the test lets them go on.
/// - A crash can be staged before any write, truncate or sync.
/// - The test gets the file as the staged crash left it, and the file itself goes on.
/// - A clone is the same file, so a test keeps one to stage faults.
/// - It keeps the first block of each read, for a test to see what was read.
#[derive(Clone, Debug)]
pub(crate) struct FaultFile {
    shared: Arc<Shared>,
}

/// What the clones of a [FaultFile] share.
#[derive(Debug)]
struct Shared {
    file: MemoryFile,
    faults: Mutex<Faults>,
}

/// The faults of a [FaultFile].
#[derive(Debug, Default)]
struct Faults {
    /// The number of writes, truncates and syncs so far.
    ops: u64,

    /// The number of the op that fails, with every one after it.
    failing_from: Option<u64>,

    /// The error returned when `failing_from` triggers, defaulting to [FaultFile::FAILED].
    fail_error: Option<Error>,

    /// The error returned by reads while set.
    fail_read: Option<Error>,

    /// Whether writes never finish.
    stalling: bool,

    /// The block that writes to it never finish.
    stalled_write: Option<BlockId>,

    /// Whether a write that never finishes happens once its future is dropped.
    finishing_dropped: bool,

    /// The dropped writes that are yet to happen, which the next sync writes first.
    dropped: Vec<(BlockId, BlockBuf)>,

    /// The block that reads from it wait at.
    stalled_read: Option<BlockId>,

    /// The number of the op that the staged crash comes before, and the seed of its fates.
    staged: Option<(u64, u64)>,

    /// The file as the staged crash left it.
    crashed: Option<MemoryFile>,

    /// The first block of each read since the reads were last taken.
    reads: Vec<BlockId>,
}

/// A write to a [FaultFile] that never finishes.
///
/// # Note
/// - Dropping it leaves the write to the file, if the file's dropped writes happen.
struct StalledWrite<'a> {
    file: &'a FaultFile,
    first: BlockId,
    buffer: BlockBuf,
}

impl FaultFile {
    //! Constants

    /// The error of an op that was made to fail.
    pub(crate) const FAILED: Error = Error::Io {
        kind: ErrorKind::Other,
        os_code: None,
    };
}

impl FaultFile {
    //! Construction

    /// Creates the [FaultFile] with no blocks and no faults.
    pub(crate) fn new() -> Self {
        Self::over(MemoryFile::new())
    }

    /// Creates the [FaultFile] with the blocks of the `file`, and no faults.
    pub(crate) fn over(file: MemoryFile) -> Self {
        let shared: Shared = Shared {
            file,
            faults: Mutex::default(),
        };
        Self {
            shared: Arc::new(shared),
        }
    }
}

impl FaultFile {
    //! Locks

    /// Locks the faults.
    fn faults(&self) -> MutexGuard<'_, Faults> {
        let faults = self.shared.faults.lock();
        faults.unwrap_or_else(PoisonError::into_inner)
    }
}

impl FaultFile {
    //! Properties

    /// Gets the number of writes, truncates and syncs so far.
    pub(crate) fn ops(&self) -> u64 {
        self.faults().ops
    }

    /// Takes the first block of each read since the reads were last taken, in order.
    pub(crate) fn take_reads(&self) -> Vec<BlockId> {
        mem::take(&mut self.faults().reads)
    }

    /// Checks if writes to the `first` block never finish.
    fn is_stalling(&self, first: BlockId) -> bool {
        let faults: MutexGuard<Faults> = self.faults();
        faults.stalling || faults.stalled_write == Some(first)
    }

    /// Checks if reads from the `first` block wait.
    fn is_read_stalled(&self, first: BlockId) -> bool {
        self.faults().stalled_read == Some(first)
    }
}

impl FaultFile {
    //! Faults

    /// Makes the write, truncate or sync with the number `op` fail, and every one after it.
    pub(crate) fn fail_from(&self, op: u64) {
        let mut faults: MutexGuard<Faults> = self.faults();
        faults.failing_from = Some(op);
        faults.fail_error = None;
    }

    /// Makes the write, truncate or sync with the number `op` fail with `error`, and all after.
    pub(crate) fn fail_with(&self, op: u64, error: Error) {
        let mut faults: MutexGuard<Faults> = self.faults();
        faults.failing_from = Some(op);
        faults.fail_error = Some(error);
    }

    /// Makes reads fail with `error` while set.
    pub(crate) fn fail_reads(&self, error: Option<Error>) {
        self.faults().fail_read = error;
    }

    /// Sets whether writes never finish.
    pub(crate) fn stall_writes(&self, stalling: bool) {
        self.faults().stalling = stalling;
    }

    /// Sets the block that writes to it never finish. Without a block, the later ones finish.
    pub(crate) fn stall_writes_at(&self, block: Option<BlockId>) {
        self.faults().stalled_write = block;
    }

    /// Sets whether a write that never finishes happens once its future is dropped.
    ///
    /// # Note
    /// - It happens right before the next sync, which is as late as a [BlockFile] has it.
    pub(crate) fn finish_dropped_writes(&self, finishing: bool) {
        self.faults().finishing_dropped = finishing;
    }

    /// Sets the block that reads from it wait at. Without a block, the waiting reads go on.
    ///
    /// # Note
    /// - A waiting read doesn't wake its task. The test polls it again.
    pub(crate) fn stall_reads_at(&self, block: Option<BlockId>) {
        self.faults().stalled_read = block;
    }
}

impl FaultFile {
    //! Crash

    /// Stages a crash right before the write, truncate or sync with the number `op`.
    ///
    /// # Note
    /// - The `seed` picks what becomes of each unsynced write, as [FaultFile::crash] has it.
    pub(crate) fn crash_before(&self, op: u64, seed: u64) {
        self.faults().staged = Some((op, seed));
    }

    /// Takes the file as the staged crash left it, if the crash came.
    pub(crate) fn take_crashed(&self) -> Option<MemoryFile> {
        self.faults().crashed.take()
    }

    /// Gets the file as a crash now would leave it.
    ///
    /// # Note
    /// - A `seed` of 0 loses every unsynced write, 1 keeps them all and 2 tears them in half.
    /// - Any other `seed` mixes lost, kept, sector and sub-header tears, write order and truncates.
    pub(crate) fn crash(&self, seed: u64) -> MemoryFile {
        const TEARS: [usize; 6] = [16, 48, 512, 1024, BlockBuf::BLOCK_SIZE / 2, 3584];
        let keep_truncate: bool = seed >= 3 && (seed & 1) == 1;
        self.shared.file.crash_with(
            |block, count| match seed {
                0 => (count - 1, CrashWrite::Lost),
                1 => (count - 1, CrashWrite::Kept),
                2 => (count - 1, CrashWrite::Torn(BlockBuf::BLOCK_SIZE / 2)),
                _ => {
                    let mixed: u64 = (seed ^ block.index()).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    let which: usize = (mixed >> 24) as usize % count;
                    let fate: CrashWrite = match (mixed >> 40) as usize % 3 {
                        0 => CrashWrite::Lost,
                        1 => CrashWrite::Kept,
                        _ => CrashWrite::Torn(TEARS[(mixed >> 48) as usize % TEARS.len()]),
                    };
                    (which, fate)
                }
            },
            keep_truncate,
        )
    }

    /// Counts a write, truncate or sync, after the staged crash if it comes before it.
    ///
    /// # Errors
    /// - [FaultFile::FAILED] if the op fails.
    fn add_op(&self) -> Result<(), Error> {
        let mut faults: MutexGuard<Faults> = self.faults();
        let op: u64 = faults.ops;
        if let Some((staged, seed)) = faults.staged
            && staged == op
        {
            faults.crashed = Some(self.crash(seed));
        }
        faults.ops += 1;
        match faults.failing_from {
            Some(failing) if op >= failing => Err(faults.fail_error.unwrap_or(Self::FAILED)),
            _ => Ok(()),
        }
    }
}

impl BlockFile for FaultFile {
    async fn blocks(&self) -> Result<u64, Error> {
        self.shared.file.blocks().await
    }

    async fn read(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        self.faults().reads.push(first);
        let stall = |_: &mut Context| match self.is_read_stalled(first) {
            true => Poll::Pending,
            false => Poll::Ready(()),
        };
        future::poll_fn(stall).await;
        if let Some(error) = self.faults().fail_read {
            return Err(error);
        }
        self.shared.file.read(first, buffer).await
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        if self.is_stalling(first) {
            let _stalled: StalledWrite<'_> = StalledWrite {
                file: self,
                first,
                buffer,
            };
            return future::pending().await;
        }
        self.add_op()?;
        self.shared.file.write(first, buffer).await
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        self.add_op()?;
        self.shared.file.truncate(end).await
    }

    async fn sync(&self) -> Result<(), Error> {
        self.add_op()?;
        let dropped: Vec<(BlockId, BlockBuf)> = mem::take(&mut self.faults().dropped);
        for (first, buffer) in dropped {
            self.shared.file.write(first, buffer).await?;
        }
        self.shared.file.sync().await
    }
}

impl Drop for StalledWrite<'_> {
    fn drop(&mut self) {
        let mut faults: MutexGuard<Faults> = self.file.faults();
        if faults.finishing_dropped {
            let write: (BlockId, BlockBuf) = (self.first, self.buffer.clone());
            faults.dropped.push(write);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::block_on;
    use std::pin::pin;
    use std::task::Waker;

    /// Writes a block of the `byte` to the `block`.
    fn write(file: &FaultFile, block: u64, byte: u8) {
        let mut buffer: BlockBuf = BlockBuf::new(1);
        buffer.as_bytes_mut().fill(byte);
        block_on(file.write(BlockId::new(block), buffer)).unwrap();
    }

    /// Reads the first byte of the `block`, if the file has the block.
    fn first_byte(file: &impl BlockFile, block: u64) -> Option<u8> {
        let buffer = block_on(file.read(BlockId::new(block), BlockBuf::new(1)));
        buffer.ok().map(|buffer| buffer.as_bytes()[0])
    }

    /// Reads the first byte of each of the blocks before the `end`.
    fn first_bytes(file: &impl BlockFile, end: u64) -> Vec<Option<u8>> {
        (0..end).map(|block| first_byte(file, block)).collect()
    }

    #[test]
    fn staged_crash_keeps_the_file_as_it_was() {
        let file: FaultFile = FaultFile::new();
        file.crash_before(3, 0);
        write(&file, 0, 1);
        block_on(file.sync()).unwrap();
        write(&file, 1, 2);
        assert!(file.take_crashed().is_none());
        write(&file, 0, 3);
        assert_eq!(file.ops(), 4);
        let crashed: MemoryFile = file.take_crashed().unwrap();
        assert_eq!(first_bytes(&crashed, 2), [Some(1), None]);
        assert!(file.take_crashed().is_none());
        assert_eq!(first_bytes(&file, 2), [Some(3), Some(2)]);
    }

    #[test]
    fn crash_by_seed() {
        let file: FaultFile = FaultFile::new();
        write(&file, 0, 1);
        block_on(file.sync()).unwrap();
        write(&file, 0, 3);
        write(&file, 1, 2);
        assert_eq!(first_bytes(&file.crash(0), 2), [Some(1), None]);
        assert_eq!(first_bytes(&file.crash(1), 2), [Some(3), Some(2)]);
        let torn: BlockBuf =
            block_on(file.crash(2).read(BlockId::new(0), BlockBuf::new(1))).unwrap();
        assert_eq!((torn.as_bytes()[0], torn.as_bytes()[4095]), (3, 1));
    }

    #[test]
    fn crash_mixes_fates() {
        let file: FaultFile = FaultFile::new();
        for block in 0..64 {
            write(&file, block, 1);
        }
        let crashed: MemoryFile = file.crash(7);
        let bytes: Vec<Option<u8>> = first_bytes(&crashed, 64);
        assert!(bytes.contains(&Some(1)));
        assert!(bytes.contains(&Some(0)) || bytes.contains(&None));
    }

    #[test]
    fn ops_fail_from_a_number_on() {
        let file: FaultFile = FaultFile::new();
        file.fail_from(2);
        write(&file, 0, 1);
        assert_eq!(block_on(file.sync()), Ok(()));
        let buffer: BlockBuf = BlockBuf::new(1);
        assert_eq!(
            block_on(file.write(BlockId::new(0), buffer)).err(),
            Some(FaultFile::FAILED)
        );
        assert_eq!(
            block_on(file.truncate(BlockId::new(0))),
            Err(FaultFile::FAILED)
        );
        assert_eq!(block_on(file.sync()), Err(FaultFile::FAILED));
        assert_eq!(first_bytes(&file, 1), [Some(1)]);
        file.fail_from(u64::MAX);
        write(&file, 0, 3);
        assert_eq!(file.ops(), 6);
        assert_eq!(first_bytes(&file.crash(0), 1), [Some(1)]);
    }

    #[test]
    fn writes_stall() {
        let file: FaultFile = FaultFile::new();
        file.stall_writes(true);
        let mut context: Context = Context::from_waker(Waker::noop());
        {
            let mut stalled = pin!(file.write(BlockId::new(0), BlockBuf::new(1)));
            assert!(stalled.as_mut().poll(&mut context).is_pending());
            assert!(stalled.as_mut().poll(&mut context).is_pending());
        }
        assert_eq!(block_on(file.sync()), Ok(()));
        file.stall_writes(false);
        write(&file, 0, 1);
        assert_eq!(file.ops(), 2);
        assert_eq!(first_bytes(&file, 1), [Some(1)]);
    }

    /// Starts a write of a block of the `byte` to the `block` that never finishes, and drops it.
    fn drop_write(file: &FaultFile, block: u64, byte: u8) {
        let mut buffer: BlockBuf = BlockBuf::new(1);
        buffer.as_bytes_mut().fill(byte);
        let mut context: Context = Context::from_waker(Waker::noop());
        let mut stalled = pin!(file.write(BlockId::new(block), buffer));
        assert!(stalled.as_mut().poll(&mut context).is_pending());
    }

    #[test]
    fn writes_stall_at_a_block() {
        let file: FaultFile = FaultFile::new();
        file.stall_writes_at(Some(BlockId::new(1)));
        write(&file, 0, 1);
        drop_write(&file, 1, 2);
        file.stall_writes_at(None);
        write(&file, 1, 3);
        assert_eq!(file.ops(), 2);
        assert_eq!(first_bytes(&file, 2), [Some(1), Some(3)]);
    }

    #[test]
    fn dropped_writes_happen_before_the_next_sync() {
        let test_cases: &[(bool, [Option<u8>; 2])] =
            &[(false, [Some(3), None]), (true, [Some(1), Some(2)])];
        for (finishing, synced) in test_cases {
            let file: FaultFile = FaultFile::new();
            file.finish_dropped_writes(*finishing);
            file.stall_writes(true);
            drop_write(&file, 0, 1);
            drop_write(&file, 1, 2);
            file.stall_writes(false);
            write(&file, 0, 3);
            assert_eq!(
                first_bytes(&file, 2),
                [Some(3), None],
                "finishing: {finishing}"
            );
            block_on(file.sync()).unwrap();
            assert_eq!(file.ops(), 2, "finishing: {finishing}");
            assert_eq!(
                first_bytes(&file.crash(0), 2),
                *synced,
                "finishing: {finishing}"
            );
            block_on(file.sync()).unwrap();
            write(&file, 1, 4);
            block_on(file.sync()).unwrap();
            assert_eq!(
                first_bytes(&file.crash(0), 2)[1],
                Some(4),
                "finishing: {finishing}"
            );
        }
    }

    #[test]
    fn reads_stall_at_a_block() {
        let file: FaultFile = FaultFile::new();
        write(&file, 0, 1);
        write(&file, 1, 2);
        file.stall_reads_at(Some(BlockId::new(1)));
        let mut context: Context = Context::from_waker(Waker::noop());
        let mut stalled = pin!(file.read(BlockId::new(1), BlockBuf::new(1)));
        assert!(stalled.as_mut().poll(&mut context).is_pending());
        assert_eq!(first_byte(&file, 0), Some(1));
        assert!(stalled.as_mut().poll(&mut context).is_pending());
        file.stall_reads_at(None);
        let Poll::Ready(read) = stalled.as_mut().poll(&mut context) else {
            panic!("the read still waits");
        };
        assert_eq!(read.map(|buffer| buffer.as_bytes()[0]), Ok(2));
    }

    #[test]
    fn over_another_file() {
        let file: FaultFile = FaultFile::new();
        write(&file, 0, 7);
        block_on(file.sync()).unwrap();
        write(&file, 1, 8);
        let over: FaultFile = FaultFile::over(file.crash(0));
        assert_eq!(over.ops(), 0);
        write(&over, 2, 9);
        assert_eq!(first_bytes(&over.crash(1), 3), [Some(7), Some(0), Some(9)]);
        assert_eq!(first_bytes(&file.crash(1), 3), [Some(7), Some(8), None]);
    }

    #[test]
    fn take_reads() {
        let file: FaultFile = FaultFile::new();
        write(&file, 0, 1);
        write(&file, 1, 2);
        assert_eq!(first_bytes(&file, 2), [Some(1), Some(2)]);
        assert_eq!(file.take_reads(), [BlockId::new(0), BlockId::new(1)]);
        assert_eq!(file.take_reads(), []);
    }
}
