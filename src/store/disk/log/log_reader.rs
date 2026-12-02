use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, LogRecord};

/// Reads the records of a [Log](crate::disk::Log) from its file, in order.
///
/// # Note
/// - A flush starts at a block. Its records follow each other, then zeros pad its last block.
/// - An invalid record ends its block. The log goes on at the next block if it starts a record.
/// - A record that isn't the next in the sequence, or isn't of the log's salt, is invalid.
/// - The log ends at an invalid record at the start of a block.
pub(crate) struct LogReader<'a, F: BlockFile> {
    file: &'a F,
    salt: u64,

    /// The number of whole blocks in the file.
    blocks: u64,

    /// The bytes read from the `start` block on.
    bytes: Vec<u8>,

    /// The block of the first of the `bytes`.
    start: u64,

    /// The byte offset of the next record.
    offset: u64,

    /// The sequence number of the last record read.
    sequence: u64,
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Constants

    /// The fewest blocks a read reads, unless the file ends first.
    const CHUNK: u64 = 256;

    /// The size of a block.
    const BLOCK_SIZE: u64 = BlockBuf::BLOCK_SIZE as u64;
}

impl<'a, F: BlockFile> LogReader<'a, F> {
    //! Construction

    /// Creates the [LogReader] of the log with the `salt` in the `file`, from the `first` block on.
    ///
    /// # Note
    /// - The log's first record is the one after the `sequence` number.
    pub(crate) async fn new(
        file: &'a F,
        first: u64,
        salt: u64,
        sequence: u64,
    ) -> Result<Self, Error> {
        Ok(Self {
            file,
            salt,
            blocks: file.blocks().await?,
            bytes: Vec::default(),
            start: first,
            offset: first * Self::BLOCK_SIZE,
            sequence,
        })
    }
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Records

    /// Reads the next record, or gives `None` at the end of the log.
    pub(crate) async fn next_record(&mut self) -> Result<Option<LogRecord>, Error> {
        loop {
            if let Some(record) = self.record().await? {
                return Ok(Some(record));
            }
            if self.offset.is_multiple_of(Self::BLOCK_SIZE) {
                return Ok(None);
            }
            self.offset = self.offset.next_multiple_of(Self::BLOCK_SIZE);
        }
    }

    /// Reads the record at the offset, if it is valid.
    async fn record(&mut self) -> Result<Option<LogRecord>, Error> {
        let header: Option<&[u8]> = self.bytes(LogRecord::HEADER_LEN as u64).await?;
        let Some(len) = header.and_then(LogRecord::record_len) else {
            return Ok(None);
        };
        let salt: u64 = self.salt;
        let bytes: Option<&[u8]> = self.bytes(len).await?;
        let record: Option<LogRecord> = bytes.and_then(|bytes| LogRecord::decode(bytes, salt));
        match record {
            Some(record) if record.sequence() == self.sequence + 1 => {
                self.add_record(len);
                Ok(Some(record))
            }
            _ => Ok(None),
        }
    }

    /// Moves past the record of the `len` at the offset.
    fn add_record(&mut self, len: u64) {
        self.offset += len;
        self.sequence += 1;
    }
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Bytes

    /// Gets the `len` bytes from the offset on, or `None` if the file ends first.
    async fn bytes(&mut self, len: u64) -> Result<Option<&[u8]>, Error> {
        let end: Option<u64> = self.offset.checked_add(len);
        let Some(end) = end.filter(|end| *end <= self.blocks * Self::BLOCK_SIZE) else {
            return Ok(None);
        };
        self.discard_before(self.offset / Self::BLOCK_SIZE);
        self.read_to(end.div_ceil(Self::BLOCK_SIZE)).await?;
        let start: usize = (self.offset - self.start * Self::BLOCK_SIZE) as usize;
        Ok(Some(&self.bytes[start..start + len as usize]))
    }

    /// Discards the bytes of the blocks before the `block`.
    ///
    /// # Panics
    /// - If the `block` is before the start.
    fn discard_before(&mut self, block: u64) {
        debug_assert!(block >= self.start);

        let discarded: u64 = (block - self.start) * Self::BLOCK_SIZE;
        self.bytes
            .drain(..discarded.min(self.bytes.len() as u64) as usize);
        self.start = block;
    }

    /// Reads the blocks before the `end` block, unless they were read.
    async fn read_to(&mut self, end: u64) -> Result<(), Error> {
        let first: u64 = self.start + self.bytes.len() as u64 / Self::BLOCK_SIZE;
        if end <= first {
            return Ok(());
        }
        let blocks: u64 = (end - first).max(Self::CHUNK).min(self.blocks - first);
        let buffer: BlockBuf = BlockBuf::new(blocks as usize);
        let buffer: BlockBuf = self.file.read(BlockId::new(first), buffer).await?;
        self.bytes.extend_from_slice(buffer.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{StdFile, TempPath};
    use crate::memory::KeyWrites;
    use crate::store::suite::block_on;

    const BLOCK: usize = BlockBuf::BLOCK_SIZE;

    /// The salt of the log.
    const SALT: u64 = 0x5A17;

    /// Makes the record of the log with the `salt` for the commit with the `sequence` number.
    ///
    /// # Note
    /// - The commit sets a key to the `value`.
    fn salted(salt: u64, sequence: u64, value: &[u8]) -> Vec<u8> {
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(b"key".to_vec(), Some(value.to_vec()));
        let mut record: Vec<u8> = Vec::default();
        LogRecord::encode(&mut record, salt, sequence, &[], &keys);
        record
    }

    /// Makes the record of the commit with the `sequence` number, which sets a key to the `value`.
    fn record(sequence: u64, value: &[u8]) -> Vec<u8> {
        salted(SALT, sequence, value)
    }

    /// Makes a small record with the `sequence` number.
    fn small(sequence: u64) -> Vec<u8> {
        record(sequence, b"value")
    }

    /// Makes a flush of the `records`, padded to whole blocks with zeros.
    fn flush(records: &[Vec<u8>]) -> Vec<u8> {
        let mut flush: Vec<u8> = records.concat();
        flush.resize(flush.len().next_multiple_of(BLOCK), 0);
        flush
    }

    /// Makes the `record` with its last byte changed.
    fn corrupt(mut record: Vec<u8>) -> Vec<u8> {
        *record.last_mut().unwrap() ^= 1;
        record
    }

    /// Reads the log of a file with the `bytes` from the `first` block on, after the `sequence`.
    ///
    /// # Note
    /// - It gives the sequence numbers of the records read.
    fn read_after(bytes: &[u8], first: u64, sequence: u64) -> Vec<u64> {
        let path: TempPath = TempPath::new("read");
        std::fs::write(path.path(), bytes).unwrap();
        let file: StdFile = StdFile::open(path.path()).unwrap();
        let reader = LogReader::new(&file, first, SALT, sequence);
        let mut reader: LogReader<StdFile> = block_on(reader).unwrap();
        let mut sequences: Vec<u64> = Vec::default();
        while let Some(record) = block_on(reader.next_record()).unwrap() {
            sequences.push(record.sequence());
        }
        sequences
    }

    /// Reads the log of a file with the `bytes`, from the `first` block on.
    fn read(bytes: &[u8], first: u64) -> Vec<u64> {
        read_after(bytes, first, 0)
    }

    #[test]
    fn next_record() {
        let large: Vec<u8> = record(2, &[7; 3 * BLOCK]);
        let test_cases: &[(&str, Vec<u8>, &[u64])] = &[
            ("no blocks", Vec::default(), &[]),
            ("zeros", vec![0; BLOCK], &[]),
            ("one flush", flush(&[small(1), small(2)]), &[1, 2]),
            (
                "two flushes",
                [flush(&[small(1)]), flush(&[small(2), small(3)])].concat(),
                &[1, 2, 3],
            ),
            (
                "a large record",
                flush(&[small(1), large.clone(), small(3)]),
                &[1, 2, 3],
            ),
            (
                "cut short",
                flush(&[small(1), large.clone()])[..2 * BLOCK].to_vec(),
                &[1],
            ),
            (
                "a partial block",
                [flush(&[small(1)]), small(2)].concat(),
                &[1],
            ),
            (
                "a bad checksum",
                flush(&[small(1), corrupt(small(2)), small(3)]),
                &[1],
            ),
            (
                "a bad checksum at the start",
                [flush(&[corrupt(small(1))]), flush(&[small(1)])].concat(),
                &[],
            ),
            (
                "a gap",
                [flush(&[small(1)]), flush(&[small(3)])].concat(),
                &[1],
            ),
            (
                "another salt",
                [flush(&[small(1)]), flush(&[salted(SALT + 1, 2, b"value")])].concat(),
                &[1],
            ),
            (
                "a repeat",
                [flush(&[small(1)]), flush(&[small(1)])].concat(),
                &[1],
            ),
            (
                "a zero block",
                [flush(&[small(1)]), vec![0; BLOCK], flush(&[small(2)])].concat(),
                &[1],
            ),
            (
                "an invalid record ends its block",
                [flush(&[small(1), small(5)]), flush(&[small(2)])].concat(),
                &[1, 2],
            ),
            (
                "a torn flush",
                [
                    flush(&[small(1)]),
                    flush(&[corrupt(large.clone()), small(3)]),
                ]
                .concat(),
                &[1],
            ),
        ];
        for (name, bytes, sequences) in test_cases {
            assert_eq!(read(bytes, 0), *sequences, "case: {name}");
        }
    }

    #[test]
    fn next_record_after_a_sequence() {
        let bytes: Vec<u8> = flush(&[small(5), small(6)]);
        assert_eq!(read_after(&bytes, 0, 4), [5, 6]);
        assert_eq!(read_after(&bytes, 0, 5), Vec::<u64>::default());
    }

    #[test]
    fn next_record_from_first() {
        let bytes: Vec<u8> = [flush(&[small(9)]), flush(&[small(1), small(2)])].concat();
        assert_eq!(read(&bytes, 1), [1, 2]);
        assert_eq!(read(&bytes, 2), Vec::<u64>::default());
    }

    #[test]
    fn next_record_past_a_chunk() {
        let mut records: Vec<Vec<u8>> = Vec::default();
        for sequence in 1..=400 {
            records.push(flush(&[record(sequence, &[1; BLOCK / 2])]));
        }
        records.push(flush(&[record(401, &[2; 300 * BLOCK])]));
        let sequences: Vec<u64> = read(&records.concat(), 0);
        assert_eq!(sequences, (1..=401).collect::<Vec<u64>>());
    }
}
