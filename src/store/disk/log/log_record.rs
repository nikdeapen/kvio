use crate::memory::{KeyRange, KeyWrites};
use std::ops::Bound;

/// The record of a commit in a [Log](crate::disk::Log).
///
/// # Note
/// - A record is the length of its body, the crc32c of its body, then its body.
/// - The body is the commit's sequence number, the ranges it deletes, then the keys it writes.
/// - A list starts with its length, and so do bytes. Numbers are little-endian.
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
    //! Encode

    /// Appends the record of the commit with the `sequence` number to the `buffer`.
    ///
    /// # Note
    /// - The commit deletes the `ranges`, then writes the `keys`.
    pub(crate) fn encode(
        buffer: &mut Vec<u8>,
        sequence: u64,
        ranges: &[KeyRange],
        keys: &KeyWrites,
    ) {
        let start: usize = buffer.len();
        buffer.extend_from_slice(&[0; Self::HEADER_LEN]);
        Self::encode_body(buffer, sequence, ranges, keys);
        let body: &[u8] = &buffer[start + Self::HEADER_LEN..];
        let len: u64 = body.len() as u64;
        let checksum: u32 = crc32c::crc32c(body);
        buffer[start..start + 8].copy_from_slice(&len.to_le_bytes());
        buffer[start + 8..start + Self::HEADER_LEN].copy_from_slice(&checksum.to_le_bytes());
    }

    /// Appends the body of a record to the `buffer`.
    fn encode_body(buffer: &mut Vec<u8>, sequence: u64, ranges: &[KeyRange], keys: &KeyWrites) {
        Self::put_number(buffer, sequence);
        Self::put_number(buffer, ranges.len() as u64);
        for (start, end) in ranges {
            Self::put_bound(buffer, start);
            Self::put_bound(buffer, end);
        }
        Self::put_number(buffer, keys.len() as u64);
        for (key, value) in keys {
            Self::put_bytes(buffer, key);
            match value {
                Some(value) => {
                    buffer.push(Self::SET);
                    Self::put_bytes(buffer, value);
                }
                None => buffer.push(Self::DELETED),
            }
        }
    }

    /// Appends the `number` to the `buffer`.
    fn put_number(buffer: &mut Vec<u8>, number: u64) {
        buffer.extend_from_slice(&number.to_le_bytes());
    }

    /// Appends the `bytes` to the `buffer`, after their length.
    fn put_bytes(buffer: &mut Vec<u8>, bytes: &[u8]) {
        Self::put_number(buffer, bytes.len() as u64);
        buffer.extend_from_slice(bytes);
    }

    /// Appends the `bound` to the `buffer`.
    fn put_bound(buffer: &mut Vec<u8>, bound: &Bound<Vec<u8>>) {
        match bound {
            Bound::Unbounded => buffer.push(Self::UNBOUNDED),
            Bound::Included(key) => {
                buffer.push(Self::INCLUDED);
                Self::put_bytes(buffer, key);
            }
            Bound::Excluded(key) => {
                buffer.push(Self::EXCLUDED);
                Self::put_bytes(buffer, key);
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
        Self::take_number(&mut bytes)?.checked_add(Self::HEADER_LEN as u64)
    }

    /// Decodes the `record`, which is its header then its body.
    ///
    /// # Note
    /// - It gives `None` if the record is invalid, or there are bytes after it.
    pub(crate) fn decode(mut record: &[u8]) -> Option<Self> {
        let len: u64 = Self::take_number(&mut record)?;
        let (checksum, body): (&[u8; 4], &[u8]) = record.split_first_chunk()?;
        let valid: bool =
            body.len() as u64 == len && crc32c::crc32c(body) == u32::from_le_bytes(*checksum);
        if valid { Self::decode_body(body) } else { None }
    }

    /// Decodes the `body` of a record.
    fn decode_body(mut body: &[u8]) -> Option<Self> {
        let sequence: u64 = Self::take_number(&mut body)?;
        let ranges: Vec<KeyRange> = Self::take_list(&mut body, Self::take_range)?;
        let keys: KeyWrites = Self::take_list(&mut body, Self::take_key)?;
        body.is_empty().then_some(Self {
            sequence,
            ranges,
            keys,
        })
    }

    /// Takes a list from the front of the `bytes`, with each item taken by the `take`.
    fn take_list<T, C: FromIterator<T>>(
        bytes: &mut &[u8],
        take: fn(&mut &[u8]) -> Option<T>,
    ) -> Option<C> {
        let len: u64 = Self::take_number(bytes)?;
        (0..len).map(|_| take(bytes)).collect()
    }

    /// Takes a range from the front of the `bytes`.
    fn take_range(bytes: &mut &[u8]) -> Option<KeyRange> {
        Some((Self::take_bound(bytes)?, Self::take_bound(bytes)?))
    }

    /// Takes a key and its value from the front of the `bytes`.
    fn take_key(bytes: &mut &[u8]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        let key: Vec<u8> = Self::take_bytes(bytes)?;
        match Self::take_tag(bytes)? {
            Self::DELETED => Some((key, None)),
            Self::SET => Some((key, Some(Self::take_bytes(bytes)?))),
            _ => None,
        }
    }

    /// Takes a bound from the front of the `bytes`.
    fn take_bound(bytes: &mut &[u8]) -> Option<Bound<Vec<u8>>> {
        match Self::take_tag(bytes)? {
            Self::UNBOUNDED => Some(Bound::Unbounded),
            Self::INCLUDED => Some(Bound::Included(Self::take_bytes(bytes)?)),
            Self::EXCLUDED => Some(Bound::Excluded(Self::take_bytes(bytes)?)),
            _ => None,
        }
    }

    /// Takes bytes from the front of the `bytes`, after their length.
    fn take_bytes(bytes: &mut &[u8]) -> Option<Vec<u8>> {
        let len: usize = usize::try_from(Self::take_number(bytes)?).ok()?;
        let (taken, rest): (&[u8], &[u8]) = bytes.split_at_checked(len)?;
        *bytes = rest;
        Some(taken.to_vec())
    }

    /// Takes a number from the front of the `bytes`.
    fn take_number(bytes: &mut &[u8]) -> Option<u64> {
        let (number, rest): (&[u8; 8], &[u8]) = bytes.split_first_chunk()?;
        *bytes = rest;
        Some(u64::from_le_bytes(*number))
    }

    /// Takes a tag from the front of the `bytes`.
    fn take_tag(bytes: &mut &[u8]) -> Option<u8> {
        let (tag, rest): (&u8, &[u8]) = bytes.split_first()?;
        *bytes = rest;
        Some(*tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes the bytes of the `number`.
    fn number(number: u64) -> Vec<u8> {
        number.to_le_bytes().to_vec()
    }

    /// Makes the bytes of a record with the `body`.
    fn record(body: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = body.concat();
        let len: Vec<u8> = number(body.len() as u64);
        let checksum: Vec<u8> = crc32c::crc32c(&body).to_le_bytes().to_vec();
        [len, checksum, body].concat()
    }

    #[test]
    fn encode_keys() {
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(b"a".to_vec(), Some(b"bc".to_vec()));
        keys.insert(b"d".to_vec(), None);
        let mut buffer: Vec<u8> = Vec::default();
        LogRecord::encode(&mut buffer, 7, &[], &keys);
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
        LogRecord::encode(&mut buffer, 1, &ranges, &KeyWrites::default());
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
        LogRecord::encode(&mut buffer, sequence, ranges, keys);
        buffer
    }

    #[test]
    fn decode_encoded() {
        let ranges: Vec<KeyRange> = vec![
            (
                Bound::Excluded(b"a".to_vec()),
                Bound::Included(b"b".to_vec()),
            ),
            (Bound::Unbounded, Bound::Excluded(Vec::default())),
        ];
        let test_cases: &[(u64, Vec<KeyRange>, KeyWrites)] = &[
            (1, Vec::default(), KeyWrites::default()),
            (2, Vec::default(), keys(b"k", b"v", b"d")),
            (3, ranges.clone(), KeyWrites::default()),
            (u64::MAX, ranges, keys(b"", &[9; 5000], b"\0")),
        ];
        for (sequence, ranges, keys) in test_cases {
            let record: Vec<u8> = encode(*sequence, ranges, keys);
            let decoded: LogRecord = LogRecord::decode(&record).unwrap();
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
        ];
        for (name, record) in test_cases {
            assert_eq!(LogRecord::decode(record), None, "case: {name}");
        }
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
    fn encode_appends() {
        let mut buffer: Vec<u8> = b"old".to_vec();
        LogRecord::encode(&mut buffer, 1, &[], &KeyWrites::default());
        let expected: Vec<u8> = record(&[number(1), number(0), number(0)]);
        assert_eq!(&buffer[..3], b"old");
        assert_eq!(&buffer[3..], expected);
    }
}
