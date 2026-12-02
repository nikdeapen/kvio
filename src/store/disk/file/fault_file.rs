use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, CrashWrite, MemoryFile};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A block file in memory for tests, with faults that a test stages.
///
/// # Note
/// - A crash can be staged before any write, truncate or sync.
/// - The test gets the file as the staged crash left it, and the file itself goes on.
/// - A clone is the same file, so a test keeps one to stage faults.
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

    /// The number of the op that the staged crash comes before, and the seed of its fates.
    staged: Option<(u64, u64)>,

    /// The file as the staged crash left it.
    crashed: Option<MemoryFile>,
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
    /// - A `seed` of 0 loses every unsynced write, 1 keeps them all and 2 tears them all.
    /// - Any other `seed` picks one of the three for each block.
    pub(crate) fn crash(&self, seed: u64) -> MemoryFile {
        self.shared.file.crash(|block| match seed {
            0 => CrashWrite::Lost,
            1 => CrashWrite::Kept,
            2 => CrashWrite::Torn,
            _ => {
                let mixed: u64 = (seed ^ block.index()).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                [CrashWrite::Lost, CrashWrite::Kept, CrashWrite::Torn][(mixed >> 40) as usize % 3]
            }
        })
    }

    /// Counts a write, truncate or sync, after the staged crash if it comes before it.
    fn add_op(&self) {
        let mut faults: MutexGuard<Faults> = self.faults();
        if let Some((op, seed)) = faults.staged
            && op == faults.ops
        {
            faults.crashed = Some(self.crash(seed));
        }
        faults.ops += 1;
    }
}

impl BlockFile for FaultFile {
    async fn blocks(&self) -> Result<u64, Error> {
        self.shared.file.blocks().await
    }

    async fn read(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        self.shared.file.read(first, buffer).await
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        self.add_op();
        self.shared.file.write(first, buffer).await
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        self.add_op();
        self.shared.file.truncate(end).await
    }

    async fn sync(&self) -> Result<(), Error> {
        self.add_op();
        self.shared.file.sync().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::block_on;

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
}
