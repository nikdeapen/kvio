use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, CrashWrite};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::slice::{ChunksExact, ChunksExactMut};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// A block file held in memory that can simulate crashes.
///
/// # Note
/// - Unsynced writes to a block are kept in order, so a crash can pick any of them.
/// - An unsynced truncate can be lost or kept on crash.
/// - A block that was never written reads as zeros.
#[derive(Debug, Default)]
pub(crate) struct MemoryFile {
    contents: Mutex<Contents>,
}

/// The blocks of a [MemoryFile].
#[derive(Clone, Debug, Default)]
struct Contents {
    /// The blocks as of the last sync.
    durable: BTreeMap<BlockId, Vec<u8>>,

    /// The number of blocks as of the last sync.
    durable_len: u64,

    /// The writes to each block since the last sync, in order.
    written: BTreeMap<BlockId, Vec<Vec<u8>>>,

    /// The number of blocks.
    len: u64,

    /// The fewest blocks since the last sync. The durable blocks from there on were cut off.
    cut: u64,
}

impl MemoryFile {
    //! Construction

    /// Creates the [MemoryFile] with no blocks.
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl MemoryFile {
    //! Locks

    /// Locks the contents.
    fn contents(&self) -> MutexGuard<'_, Contents> {
        self.contents.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MemoryFile {
    //! Crash

    /// Gets the file as it would be after a crash.
    ///
    /// # Note
    /// - Synced blocks always survive. The `fate` of each block decides its last unsynced write.
    pub(crate) fn crash(&self, mut fate: impl FnMut(BlockId) -> CrashWrite) -> Self {
        self.crash_with(|block, count| (count - 1, fate(block)), false)
    }

    /// Gets the file as it would be after a crash with custom write selection and truncate fate.
    ///
    /// # Note
    /// - `fate` receives each block and its count of unsynced writes, returning which write index
    ///   and what [CrashWrite] fate applies.
    /// - When `keep_truncate` is true, any unsynced shrink of the file survives the crash.
    pub(crate) fn crash_with(
        &self,
        mut fate: impl FnMut(BlockId, usize) -> (usize, CrashWrite),
        keep_truncate: bool,
    ) -> Self {
        let contents: MutexGuard<Contents> = self.contents();
        let mut crashed: Contents = Contents {
            written: BTreeMap::default(),
            ..contents.clone()
        };
        if keep_truncate && contents.cut < crashed.durable_len {
            crashed
                .durable
                .retain(|block, _| block.index() < contents.cut);
            crashed.durable_len = contents.cut;
        }
        for (block, writes) in &contents.written {
            let (index, write_fate): (usize, CrashWrite) = fate(*block, writes.len());
            let bytes: &[u8] = &writes[index.min(writes.len() - 1)];
            crashed.add_crashed(*block, bytes, write_fate);
        }
        crashed.cut = crashed.durable_len;
        crashed.len = crashed.durable_len;
        Self {
            contents: Mutex::new(crashed),
        }
    }
}

impl Contents {
    //! Crash

    /// Adds what the `fate` leaves of the unsynced write of the `bytes` to the `block`.
    fn add_crashed(&mut self, block: BlockId, bytes: &[u8], fate: CrashWrite) {
        let len: usize = match fate {
            CrashWrite::Lost => return,
            CrashWrite::Kept => BlockBuf::BLOCK_SIZE,
            CrashWrite::Torn(len) => len.min(BlockBuf::BLOCK_SIZE),
        };
        let zeros = || vec![0; BlockBuf::BLOCK_SIZE];
        let durable: &mut Vec<u8> = self.durable.entry(block).or_insert_with(zeros);
        durable[..len].copy_from_slice(&bytes[..len]);
        self.durable_len = self.durable_len.max(block.index() + 1);
    }
}

impl Contents {
    //! Blocks

    /// Gets the bytes of the `block`, unless it was never written.
    fn block(&self, block: BlockId) -> Option<&Vec<u8>> {
        let durable = || {
            self.durable
                .get(&block)
                .filter(|_| block.index() < self.cut)
        };
        self.written
            .get(&block)
            .and_then(|writes| writes.last())
            .or_else(durable)
    }

    /// Cuts the blocks off from the `end` on.
    fn truncate(&mut self, end: u64) {
        self.written.retain(|block, _| block.index() < end);
        self.len = end;
        self.cut = self.cut.min(end);
    }

    /// Makes every write and truncate durable.
    fn sync(&mut self) {
        let cut: u64 = self.cut;
        self.durable.retain(|block, _| block.index() < cut);
        let written: BTreeMap<BlockId, Vec<Vec<u8>>> = std::mem::take(&mut self.written);
        for (block, mut writes) in written {
            if let Some(last) = writes.pop() {
                self.durable.insert(block, last);
            }
        }
        self.durable_len = self.len;
        self.cut = self.len;
    }
}

impl BlockFile for MemoryFile {
    async fn blocks(&self) -> Result<u64, Error> {
        Ok(self.contents().len)
    }

    async fn read(&self, first: BlockId, mut buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let contents: MutexGuard<Contents> = self.contents();
        if first.index() + buffer.blocks() as u64 > contents.len {
            return Err(Error::from(std::io::Error::from(ErrorKind::UnexpectedEof)));
        }
        let chunks: ChunksExactMut<u8> =
            buffer.as_bytes_mut().chunks_exact_mut(BlockBuf::BLOCK_SIZE);
        for (block, chunk) in (first.index()..).map(BlockId::new).zip(chunks) {
            match contents.block(block) {
                Some(bytes) => chunk.copy_from_slice(bytes),
                None => chunk.fill(0),
            }
        }
        drop(contents);
        Ok(buffer)
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let mut contents: MutexGuard<Contents> = self.contents();
        let chunks: ChunksExact<u8> = buffer.as_bytes().chunks_exact(BlockBuf::BLOCK_SIZE);
        for (block, chunk) in (first.index()..).map(BlockId::new).zip(chunks) {
            contents
                .written
                .entry(block)
                .or_default()
                .push(chunk.to_vec());
        }
        contents.len = contents.len.max(first.index() + buffer.blocks() as u64);
        drop(contents);
        Ok(buffer)
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        self.contents().truncate(end.index());
        Ok(())
    }

    async fn sync(&self) -> Result<(), Error> {
        self.contents().sync();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::block_on;

    /// Creates a buffer where each block is filled with its byte from the `bytes`.
    fn filled(bytes: &[u8]) -> BlockBuf {
        let mut buffer: BlockBuf = BlockBuf::new(bytes.len());
        let chunks: ChunksExactMut<u8> =
            buffer.as_bytes_mut().chunks_exact_mut(BlockBuf::BLOCK_SIZE);
        for (chunk, byte) in chunks.zip(bytes) {
            chunk.fill(*byte);
        }
        buffer
    }

    /// Reads the number of `blocks` from the `first` on.
    fn read(file: &MemoryFile, first: u64, blocks: usize) -> Result<BlockBuf, Error> {
        block_on(file.read(BlockId::new(first), BlockBuf::new(blocks)))
    }

    /// Writes blocks from the `first` on, each filled with its byte from the `bytes`.
    fn write(file: &MemoryFile, first: u64, bytes: &[u8]) {
        block_on(file.write(BlockId::new(first), filled(bytes))).unwrap();
    }

    /// Cuts the `file` off at the `end` block.
    fn truncate(file: &MemoryFile, end: u64) {
        block_on(file.truncate(BlockId::new(end))).unwrap();
    }

    /// Checks that the `file` is the blocks filled with their byte from the `bytes`.
    fn assert_filled(file: &MemoryFile, bytes: &[u8]) {
        assert_eq!(
            block_on(file.blocks()),
            Ok(bytes.len() as u64),
            "bytes: {bytes:?}"
        );
        let buffer: BlockBuf = read(file, 0, bytes.len()).unwrap();
        let expected: BlockBuf = filled(bytes);
        assert!(buffer.as_bytes() == expected.as_bytes(), "bytes: {bytes:?}");
    }

    #[test]
    fn write_then_read() {
        let file: MemoryFile = MemoryFile::new();
        assert_filled(&file, &[]);
        write(&file, 3, &[7]);
        assert_filled(&file, &[0, 0, 0, 7]);
    }

    #[test]
    fn write_many_blocks() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1, 2, 3]);
        write(&file, 1, &[8, 9]);
        assert_filled(&file, &[1, 8, 9]);
        let buffer: BlockBuf = read(&file, 2, 1).unwrap();
        assert!(buffer.as_bytes() == filled(&[9]).as_bytes());
    }

    #[test]
    fn read_past_end() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1]);
        let past: Error = Error::from(std::io::Error::from(ErrorKind::UnexpectedEof));
        assert_eq!(read(&file, 1, 1).unwrap_err(), past);
        assert_eq!(read(&file, 0, 2).unwrap_err(), past);
        assert_eq!(read(&file, 1, 0).unwrap().blocks(), 0);
    }

    #[test]
    fn truncate_then_write() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1, 2, 3]);
        block_on(file.sync()).unwrap();
        truncate(&file, 1);
        assert_filled(&file, &[1]);
        write(&file, 2, &[4]);
        assert_filled(&file, &[1, 0, 4]);
        block_on(file.sync()).unwrap();
        assert_filled(&file.crash(|_| CrashWrite::Lost), &[1, 0, 4]);
    }

    #[test]
    fn crash_keeps_synced() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1]);
        block_on(file.sync()).unwrap();
        assert_filled(&file.crash(|_| CrashWrite::Lost), &[1]);
    }

    #[test]
    fn crash_loses_unsynced() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1]);
        block_on(file.sync()).unwrap();
        write(&file, 0, &[2, 2]);
        assert_filled(&file, &[2, 2]);
        assert_filled(&file.crash(|_| CrashWrite::Lost), &[1]);
    }

    #[test]
    fn crash_loses_an_unsynced_truncate() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1, 2, 3]);
        block_on(file.sync()).unwrap();
        truncate(&file, 1);
        write(&file, 2, &[4]);
        assert_filled(&file.crash(|_| CrashWrite::Lost), &[1, 2, 3]);
        assert_filled(&file.crash(|_| CrashWrite::Kept), &[1, 2, 4]);
    }

    #[test]
    fn crash_keeps_unsynced() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[2]);
        assert_filled(&file.crash(|_| CrashWrite::Kept), &[2]);
    }

    #[test]
    fn crash_tears_unsynced() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1]);
        block_on(file.sync()).unwrap();
        write(&file, 0, &[2, 2]);
        for offset in [16, 512, BlockBuf::BLOCK_SIZE / 2] {
            let crashed: MemoryFile = file.crash(|_| CrashWrite::Torn(offset));
            let buffer: BlockBuf = read(&crashed, 0, 2).unwrap();
            let (old, new): (&[u8], &[u8]) = buffer.as_bytes().split_at(BlockBuf::BLOCK_SIZE);
            assert!(old[..offset].iter().all(|byte| *byte == 2));
            assert!(old[offset..].iter().all(|byte| *byte == 1));
            assert!(new[..offset].iter().all(|byte| *byte == 2));
            assert!(new[offset..].iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn crash_can_keep_truncate_and_pick_earlier_unsynced_write() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1, 2, 3]);
        block_on(file.sync()).unwrap();
        truncate(&file, 1);
        write(&file, 0, &[4]);
        write(&file, 0, &[5]);
        let crashed: MemoryFile = file.crash_with(
            |_, count| {
                assert_eq!(count, 2);
                (0, CrashWrite::Kept)
            },
            true,
        );
        assert_filled(&crashed, &[4]);
        let torn: MemoryFile = file.crash_with(|_, _| (0, CrashWrite::Torn(64)), true);
        let buffer: BlockBuf = read(&torn, 0, 1).unwrap();
        assert!(buffer.as_bytes()[..64].iter().all(|byte| *byte == 4));
        assert!(buffer.as_bytes()[64..].iter().all(|byte| *byte == 1));
    }

    #[test]
    fn crash_chooses_per_block() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1, 1, 1]);
        let crashed: MemoryFile = file.crash(|block| match block.index() {
            1 => CrashWrite::Lost,
            _ => CrashWrite::Kept,
        });
        assert_filled(&crashed, &[1, 0, 1]);
        let crashed: MemoryFile = file.crash(|block| match block.index() {
            2 => CrashWrite::Lost,
            _ => CrashWrite::Kept,
        });
        assert_filled(&crashed, &[1, 1]);
    }

    #[test]
    fn crashed_file_is_usable() {
        let file: MemoryFile = MemoryFile::new();
        write(&file, 0, &[1]);
        let crashed: MemoryFile = file.crash(|_| CrashWrite::Kept);
        write(&crashed, 0, &[2]);
        block_on(crashed.sync()).unwrap();
        assert_filled(&crashed.crash(|_| CrashWrite::Lost), &[2]);
    }
}
