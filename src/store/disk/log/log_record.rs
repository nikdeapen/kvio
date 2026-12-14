use crate::disk::{BlockBuf, Encoding};
use crate::{Bounds, Error, KeyRange, KeyWrites};
use std::ops::Bound;

/// The record of a commit in a [Log](crate::disk::Log).
///
/// # Note
/// - A record is the length of its body, the checksum of its body, then its body.
/// - The body is the commit's sequence number, the ranges it deletes, then the keys it writes.
/// - A list starts with its length. Numbers and bytes are in the [Encoding].
/// - The checksum is the crc32c of the log's salt, then the body.
/// - A record of another log, or bytes that a value holds, can't pass for a record without the salt.
#[derive(Eq, PartialEq, Debug)]
pub(crate) struct LogRecord {
    sequence: u64,
    ranges: Vec<KeyRange>,
    keys: KeyWrites,
}

impl LogRecord {
    //! Constants

    /// The bytes before a record's body.
    pub(crate) const HEADER_LEN: usize = 12;

    /// The bytes in a flush frame header before its records.
    pub(crate) const FLUSH_HEADER_LEN: usize = 16;

    /// The tag of a bound with no key.
    const UNBOUNDED: u8 = 0;

    /// The tag of a bound that includes its key.
    const INCLUDED: u8 = 1;

    /// The tag of a bound that excludes its key.
    const EXCLUDED: u8 = 2;

    /// The tag of a key that is deleted.
    const DELETED: u8 = 0;

    /// The tag of a key that is set to a value.
    const SET: u8 = 1;

    /// The fewest bytes an encoded range occupies.
    const MIN_RANGE_LEN: usize = 2;

    /// The fewest bytes an encoded key write occupies.
    const MIN_KEY_LEN: usize = 9;
}

impl LogRecord {
    //! Properties

    /// Gets the commit's sequence number.
    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Converts the record to the commit's sequence number, deleted ranges and written keys.
    pub(crate) fn into_parts(self) -> (u64, Vec<KeyRange>, KeyWrites) {
        (self.sequence, self.ranges, self.keys)
    }
}

impl LogRecord {
    //! Salt

    /// Makes a random salt for the records of a new log.
    ///
    /// # Errors
    /// - An I/O error if the system gives no random bytes.
    pub(crate) fn new_salt() -> Result<u64, Error> {
        getrandom::u64().map_err(|error| Error::from(std::io::Error::from(error)))
    }
}

impl LogRecord {
    //! Encode

    /// Appends the record of the commit with the `sequence` number to the `buffer`.
    ///
    /// # Note
    /// - The commit deletes the `ranges`, then writes the `keys`.
    /// - The record is for the log with the `salt`.
    #[cfg(test)]
    pub(crate) fn encode(
        buffer: &mut Vec<u8>,
        salt: u64,
        sequence: u64,
        ranges: &[KeyRange],
        keys: &KeyWrites,
    ) {
        let start: usize = buffer.len();
        buffer.extend_from_slice(&[0; Self::HEADER_LEN]);
        Self::encode_body(buffer, sequence, ranges, keys);
        let body: &[u8] = &buffer[start + Self::HEADER_LEN..];
        let len: u64 = body.len() as u64;
        let checksum: u32 = Self::checksum(salt, body);
        buffer[start..start + 8].copy_from_slice(&len.to_le_bytes());
        buffer[start + 8..start + Self::HEADER_LEN].copy_from_slice(&checksum.to_le_bytes());
    }

    /// Computes the checksum of the `body` of a record of the log with the `salt`.
    fn checksum(salt: u64, body: &[u8]) -> u32 {
        crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), body)
    }

    /// Computes the checksum of a flush frame header for the log with the `salt`.
    fn flush_header_checksum(salt: u64, payload_len: u64, payload_checksum: u32) -> u32 {
        let mut data: [u8; 20] = [0; 20];
        data[..8].copy_from_slice(&salt.to_le_bytes());
        data[8..16].copy_from_slice(&payload_len.to_le_bytes());
        data[16..20].copy_from_slice(&payload_checksum.to_le_bytes());
        crc32c::crc32c(&data)
    }

    /// Appends a block-aligned flush frame holding the encoded `payload` records to the `buffer`.
    ///
    /// # Panics
    /// - If the `payload` is empty.
    pub(crate) fn encode_flush(buffer: &mut Vec<u8>, salt: u64, payload: &[u8]) {
        debug_assert!(!payload.is_empty());

        let payload_len: u64 = payload.len() as u64;
        let payload_checksum: u32 = Self::checksum(salt, payload);
        let header_checksum: u32 = Self::flush_header_checksum(salt, payload_len, payload_checksum);
        let start: usize = buffer.len();
        buffer.extend_from_slice(&header_checksum.to_le_bytes());
        buffer.extend_from_slice(&payload_len.to_le_bytes());
        buffer.extend_from_slice(&payload_checksum.to_le_bytes());
        buffer.extend_from_slice(payload);
        let total: usize = (buffer.len() - start).next_multiple_of(BlockBuf::BLOCK_SIZE);
        buffer.resize(start + total, 0);
    }

    /// Decodes a flush frame header of the log with the `salt`.
    ///
    /// # Note
    /// - Returns the payload byte length and payload checksum if the header is valid.
    pub(crate) fn decode_flush_header(bytes: &[u8], salt: u64) -> Option<(u64, u32)> {
        if bytes.len() < Self::FLUSH_HEADER_LEN {
            return None;
        }
        let header_checksum: u32 = u32::from_le_bytes(bytes[..4].try_into().ok()?);
        let payload_len: u64 = u64::from_le_bytes(bytes[4..12].try_into().ok()?);
        let payload_checksum: u32 = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        if payload_len == 0
            || payload_len
                .checked_add(Self::FLUSH_HEADER_LEN as u64)
                .is_none()
        {
            return None;
        }
        let expected: u32 = Self::flush_header_checksum(salt, payload_len, payload_checksum);
        (header_checksum == expected).then_some((payload_len, payload_checksum))
    }

    /// Decodes all records from a flush `payload` with the `salt` and expected `payload_checksum`.
    ///
    /// # Note
    /// - Returns `Ok(None)` if the payload checksum does not match, indicating a torn or bad flush.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the checksum matches yet the records inside are malformed or out of order.
    pub(crate) fn decode_flush_payload(
        payload: &[u8],
        salt: u64,
        payload_checksum: u32,
    ) -> Result<Option<Vec<Self>>, Error> {
        if Self::checksum(salt, payload) != payload_checksum {
            return Ok(None);
        }
        let mut records: Vec<Self> = Vec::default();
        let mut rest: &[u8] = payload;
        while !rest.is_empty() {
            let len: u64 = Self::record_len(rest).ok_or(Error::Corrupt)?;
            let len: usize = usize::try_from(len).map_err(|_| Error::Corrupt)?;
            if len > rest.len() {
                return Err(Error::Corrupt);
            }
            let (raw, tail): (&[u8], &[u8]) = rest.split_at(len);
            let record: Self = Self::decode(raw, salt).ok_or(Error::Corrupt)?;
            if let Some(prev) = records.last()
                && prev.sequence().checked_add(1) != Some(record.sequence())
            {
                return Err(Error::Corrupt);
            }
            records.push(record);
            rest = tail;
        }
        if records.is_empty() {
            return Err(Error::Corrupt);
        }
        Ok(Some(records))
    }

    /// Gets the length of the body of a record that deletes the `ranges` and writes the `keys`.
    pub(super) fn body_len(ranges: &[KeyRange], keys: &KeyWrites) -> usize {
        let bound = |bound: &Bound<Vec<u8>>| match bound {
            Bound::Unbounded => 1,
            Bound::Included(key) | Bound::Excluded(key) => 1 + 8 + key.len(),
        };
        let ranges: usize = ranges
            .iter()
            .map(|(start, end)| bound(start) + bound(end))
            .sum();
        let key = |(key, value): (&Vec<u8>, &Option<Vec<u8>>)| {
            8 + key.len() + 1 + value.as_ref().map_or(0, |value| 8 + value.len())
        };
        let keys: usize = keys.iter().map(key).sum();
        8 + 8 + ranges + 8 + keys
    }

    /// Appends the body of a record to the `buffer`.
    pub(super) fn encode_body(
        buffer: &mut Vec<u8>,
        sequence: u64,
        ranges: &[KeyRange],
        keys: &KeyWrites,
    ) {
        Encoding::put_number(buffer, sequence);
        Encoding::put_number(buffer, ranges.len() as u64);
        for (start, end) in ranges {
            Self::put_bound(buffer, start);
            Self::put_bound(buffer, end);
        }
        Encoding::put_number(buffer, keys.len() as u64);
        for (key, value) in keys {
            Encoding::put_bytes(buffer, key);
            match value {
                Some(value) => {
                    buffer.push(Self::SET);
                    Encoding::put_bytes(buffer, value);
                }
                None => buffer.push(Self::DELETED),
            }
        }
    }

    /// Appends the `bound` to the `buffer`.
    fn put_bound(buffer: &mut Vec<u8>, bound: &Bound<Vec<u8>>) {
        match bound {
            Bound::Unbounded => buffer.push(Self::UNBOUNDED),
            Bound::Included(key) => {
                buffer.push(Self::INCLUDED);
                Encoding::put_bytes(buffer, key);
            }
            Bound::Excluded(key) => {
                buffer.push(Self::EXCLUDED);
                Encoding::put_bytes(buffer, key);
            }
        }
    }
}

impl LogRecord {
    //! Decode

    /// Gets the length of the record whose header starts the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the `bytes` are too short for a header, or the length overflows.
    pub(crate) fn record_len(mut bytes: &[u8]) -> Option<u64> {
        Encoding::take_number(&mut bytes)?.checked_add(Self::HEADER_LEN as u64)
    }

    /// Decodes the `record` of the log with the `salt`. The record is its header then its body.
    ///
    /// # Note
    /// - It gives `None` if the record is invalid, or there are bytes after it.
    pub(crate) fn decode(mut record: &[u8], salt: u64) -> Option<Self> {
        let len: u64 = Encoding::take_number(&mut record)?;
        let (checksum, body): (&[u8; 4], &[u8]) = record.split_first_chunk()?;
        let valid: bool =
            body.len() as u64 == len && Self::checksum(salt, body) == u32::from_le_bytes(*checksum);
        if valid { Self::decode_body(body) } else { None }
    }

    /// Decodes the `body` of a record.
    fn decode_body(mut body: &[u8]) -> Option<Self> {
        let sequence: u64 = Encoding::take_number(&mut body)?;
        let ranges: Vec<KeyRange> =
            Self::take_list(&mut body, Self::MIN_RANGE_LEN, Self::take_range)?;
        let keys: KeyWrites = Self::take_list(&mut body, Self::MIN_KEY_LEN, Self::take_key)?;
        body.is_empty().then_some(Self {
            sequence,
            ranges,
            keys,
        })
    }

    /// Takes a list from the front of the `bytes`, with each item taken by the `take`.
    fn take_list<T, C: FromIterator<T>>(
        bytes: &mut &[u8],
        min_item_len: usize,
        take: fn(&mut &[u8]) -> Option<T>,
    ) -> Option<C> {
        let len: u64 = Encoding::take_number(bytes)?;
        if len > (bytes.len() / min_item_len) as u64 {
            return None;
        }
        (0..len).map(|_| take(bytes)).collect()
    }

    /// Takes a non-empty range from the front of the `bytes`.
    fn take_range(bytes: &mut &[u8]) -> Option<KeyRange> {
        let start: Bound<Vec<u8>> = Self::take_bound(bytes)?;
        let end: Bound<Vec<u8>> = Self::take_bound(bytes)?;
        let empty: bool = Bounds::is_empty(
            start.as_ref().map(Vec::as_slice),
            end.as_ref().map(Vec::as_slice),
        );
        (!empty).then_some((start, end))
    }

    /// Takes a key and its value from the front of the `bytes`.
    fn take_key(bytes: &mut &[u8]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        let key: Vec<u8> = Encoding::take_bytes(bytes)?;
        match Encoding::take_tag(bytes)? {
            Self::DELETED => Some((key, None)),
            Self::SET => Some((key, Some(Encoding::take_bytes(bytes)?))),
            _ => None,
        }
    }

    /// Takes a bound from the front of the `bytes`.
    fn take_bound(bytes: &mut &[u8]) -> Option<Bound<Vec<u8>>> {
        match Encoding::take_tag(bytes)? {
            Self::UNBOUNDED => Some(Bound::Unbounded),
            Self::INCLUDED => Some(Bound::Included(Encoding::take_bytes(bytes)?)),
            Self::EXCLUDED => Some(Bound::Excluded(Encoding::take_bytes(bytes)?)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The salt of the log of the records.
    const SALT: u64 = 0x5A17;

    /// Makes the bytes of the `number`.
    fn number(number: u64) -> Vec<u8> {
        number.to_le_bytes().to_vec()
    }

    /// Makes the bytes of a record with the `body`.
    fn record(body: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = body.concat();
        let len: Vec<u8> = number(body.len() as u64);
        let salted: Vec<u8> = [SALT.to_le_bytes().as_slice(), &body].concat();
        let checksum: Vec<u8> = crc32c::crc32c(&salted).to_le_bytes().to_vec();
        [len, checksum, body].concat()
    }

    #[test]
    fn encode_keys() {
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(b"a".to_vec(), Some(b"bc".to_vec()));
        keys.insert(b"d".to_vec(), None);
        let mut buffer: Vec<u8> = Vec::default();
        LogRecord::encode(&mut buffer, SALT, 7, &[], &keys);
        let expected: Vec<u8> = record(&[
            number(7),
            number(0),
            number(2),
            [number(1), b"a".to_vec(), vec![1], number(2), b"bc".to_vec()].concat(),
            [number(1), b"d".to_vec(), vec![0]].concat(),
        ]);
        assert_eq!(buffer, expected);
    }

    #[test]
    fn encode_ranges() {
        let ranges: [KeyRange; 2] = [
            (
                Bound::Included(b"a".to_vec()),
                Bound::Excluded(b"b".to_vec()),
            ),
            (Bound::Unbounded, Bound::Unbounded),
        ];
        let mut buffer: Vec<u8> = Vec::default();
        LogRecord::encode(&mut buffer, SALT, 1, &ranges, &KeyWrites::default());
        let expected: Vec<u8> = record(&[
            number(1),
            number(2),
            [
                vec![1],
                number(1),
                b"a".to_vec(),
                vec![2],
                number(1),
                b"b".to_vec(),
            ]
            .concat(),
            vec![0, 0],
            number(0),
        ]);
        assert_eq!(buffer, expected);
    }

    /// Makes the written keys of a commit that sets the `key`, and deletes the `deleted`.
    fn keys(key: &[u8], value: &[u8], deleted: &[u8]) -> KeyWrites {
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(key.to_vec(), Some(value.to_vec()));
        keys.insert(deleted.to_vec(), None);
        keys
    }

    /// Encodes the record of the commit with the `sequence` number.
    fn encode(sequence: u64, ranges: &[KeyRange], keys: &KeyWrites) -> Vec<u8> {
        let mut buffer: Vec<u8> = Vec::default();
        LogRecord::encode(&mut buffer, SALT, sequence, ranges, keys);
        buffer
    }

    #[test]
    fn decode_encoded() {
        let ranges: Vec<KeyRange> = vec![
            (
                Bound::Excluded(b"a".to_vec()),
                Bound::Included(b"b".to_vec()),
            ),
            (Bound::Excluded(Vec::default()), Bound::Unbounded),
        ];
        let test_cases: &[(u64, Vec<KeyRange>, KeyWrites)] = &[
            (1, Vec::default(), KeyWrites::default()),
            (2, Vec::default(), keys(b"k", b"v", b"d")),
            (3, ranges.clone(), KeyWrites::default()),
            (u64::MAX, ranges, keys(b"", &[9; 5000], b"\0")),
        ];
        for (sequence, ranges, keys) in test_cases {
            let record: Vec<u8> = encode(*sequence, ranges, keys);
            let decoded: LogRecord = LogRecord::decode(&record, SALT).unwrap();
            assert_eq!(decoded.sequence(), *sequence);
            let parts: (u64, Vec<KeyRange>, KeyWrites) = (*sequence, ranges.clone(), keys.clone());
            assert_eq!(decoded.into_parts(), parts, "sequence: {sequence}");
            let len: Option<u64> = LogRecord::record_len(&record);
            assert_eq!(len, Some(record.len() as u64), "sequence: {sequence}");
        }
    }

    #[test]
    fn decode_invalid() {
        let valid: Vec<u8> = encode(1, &[], &keys(b"k", b"v", b"d"));
        let changed = |at: usize, byte: u8| -> Vec<u8> {
            let mut record: Vec<u8> = valid.clone();
            record[at] = byte;
            record
        };
        let test_cases: &[(&str, Vec<u8>)] = &[
            ("empty", Vec::default()),
            ("header only", valid[..LogRecord::HEADER_LEN].to_vec()),
            ("cut short", valid[..valid.len() - 1].to_vec()),
            ("bytes after", [valid.clone(), vec![0]].concat()),
            ("length", changed(0, valid[0] + 1)),
            ("checksum", changed(8, valid[8] ^ 1)),
            ("body", changed(valid.len() - 1, b'x')),
            ("no body", record(&[])),
            ("no keys", record(&[number(1), number(0)])),
            ("too many keys", record(&[number(1), number(0), number(1)])),
            (
                "bound tag",
                record(&[number(1), number(1), vec![3, 0], number(0)]),
            ),
            (
                "value tag",
                record(&[number(1), number(0), number(1), number(0), vec![2]]),
            ),
            (
                "long bytes",
                record(&[number(1), number(0), number(1), number(9), vec![1]]),
            ),
            (
                "body after",
                record(&[number(1), number(0), number(0), vec![0]]),
            ),
            (
                "huge range count",
                record(&[number(1), number(u64::MAX), number(0)]),
            ),
            (
                "huge key count",
                record(&[number(1), number(0), number(u64::MAX)]),
            ),
            (
                "inverted range",
                encode(
                    1,
                    &[(
                        Bound::Included(b"b".to_vec()),
                        Bound::Included(b"a".to_vec()),
                    )],
                    &KeyWrites::default(),
                ),
            ),
            (
                "empty excluded range",
                encode(
                    1,
                    &[(
                        Bound::Excluded(b"a".to_vec()),
                        Bound::Excluded(b"a".to_vec()),
                    )],
                    &KeyWrites::default(),
                ),
            ),
            (
                "empty unbounded range",
                encode(
                    1,
                    &[(Bound::Unbounded, Bound::Excluded(Vec::default()))],
                    &KeyWrites::default(),
                ),
            ),
        ];
        for (name, record) in test_cases {
            assert_eq!(LogRecord::decode(record, SALT), None, "case: {name}");
        }
    }

    #[test]
    fn decode_with_another_salt() {
        let record: Vec<u8> = encode(1, &[], &keys(b"k", b"v", b"d"));
        assert!(LogRecord::decode(&record, SALT).is_some());
        assert_eq!(LogRecord::decode(&record, SALT + 1), None);
        assert_eq!(LogRecord::decode(&record, 0), None);
    }

    #[test]
    fn record_len() {
        let test_cases: &[(&[u8], Option<u64>)] = &[
            (&[], None),
            (&[1, 0, 0, 0, 0, 0, 0], None),
            (&[1, 0, 0, 0, 0, 0, 0, 0], Some(13)),
            (&[0xff; 8], None),
            (
                &[0xf3, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
                Some(u64::MAX),
            ),
        ];
        for (bytes, expected) in test_cases {
            assert_eq!(LogRecord::record_len(bytes), *expected, "bytes: {bytes:?}");
        }
    }

    #[test]
    fn decode_flush_payload_rejects_sequence_overflow() {
        let mut payload: Vec<u8> = Vec::default();
        LogRecord::encode(&mut payload, SALT, u64::MAX, &[], &KeyWrites::default());
        LogRecord::encode(&mut payload, SALT, 0, &[], &KeyWrites::default());
        let checksum: u32 = LogRecord::checksum(SALT, &payload);
        assert_eq!(
            LogRecord::decode_flush_payload(&payload, SALT, checksum),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn encode_appends() {
        let mut buffer: Vec<u8> = b"old".to_vec();
        LogRecord::encode(&mut buffer, SALT, 1, &[], &KeyWrites::default());
        let expected: Vec<u8> = record(&[number(1), number(0), number(0)]);
        assert_eq!(&buffer[..3], b"old");
        assert_eq!(&buffer[3..], expected);
    }
}
