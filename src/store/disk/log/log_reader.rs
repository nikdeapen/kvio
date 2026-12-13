use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, LogPosition, LogRecord, LogSegment};

/// Reads the records of a [Log](crate::disk::Log) from its file, in order.
///
/// # Note
/// - The blocks of records of the log's segments follow each other, as if they were in a row.
/// - A flush starts at a block. Its records follow each other, then zeros pad its last block.
/// - An invalid record ends its block. The log goes on at the next block if it starts a record.
/// - A record that isn't the next in the sequence, or isn't of the log's salt, is invalid.
/// - The log ends at an invalid record at the start of a block.
/// - It also ends at a segment without a whole header, or past the end of the file.
pub(crate) struct LogReader<'a, F: BlockFile> {
    file: &'a F,
    salt: u64,

    /// The number of whole blocks in the file.
    blocks: u64,

    /// The number of the first of the segments.
    first: u64,

    /// The first block of each segment whose header was read, then of the next segment.
    segments: Vec<BlockId>,

    /// The bytes read from the `start` block of records on.
    bytes: Vec<u8>,

    /// The block of records of the first of the `bytes`, counted over the log's segments.
    start: u64,

    /// The byte offset of the next record, counted over the log's blocks of records.
    offset: u64,

    /// The sequence number of the last record read.
    sequence: u64,
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Constants

    /// The fewest blocks a read reads, unless its segment or the file ends first.
    const CHUNK: u64 = 256;

    /// The size of a block.
    const BLOCK_SIZE: u64 = BlockBuf::BLOCK_SIZE as u64;
}

impl<'a, F: BlockFile> LogReader<'a, F> {
    //! Construction

    /// Creates the [LogReader] of the log with the `salt` in the `file`, from the `start` on.
    pub(crate) async fn new(file: &'a F, start: LogPosition, salt: u64) -> Result<Self, Error> {
        Ok(Self {
            file,
            salt,
            blocks: file.blocks().await?,
            first: start.number(),
            segments: vec![start.segment],
            bytes: Vec::default(),
            start: start.block,
            offset: start.block * Self::BLOCK_SIZE,
            sequence: start.sequence,
        })
    }
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Conversion

    /// Converts the reader into the first block of each segment it found, from the start's on.
    ///
    /// # Note
    /// - They are the segments whose header it read, then the segment the last of them names.
    pub(crate) fn into_segments(self) -> Vec<BlockId> {
        self.segments
    }
}

impl<'a, F: BlockFile> LogReader<'a, F> {
    //! Segments

    /// Reads the headers of the segments of the log with the `salt` in the `file`.
    ///
    /// # Note
    /// - It gives what [LogReader::into_segments] gives, from the segment of the `start` on.
    /// - It reads no records. A reader of the records finds no segment but these.
    pub(crate) async fn read_segments(
        file: &'a F,
        start: LogPosition,
        salt: u64,
    ) -> Result<Vec<BlockId>, Error> {
        let mut reader: Self = Self::new(file, start, salt).await?;
        let mut number: u64 = reader.first;
        while reader.segment(number).await?.is_some() {
            number += 1;
        }
        Ok(reader.into_segments())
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

    /// Gets the `len` bytes from the offset on, or `None` if the log's blocks end first.
    async fn bytes(&mut self, len: u64) -> Result<Option<&[u8]>, Error> {
        let first: u64 = self.offset / Self::BLOCK_SIZE;
        let end: Option<u64> = self.offset.checked_add(len);
        let Some(end) = end.filter(|end| end.div_ceil(Self::BLOCK_SIZE) - first <= self.blocks)
        else {
            return Ok(None);
        };
        let Ok(len) = usize::try_from(len) else {
            return Ok(None);
        };
        self.discard_before(first);
        if !self.read_to(end.div_ceil(Self::BLOCK_SIZE)).await? {
            return Ok(None);
        }
        let start: usize = (self.offset - self.start * Self::BLOCK_SIZE) as usize;
        Ok(Some(&self.bytes[start..start + len]))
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

    /// Reads the blocks of records before the `end` one, unless they were read.
    ///
    /// # Note
    /// - It gives whether the log has them.
    async fn read_to(&mut self, end: u64) -> Result<bool, Error> {
        let mut first: u64 = self.start + self.bytes.len() as u64 / Self::BLOCK_SIZE;
        while first < end {
            match self.read_at(first).await? {
                Some(count) => first += count,
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Reads blocks of records from the `first` on, up to the end of its segment.
    ///
    /// # Note
    /// - It gives the number of blocks read, or `None` if the log doesn't have the first one.
    async fn read_at(&mut self, first: u64) -> Result<Option<u64>, Error> {
        let (number, at): (u64, u64) = (
            first / LogSegment::RECORD_BLOCKS,
            first % LogSegment::RECORD_BLOCKS,
        );
        let Some(segment) = self.segment(number).await? else {
            return Ok(None);
        };
        let block: u64 = segment.index() + 1 + at;
        let count: u64 = (LogSegment::RECORD_BLOCKS - at)
            .min(Self::CHUNK)
            .min(self.blocks.saturating_sub(block));
        if count == 0 {
            return Ok(None);
        }
        let buffer: BlockBuf = BlockBuf::new(count as usize);
        let buffer: BlockBuf = self.file.read(BlockId::new(block), buffer).await?;
        self.bytes.extend_from_slice(buffer.as_bytes());
        Ok(Some(count))
    }

    /// Gets the first block of the segment with the `number`, reading its header if it wasn't read.
    ///
    /// # Note
    /// - It gives `None` if the segment doesn't have a whole header of the log.
    ///
    /// # Panics
    /// - If it is before the start's segment, or a segment before it doesn't have its header read.
    async fn segment(&mut self, number: u64) -> Result<Option<BlockId>, Error> {
        let read: u64 = self.first + self.segments.len() as u64 - 1;
        debug_assert!(self.first <= number && number <= read);

        let segment: BlockId = self.segments[(number - self.first) as usize];
        if number < read {
            return Ok(Some(segment));
        }
        if segment.index() >= self.blocks {
            return Ok(None);
        }
        let block: BlockBuf = self.file.read(segment, BlockBuf::new(1)).await?;
        let Some(header) = LogSegment::decode(block.as_bytes(), self.salt, number) else {
            return Ok(None);
        };
        self.segments.push(header.next);
        Ok(Some(segment))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KeyWrites;
    use crate::disk::{StdFile, TempPath};
    use crate::store::suite::block_on;
    use std::ops::Range;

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

    /// Makes a file with a log of the blocks of `records`, from the `first` block on.
    ///
    /// # Note
    /// - The log's segments are in a row. Zeros come before the first one.
    fn log_file(first: u64, records: &[u8]) -> Vec<u8> {
        let segment_len: usize = LogSegment::RECORD_BLOCKS as usize * BLOCK;
        let mut file: Vec<u8> = vec![0; first as usize * BLOCK];
        for (number, part) in records.chunks(segment_len).enumerate() {
            let start: u64 = first + number as u64 * LogSegment::BLOCKS;
            let next: BlockId = BlockId::new(start + LogSegment::BLOCKS);
            let segment: LogSegment = LogSegment {
                salt: SALT,
                number: number as u64,
                next,
            };
            file.extend_from_slice(segment.to_block().as_bytes());
            file.extend_from_slice(part);
        }
        file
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

    /// Reads the log of the file with the `bytes`, after the `sequence`.
    ///
    /// # Note
    /// - The log starts at the `first` block.
    /// - It gives what [read_from] gives.
    fn read_file(bytes: &[u8], first: u64, sequence: u64) -> (Vec<u64>, Vec<BlockId>) {
        read_from(bytes, position(first, 0, sequence))
    }

    /// Reads the log of the file with the `bytes`, from the `start` on.
    ///
    /// # Note
    /// - It gives the sequence numbers of the records read, and the segments found.
    fn read_from(bytes: &[u8], start: LogPosition) -> (Vec<u64>, Vec<BlockId>) {
        let path: TempPath = TempPath::new("read");
        std::fs::write(path.path(), bytes).unwrap();
        let file: StdFile = StdFile::open(path.path()).unwrap();
        let reader = LogReader::new(&file, start, SALT);
        let mut reader: LogReader<StdFile> = block_on(reader).unwrap();
        let mut sequences: Vec<u64> = Vec::default();
        while let Some(record) = block_on(reader.next_record()).unwrap() {
            sequences.push(record.sequence());
        }
        (sequences, reader.into_segments())
    }

    /// Reads the log of the blocks of `records`, after the `sequence`.
    fn read_after(records: &[u8], sequence: u64) -> Vec<u64> {
        read_file(&log_file(0, records), 0, sequence).0
    }

    /// Reads the log of the blocks of `records`.
    fn read(records: &[u8]) -> Vec<u64> {
        read_after(records, 0)
    }

    /// Gets the blocks with the `indexes`.
    fn blocks(indexes: &[u64]) -> Vec<BlockId> {
        indexes.iter().copied().map(BlockId::new).collect()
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
            assert_eq!(read(bytes), *sequences, "case: {name}");
        }
    }

    #[test]
    fn next_record_after_a_sequence() {
        let records: Vec<u8> = flush(&[small(5), small(6)]);
        assert_eq!(read_after(&records, 4), [5, 6]);
        assert_eq!(read_after(&records, 5), Vec::<u64>::default());
    }

    #[test]
    fn next_record_from_first() {
        let bytes: Vec<u8> = log_file(3, &flush(&[small(1), small(2)]));
        assert_eq!(read_file(&bytes, 3, 0), (vec![1, 2], blocks(&[3, 259])));
        assert_eq!(read_file(&bytes, 0, 0), (Vec::default(), blocks(&[0])));
    }

    #[test]
    fn next_record_across_segments() {
        let mut records: Vec<Vec<u8>> = Vec::default();
        for sequence in 1..=400 {
            records.push(flush(&[record(sequence, &[1; BLOCK / 2])]));
        }
        records.push(flush(&[record(401, &[2; 300 * BLOCK]), small(402)]));
        let (sequences, segments) = read_file(&log_file(0, &records.concat()), 0, 0);
        assert_eq!(sequences, (1..=402).collect::<Vec<u64>>());
        assert_eq!(segments, blocks(&[0, 256, 512, 768]));
    }

    #[test]
    fn next_record_from_a_position() {
        let records: Vec<Vec<u8>> = (1..=300)
            .map(|sequence| flush(&[small(sequence)]))
            .collect();
        let bytes: Vec<u8> = log_file(0, &records.concat());
        let test_cases: &[(LogPosition, Range<u64>, &[u64])] = &[
            (position(256, 255, 255), 256..301, &[256, 512]),
            (position(256, 260, 260), 261..301, &[256, 512]),
            (position(256, 260, 259), 0..0, &[256, 512]),
            (position(0, 255, 255), 0..0, &[0]),
            (position(256, 300, 300), 0..0, &[256, 512]),
        ];
        for (start, sequences, segments) in test_cases {
            let expected: (Vec<u64>, Vec<BlockId>) =
                (sequences.clone().collect(), blocks(segments));
            assert_eq!(read_from(&bytes, *start), expected, "start: {start:?}");
        }
    }

    #[test]
    fn next_record_up_to_a_bad_segment() {
        let mut records: Vec<Vec<u8>> = Vec::default();
        for sequence in 1..=300 {
            records.push(flush(&[small(sequence)]));
        }
        let mut bytes: Vec<u8> = log_file(0, &records.concat());
        let header: usize = LogSegment::BLOCKS as usize * BLOCK;
        let test_cases: &[(&str, usize)] = &[("checksum", header + 30), ("salt", header + 4)];
        for (name, at) in test_cases {
            bytes[*at] ^= 1;
            let (sequences, segments) = read_file(&bytes, 0, 0);
            assert_eq!(sequences, (1..=255).collect::<Vec<u64>>(), "case: {name}");
            assert_eq!(segments, blocks(&[0, 256]), "case: {name}");
            bytes[*at] ^= 1;
        }
        let whole: (Vec<u64>, Vec<BlockId>) = read_file(&bytes, 0, 0);
        assert_eq!(whole, ((1..=300).collect(), blocks(&[0, 256, 512])));
    }

    #[test]
    fn next_record_past_the_end_of_the_file() {
        let bytes: Vec<u8> = log_file(0, &flush(&[small(1)]));
        assert_eq!(read_file(&bytes, 2, 0), (Vec::default(), blocks(&[2])));
    }

    /// Reads the segments of the log of the file with the `bytes`, from the `start` on.
    fn segments_from(bytes: &[u8], start: LogPosition) -> Vec<BlockId> {
        let path: TempPath = TempPath::new("read_segments");
        std::fs::write(path.path(), bytes).unwrap();
        let file: StdFile = StdFile::open(path.path()).unwrap();
        block_on(LogReader::read_segments(&file, start, SALT)).unwrap()
    }

    /// Makes a flush of a small record for each of the `sequences`.
    fn small_flushes(sequences: Range<u64>) -> Vec<Vec<u8>> {
        sequences
            .map(|sequence| flush(&[small(sequence)]))
            .collect()
    }

    #[test]
    fn read_segments() {
        let bytes: Vec<u8> = log_file(0, &small_flushes(1..601).concat());
        let test_cases: &[(LogPosition, &[u64])] = &[
            (position(0, 0, 0), &[0, 256, 512, 768]),
            (position(0, 100, 100), &[0, 256, 512, 768]),
            (position(256, 255, 255), &[256, 512, 768]),
            (position(512, 600, 600), &[512, 768]),
            (position(768, 765, 600), &[768]),
            (position(4000, 0, 0), &[4000]),
        ];
        for (start, expected) in test_cases {
            let segments: Vec<BlockId> = segments_from(&bytes, *start);
            assert_eq!(segments, blocks(expected), "start: {start:?}");
            let (_, read): (Vec<u64>, Vec<BlockId>) = read_from(&bytes, *start);
            assert_eq!(segments, read, "start: {start:?}");
        }
    }

    #[test]
    fn read_segments_goes_on_past_a_record_that_isnt_whole() {
        let mut records: Vec<Vec<u8>> = small_flushes(1..601);
        records[9] = flush(&[corrupt(small(10))]);
        let bytes: Vec<u8> = log_file(0, &records.concat());
        let read: (Vec<u64>, Vec<BlockId>) = read_file(&bytes, 0, 0);
        assert_eq!(read, ((1..=9).collect(), blocks(&[0, 256])));
        let segments: Vec<BlockId> = segments_from(&bytes, position(0, 0, 0));
        assert_eq!(segments, blocks(&[0, 256, 512, 768]));
    }

    #[test]
    fn next_record_after_recycled_segments() {
        let number: u64 = 10;
        let start_block: u64 = number * LogSegment::RECORD_BLOCKS;
        let segment: LogSegment = LogSegment {
            salt: SALT,
            number,
            next: BlockId::new(LogSegment::BLOCKS),
        };
        let mut bytes: Vec<u8> = segment.to_block().as_bytes().to_vec();
        bytes.extend_from_slice(&flush(&[small(1001), small(1002)]));
        let start: LogPosition = position(0, start_block, 1000);
        assert!(start_block > (bytes.len() / BLOCK) as u64);
        assert_eq!(
            read_from(&bytes, start),
            (vec![1001, 1002], blocks(&[0, LogSegment::BLOCKS]))
        );
    }

    #[test]
    fn read_segments_up_to_a_bad_segment() {
        let mut bytes: Vec<u8> = log_file(0, &small_flushes(1..601).concat());
        let header: usize = LogSegment::BLOCKS as usize * BLOCK;
        let test_cases: &[(&str, usize)] = &[("checksum", header + 30), ("salt", header + 4)];
        for (name, at) in test_cases {
            bytes[*at] ^= 1;
            let segments: Vec<BlockId> = segments_from(&bytes, position(0, 0, 0));
            assert_eq!(segments, blocks(&[0, 256]), "case: {name}");
            bytes[*at] ^= 1;
        }
    }
}
