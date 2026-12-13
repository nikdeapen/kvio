use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, LogPosition, LogRecord, LogSegment};
use std::collections::VecDeque;

/// Result of attempting to read a single framed flush at a block offset.
enum FlushRead {
    /// No block exists at the offset because the file or segment chain ended.
    Eof,

    /// The block exists, yet does not start a valid flush frame with a matching payload checksum.
    Invalid,

    /// A valid flush frame with its decoded records and the block-aligned offset after it.
    Valid(Vec<LogRecord>, u64),
}

/// Reads the records of a [Log](crate::disk::Log) from its file, in order.
///
/// # Note
/// - The blocks of records of the log's segments follow each other, as if they were in a row.
/// - Each flush starts at a block with a checksummed header, followed by its records and padding.
/// - A corrupt or missing block followed by a valid later flush of this log returns [Error::Corrupt].
/// - An invalid flush at the tail with no valid later flush ends the log cleanly.
/// - The log also ends at a segment without a whole header, or past the end of the file.
pub(crate) struct LogReader<'a, F: BlockFile> {
    file: &'a F,
    salt: u64,

    /// The number of whole blocks in the file.
    blocks: u64,

    /// The number of the first of the segments.
    first: u64,

    /// The starting block offset within the first segment.
    first_in_segment: u64,

    /// The first block of each segment whose header was read, then of the next segment.
    segments: Vec<BlockId>,

    /// The bytes read from the buffered blocks of records.
    bytes: Vec<u8>,

    /// The byte offset in `bytes` corresponding to `start`.
    cursor: usize,

    /// The block of records of the first unread byte, counted over the log's segments.
    start: u64,

    /// The block-aligned byte offset of the next flush, counted over the log's blocks of records.
    offset: u64,

    /// The sequence number of the last record decoded from a flush.
    sequence: u64,

    /// Records already decoded from the current flush frame and waiting to be returned.
    buffered: VecDeque<LogRecord>,

    /// Whether the reader already reached a clean end of the log.
    done: bool,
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
        let offset: u64 = start
            .block
            .checked_mul(Self::BLOCK_SIZE)
            .ok_or(Error::Corrupt)?;
        Ok(Self {
            file,
            salt,
            blocks: file.blocks().await?,
            first: start.number(),
            first_in_segment: start.block % LogSegment::RECORD_BLOCKS,
            segments: vec![start.segment],
            bytes: Vec::default(),
            cursor: 0,
            start: start.block,
            offset,
            sequence: start.sequence,
            buffered: VecDeque::default(),
            done: false,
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

    /// Gets the sequence number of the last record decoded from the log.
    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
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
        while reader.read_segment_header(number).await?.is_some() {
            let Some(next) = number.checked_add(1) else {
                break;
            };
            number = next;
        }
        Ok(reader.into_segments())
    }
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Records

    /// Reads the next record, or gives `None` at a clean end of the log.
    ///
    /// # Errors
    /// - [Error::Corrupt] if mid-log corruption or a sequence gap is detected.
    /// - An I/O error if reading the file fails.
    pub(crate) async fn next_record(&mut self) -> Result<Option<LogRecord>, Error> {
        if let Some(record) = self.buffered.pop_front() {
            return Ok(Some(record));
        }
        if self.done {
            return Ok(None);
        }
        debug_assert!(self.offset.is_multiple_of(Self::BLOCK_SIZE));

        match self.read_flush_at(self.offset).await? {
            FlushRead::Eof => {
                self.done = true;
                Ok(None)
            }
            FlushRead::Valid(records, next_offset) => {
                let first_seq: u64 = records[0].sequence();
                if self.sequence.checked_add(1) == Some(first_seq) {
                    let last_seq: u64 = records.last().expect("non-empty flush").sequence();
                    self.offset = next_offset;
                    self.sequence = last_seq;
                    self.buffered.extend(records);
                    return Ok(self.buffered.pop_front());
                }
                if first_seq > self.sequence {
                    return Err(Error::Corrupt);
                }
                self.check_tail_for_corruption().await?;
                self.done = true;
                Ok(None)
            }
            FlushRead::Invalid => {
                self.check_tail_for_corruption().await?;
                self.done = true;
                Ok(None)
            }
        }
    }

    /// Reads and validates the framed flush starting at the block-aligned `offset`.
    async fn read_flush_at(&mut self, offset: u64) -> Result<FlushRead, Error> {
        let salt: u64 = self.salt;
        let Some(header) = self
            .bytes_at(offset, LogRecord::FLUSH_HEADER_LEN as u64)
            .await?
        else {
            return Ok(FlushRead::Eof);
        };
        let Some((payload_len, payload_checksum)) = LogRecord::decode_flush_header(header, salt)
        else {
            return Ok(FlushRead::Invalid);
        };
        let Some(total) = (LogRecord::FLUSH_HEADER_LEN as u64).checked_add(payload_len) else {
            return Ok(FlushRead::Invalid);
        };
        let Some(next_offset) = offset
            .checked_add(total)
            .and_then(|end| end.checked_next_multiple_of(Self::BLOCK_SIZE))
        else {
            return Ok(FlushRead::Invalid);
        };
        let Some(frame) = self.bytes_at(offset, total).await? else {
            return Ok(FlushRead::Invalid);
        };
        let payload: &[u8] = &frame[LogRecord::FLUSH_HEADER_LEN..];
        let Some(records) = LogRecord::decode_flush_payload(payload, salt, payload_checksum)?
        else {
            return Ok(FlushRead::Invalid);
        };
        Ok(FlushRead::Valid(records, next_offset))
    }

    /// Scans remaining reachable log blocks after `self.offset` for any valid later flush.
    ///
    /// # Note
    /// - Because each flush syncs before the next begins, a valid flush with `sequence > self.sequence`
    ///   after an invalid or stale block can only arise from mid-log corruption.
    async fn check_tail_for_corruption(&mut self) -> Result<(), Error> {
        let Some(mut scan) = self.offset.checked_add(Self::BLOCK_SIZE) else {
            return Ok(());
        };
        loop {
            match self.read_flush_at(scan).await? {
                FlushRead::Eof => return Ok(()),
                FlushRead::Invalid => {
                    let Some(next) = scan.checked_add(Self::BLOCK_SIZE) else {
                        return Ok(());
                    };
                    scan = next;
                }
                FlushRead::Valid(records, next_offset) => {
                    if records[0].sequence() > self.sequence {
                        return Err(Error::Corrupt);
                    }
                    scan = next_offset;
                }
            }
        }
    }
}

impl<F: BlockFile> LogReader<'_, F> {
    //! Bytes

    /// Gets the `len` bytes from the `offset` on, or `None` if the log's blocks end first.
    async fn bytes_at(&mut self, offset: u64, len: u64) -> Result<Option<&[u8]>, Error> {
        let first: u64 = offset / Self::BLOCK_SIZE;
        let end: Option<u64> = offset.checked_add(len);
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
        let start: usize = self.cursor + (offset - self.start * Self::BLOCK_SIZE) as usize;
        Ok(Some(&self.bytes[start..start + len]))
    }

    /// Discards the bytes of the blocks before the `block` with amortized O(1) compaction.
    ///
    /// # Panics
    /// - If the `block` is before the start.
    fn discard_before(&mut self, block: u64) {
        debug_assert!(block >= self.start);

        let unread: usize = self.bytes.len() - self.cursor;
        let advance: u64 = (block - self.start).saturating_mul(Self::BLOCK_SIZE);
        if advance >= unread as u64 {
            self.bytes.clear();
            self.cursor = 0;
        } else {
            self.cursor += advance as usize;
            let min_compact: usize = (Self::CHUNK as usize * BlockBuf::BLOCK_SIZE) / 2;
            if self.cursor >= self.bytes.len() / 2 && self.cursor >= min_compact {
                self.bytes.drain(..self.cursor);
                self.cursor = 0;
            }
        }
        self.start = block;
    }

    /// Reads the blocks of records before the `end` one, unless they were read.
    ///
    /// # Note
    /// - It gives whether the log has them.
    async fn read_to(&mut self, end: u64) -> Result<bool, Error> {
        let unread_blocks: u64 = (self.bytes.len() - self.cursor) as u64 / Self::BLOCK_SIZE;
        let Some(mut first) = self.start.checked_add(unread_blocks) else {
            return Ok(false);
        };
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
        let Some(block) = segment
            .index()
            .checked_add(1)
            .and_then(|b| b.checked_add(at))
        else {
            return Ok(None);
        };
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
    async fn read_segment_header(&mut self, number: u64) -> Result<Option<BlockId>, Error> {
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

    /// Gets the first block of the segment with the `number`, checking for corrupt segment headers.
    ///
    /// # Errors
    /// - [Error::Corrupt] if a segment header that must already be durable is missing or corrupt.
    async fn segment(&mut self, number: u64) -> Result<Option<BlockId>, Error> {
        let read: u64 = self.first + self.segments.len() as u64 - 1;
        debug_assert!(self.first <= number && number <= read);

        let segment: BlockId = self.segments[(number - self.first) as usize];
        if number < read {
            return Ok(Some(segment));
        }
        let must_exist: bool = number == self.first && self.first_in_segment > 0;
        if segment.index() >= self.blocks {
            if must_exist {
                return Err(Error::Corrupt);
            }
            return Ok(None);
        }
        if let Some(found) = self.read_segment_header(number).await? {
            return Ok(Some(found));
        }
        if must_exist {
            return Err(Error::Corrupt);
        }
        self.check_bad_segment(segment, number).await?;
        Ok(None)
    }

    /// Checks whether a segment with a bad header holds committed flushes after `self.sequence`.
    ///
    /// # Note
    /// - A torn first write into a new segment can leave at most one flush at its first block.
    /// - That flush must start at `self.sequence + 1` when reading cleanly reached this segment.
    async fn check_bad_segment(&self, segment: BlockId, number: u64) -> Result<(), Error> {
        let first_record: u64 = segment.index().saturating_add(1);
        let available: u64 =
            LogSegment::RECORD_BLOCKS.min(self.blocks.saturating_sub(first_record));
        if available == 0 {
            return Ok(());
        }
        let buffer: BlockBuf = self
            .file
            .read(
                BlockId::new(first_record),
                BlockBuf::new(available as usize),
            )
            .await?;
        let bytes: &[u8] = buffer.as_bytes();
        let segment_start: Option<u64> = number
            .checked_mul(LogSegment::RECORD_BLOCKS)
            .and_then(|block| block.checked_mul(Self::BLOCK_SIZE));
        let allow_first_unsynced: bool = segment_start == Some(self.offset);
        let expected_next: Option<u64> = self.sequence.checked_add(1);
        let mut seen_later: bool = false;
        let mut pos: usize = 0;
        while pos < bytes.len() {
            let Some((payload_len, payload_checksum)) = LogRecord::decode_flush_header(
                &bytes[pos..pos + LogRecord::FLUSH_HEADER_LEN],
                self.salt,
            ) else {
                pos += BlockBuf::BLOCK_SIZE;
                continue;
            };
            let Some(total) = (LogRecord::FLUSH_HEADER_LEN as u64)
                .checked_add(payload_len)
                .and_then(|len| usize::try_from(len).ok())
            else {
                pos += BlockBuf::BLOCK_SIZE;
                continue;
            };
            let Some(end) = pos.checked_add(total) else {
                pos += BlockBuf::BLOCK_SIZE;
                continue;
            };
            if end > bytes.len() {
                pos += BlockBuf::BLOCK_SIZE;
                continue;
            }
            let payload: &[u8] = &bytes[pos + LogRecord::FLUSH_HEADER_LEN..end];
            let Some(records) =
                LogRecord::decode_flush_payload(payload, self.salt, payload_checksum)?
            else {
                pos += BlockBuf::BLOCK_SIZE;
                continue;
            };
            let first_seq: u64 = records[0].sequence();
            if first_seq > self.sequence {
                if !seen_later
                    && allow_first_unsynced
                    && pos == 0
                    && Some(first_seq) == expected_next
                {
                    seen_later = true;
                } else {
                    return Err(Error::Corrupt);
                }
            }
            pos = end.next_multiple_of(BlockBuf::BLOCK_SIZE);
        }
        Ok(())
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

    /// Makes a framed flush of the `records` with the `salt`, padded to whole blocks with zeros.
    fn flush_salted(salt: u64, records: &[Vec<u8>]) -> Vec<u8> {
        let payload: Vec<u8> = records.concat();
        let mut flush: Vec<u8> = Vec::default();
        LogRecord::encode_flush(&mut flush, salt, &payload);
        flush
    }

    /// Makes a framed flush of the `records`, padded to whole blocks with zeros.
    fn flush(records: &[Vec<u8>]) -> Vec<u8> {
        flush_salted(SALT, records)
    }

    /// Makes the `record` with its last byte changed.
    fn corrupt(mut record: Vec<u8>) -> Vec<u8> {
        *record.last_mut().unwrap() ^= 1;
        record
    }

    /// Flips a byte inside a framed flush's payload, invalidating its payload checksum.
    fn corrupt_flush(mut flush: Vec<u8>) -> Vec<u8> {
        flush[LogRecord::FLUSH_HEADER_LEN] ^= 1;
        flush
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
    fn try_read_from(bytes: &[u8], start: LogPosition) -> Result<(Vec<u64>, Vec<BlockId>), Error> {
        let path: TempPath = TempPath::new("read");
        std::fs::write(path.path(), bytes).unwrap();
        let file: StdFile = StdFile::open(path.path()).unwrap();
        let reader = LogReader::new(&file, start, SALT);
        let mut reader: LogReader<StdFile> = block_on(reader)?;
        let mut sequences: Vec<u64> = Vec::default();
        while let Some(record) = block_on(reader.next_record())? {
            sequences.push(record.sequence());
        }
        Ok((sequences, reader.into_segments()))
    }

    /// Reads the log of the file with the `bytes`, from the `start` on.
    ///
    /// # Note
    /// - It gives the sequence numbers of the records read, and the segments found.
    fn read_from(bytes: &[u8], start: LogPosition) -> (Vec<u64>, Vec<BlockId>) {
        try_read_from(bytes, start).unwrap()
    }

    /// Reads the log of the blocks of `records`, after the `sequence`.
    fn try_read_after(records: &[u8], sequence: u64) -> Result<Vec<u64>, Error> {
        try_read_from(&log_file(0, records), position(0, 0, sequence)).map(|(seqs, _)| seqs)
    }

    /// Reads the log of the blocks of `records`, after the `sequence`.
    fn read_after(records: &[u8], sequence: u64) -> Vec<u64> {
        try_read_after(records, sequence).unwrap()
    }

    /// Reads the log of the blocks of `records`.
    fn try_read(records: &[u8]) -> Result<Vec<u64>, Error> {
        try_read_after(records, 0)
    }

    /// Gets the blocks with the `indexes`.
    fn blocks(indexes: &[u64]) -> Vec<BlockId> {
        indexes.iter().copied().map(BlockId::new).collect()
    }

    #[test]
    fn next_record() {
        let large: Vec<u8> = record(2, &[7; 3 * BLOCK]);
        let ok_cases: &[(&str, Vec<u8>, &[u64])] = &[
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
                [
                    flush(&[small(1)]),
                    flush(std::slice::from_ref(&large))[..BLOCK].to_vec(),
                ]
                .concat(),
                &[1],
            ),
            (
                "a partial block",
                [flush(&[small(1)]), small(2)].concat(),
                &[1],
            ),
            (
                "another salt",
                [
                    flush(&[small(1)]),
                    flush_salted(SALT + 1, &[salted(SALT + 1, 2, b"value")]),
                ]
                .concat(),
                &[1],
            ),
            (
                "a repeat",
                [flush(&[small(1)]), flush(&[small(1)])].concat(),
                &[1],
            ),
            (
                "a torn tail flush",
                [
                    flush(&[small(1)]),
                    corrupt_flush(flush(&[large.clone(), small(3)])),
                ]
                .concat(),
                &[1],
            ),
        ];
        for (name, bytes, sequences) in ok_cases {
            assert_eq!(try_read(bytes), Ok(sequences.to_vec()), "case: {name}");
        }

        let corrupt_cases: &[(&str, Vec<u8>)] = &[
            (
                "a corrupt record inside a checksum-valid flush",
                flush(&[small(1), corrupt(small(2)), small(3)]),
            ),
            (
                "a bad checksum before a valid later flush",
                [corrupt_flush(flush(&[small(1)])), flush(&[small(2)])].concat(),
            ),
            ("a gap", [flush(&[small(1)]), flush(&[small(3)])].concat()),
            (
                "a zero block before a valid later flush",
                [flush(&[small(1)]), vec![0; BLOCK], flush(&[small(2)])].concat(),
            ),
            (
                "a sequence gap inside a flush",
                flush(&[small(1), small(3)]),
            ),
        ];
        for (name, bytes) in corrupt_cases {
            assert_eq!(try_read(bytes), Err(Error::Corrupt), "case: {name}");
        }
    }

    #[test]
    fn next_record_after_a_sequence() {
        let records: Vec<u8> = flush(&[small(5), small(6)]);
        assert_eq!(read_after(&records, 4), [5, 6]);
        assert_eq!(read_after(&records, 5), Vec::<u64>::default());
        assert_eq!(try_read_after(&records, 3), Err(Error::Corrupt));
    }

    #[test]
    fn next_record_from_first() {
        let bytes: Vec<u8> = log_file(3, &flush(&[small(1), small(2)]));
        assert_eq!(read_file(&bytes, 3, 0), (vec![1, 2], blocks(&[3, 259])));
        assert_eq!(
            try_read_from(&bytes, position(0, 0, 0)),
            Err(Error::Corrupt)
        );
        let far: Vec<u8> = log_file(LogSegment::BLOCKS, &flush(&[small(1), small(2)]));
        assert_eq!(read_file(&far, 0, 0), (Vec::default(), blocks(&[0])));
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
            (position(0, 255, 255), 0..0, &[0]),
            (position(256, 300, 300), 0..0, &[256, 512]),
        ];
        for (start, sequences, segments) in test_cases {
            let expected: (Vec<u64>, Vec<BlockId>) =
                (sequences.clone().collect(), blocks(segments));
            assert_eq!(read_from(&bytes, *start), expected, "start: {start:?}");
        }
        assert_eq!(
            try_read_from(&bytes, position(256, 260, 259)),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn next_record_rejects_a_bad_segment_with_committed_flushes() {
        let mut records: Vec<Vec<u8>> = Vec::default();
        for sequence in 1..=300 {
            records.push(flush(&[small(sequence)]));
        }
        let mut bytes: Vec<u8> = log_file(0, &records.concat());
        let header: usize = LogSegment::BLOCKS as usize * BLOCK;
        let test_cases: &[(&str, usize)] = &[("checksum", header + 30), ("salt", header + 4)];
        for (name, at) in test_cases {
            bytes[*at] ^= 1;
            assert_eq!(
                try_read_from(&bytes, position(0, 0, 0)),
                Err(Error::Corrupt),
                "case: {name}"
            );
            bytes[*at] ^= 1;
        }
        let whole: (Vec<u64>, Vec<BlockId>) = read_file(&bytes, 0, 0);
        assert_eq!(whole, ((1..=300).collect(), blocks(&[0, 256, 512])));
    }

    #[test]
    fn next_record_stops_cleanly_at_unsynced_torn_segment_header() {
        let mut records: Vec<Vec<u8>> = small_flushes(1..257);
        let mut bytes: Vec<u8> = log_file(0, &records.concat());
        let header: usize = LogSegment::BLOCKS as usize * BLOCK;
        bytes[header + 30] ^= 1;
        assert_eq!(
            read_file(&bytes, 0, 0),
            ((1..=255).collect(), blocks(&[0, 256]))
        );

        // A single flush with a skipped sequence in a bad segment is corrupt.
        records[255] = flush(&[small(257)]);
        let mut skipped: Vec<u8> = log_file(0, &records.concat());
        skipped[header + 30] ^= 1;
        assert_eq!(
            try_read_from(&skipped, position(0, 0, 0)),
            Err(Error::Corrupt)
        );

        // A valid flush at the second block of a bad segment is corrupt.
        let mut shifted_records: Vec<Vec<u8>> = small_flushes(1..256);
        shifted_records.push(vec![0; BLOCK]);
        shifted_records.push(flush(&[small(256)]));
        let mut shifted: Vec<u8> = log_file(0, &shifted_records.concat());
        shifted[header + 30] ^= 1;
        assert_eq!(
            try_read_from(&shifted, position(0, 0, 0)),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn next_record_rejects_corrupt_mid_segment_start_header() {
        let mut bytes: Vec<u8> = log_file(0, &small_flushes(1..301).concat());
        let header: usize = LogSegment::BLOCKS as usize * BLOCK;
        bytes[header + 30] ^= 1;
        assert_eq!(
            try_read_from(&bytes, position(256, 260, 260)),
            Err(Error::Corrupt)
        );
        // Truncating before the mid-segment header is also corrupt.
        let short: &[u8] = &bytes[..header];
        assert_eq!(
            try_read_from(short, position(256, 260, 260)),
            Err(Error::Corrupt)
        );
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
        records[9] = corrupt_flush(flush(&[small(10)]));
        let bytes: Vec<u8> = log_file(0, &records.concat());
        assert_eq!(
            try_read_from(&bytes, position(0, 0, 0)),
            Err(Error::Corrupt)
        );
        let segments: Vec<BlockId> = segments_from(&bytes, position(0, 0, 0));
        assert_eq!(segments, blocks(&[0, 256, 512, 768]));
    }

    #[test]
    fn block_boundary_padding_does_not_trigger_spurious_reads() {
        use crate::disk::{FaultFile, MemoryFile};

        // Leave 4 zero padding bytes at the end of block 0, followed by a large log.
        let near_block: Vec<u8> = record(1, &vec![1; BLOCK - 54 - LogRecord::FLUSH_HEADER_LEN - 4]);
        let mut flushes: Vec<Vec<u8>> = vec![flush(&[near_block])];
        for seq in 2..=600 {
            flushes.push(flush(&[small(seq)]));
        }
        let raw: Vec<u8> = log_file(0, &flushes.concat());
        let mem: MemoryFile = MemoryFile::new();
        let blocks: usize = raw.len() / BLOCK;
        let mut buf: BlockBuf = BlockBuf::new(blocks);
        buf.as_bytes_mut().copy_from_slice(&raw);
        block_on(mem.write(BlockId::new(0), buf)).unwrap();
        block_on(mem.sync()).unwrap();
        let file: FaultFile = FaultFile::over(mem);
        let mut reader: LogReader<FaultFile> =
            block_on(LogReader::new(&file, position(0, 0, 0), SALT)).unwrap();
        assert_eq!(
            block_on(reader.next_record()).unwrap().unwrap().sequence(),
            1
        );
        assert_eq!(
            block_on(reader.next_record()).unwrap().unwrap().sequence(),
            2
        );
        // Only the first segment header and first chunk should have been read.
        assert_eq!(file.take_reads().len(), 2);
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
    fn extreme_positions_and_sequences_do_not_overflow() {
        let bytes: Vec<u8> = log_file(0, &flush(&[small(1)]));
        assert_eq!(
            try_read_from(&bytes, position(0, u64::MAX, 0)),
            Err(Error::Corrupt)
        );
        let max_block: u64 = u64::MAX / BlockBuf::BLOCK_SIZE as u64;
        let max_segment: LogSegment = LogSegment {
            salt: SALT,
            number: max_block / LogSegment::RECORD_BLOCKS,
            next: BlockId::new(LogSegment::BLOCKS),
        };
        let mut max_bytes: Vec<u8> = max_segment.to_block().as_bytes().to_vec();
        max_bytes.extend_from_slice(&vec![
            0;
            (max_block % LogSegment::RECORD_BLOCKS) as usize
                * BLOCK
        ]);
        max_bytes.extend_from_slice(&flush(&[small(1)]));
        assert_eq!(
            try_read_from(&max_bytes, position(0, max_block, 0)),
            Ok((Vec::default(), blocks(&[0, LogSegment::BLOCKS])))
        );
        assert_eq!(
            try_read_from(&bytes, position(0, 0, u64::MAX)),
            Ok((Vec::default(), blocks(&[0, 256])))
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
