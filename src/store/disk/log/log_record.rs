use crate::memory::{KeyRange, KeyWrites};
use std::ops::Bound;

/// The bytes of a commit's record in a [Log](crate::disk::Log).
///
/// # Note
/// - A record is the length of its body, the crc32c of its body, then its body.
/// - The body is the commit's sequence number, the ranges it deletes, then the keys it writes.
/// - A list starts with its length, and so do bytes. Numbers are little-endian.
pub(crate) struct LogRecord;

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

    #[test]
    fn encode_appends() {
        let mut buffer: Vec<u8> = b"old".to_vec();
        LogRecord::encode(&mut buffer, 1, &[], &KeyWrites::default());
        let expected: Vec<u8> = record(&[number(1), number(0), number(0)]);
        assert_eq!(&buffer[..3], b"old");
        assert_eq!(&buffer[3..], expected);
    }
}
