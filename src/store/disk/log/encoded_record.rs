use crate::disk::LogRecord;
use crate::{KeyRange, KeyWrites};

/// The record of a commit in a [Log](crate::disk::Log), encoded before its sequence number is known.
///
/// # Note
/// - A commit encodes it before it takes the index's lock, so the lock is held for less.
/// - The sequence number is set under the lock. The checksum is then made from the one of the rest.
/// - The crc32c is a polynomial over GF(2), so the checksum of the start is shifted past the rest.
/// - The shift is a product with the `x^(8 * rest)` mod the polynomial, which is made beforehand.
#[derive(Debug)]
pub(crate) struct EncodedRecord {
    /// The record, with no length, checksum or sequence number yet.
    bytes: Vec<u8>,

    /// The crc32c of the body after the sequence number.
    rest_checksum: u32,

    /// The `x^(8 * rest)` mod the polynomial, which shifts a checksum past the rest.
    rest_shift: u32,
}

impl EncodedRecord {
    //! Constants

    /// The bytes of the sequence number at the start of the body.
    const SEQUENCE_LEN: usize = 8;

    /// The crc32c polynomial, with its bits reflected.
    const POLYNOMIAL: u32 = 0x82F6_3B78;

    /// The `x^(2^k)` mod the polynomial for each `k`.
    const POWERS: [u32; 64] = Self::powers();
}

impl EncodedRecord {
    //! Construction

    /// Encodes the record of a commit that deletes the `ranges`, then writes the `keys`.
    pub(crate) fn new(ranges: &[KeyRange], keys: &KeyWrites) -> Self {
        let len: usize = LogRecord::HEADER_LEN + LogRecord::body_len(ranges, keys);
        let mut bytes: Vec<u8> = Vec::with_capacity(len);
        bytes.resize(LogRecord::HEADER_LEN, 0);
        LogRecord::encode_body(&mut bytes, 0, ranges, keys);
        debug_assert_eq!(bytes.len(), len);
        let rest: &[u8] = &bytes[LogRecord::HEADER_LEN + Self::SEQUENCE_LEN..];
        let rest_checksum: u32 = crc32c::crc32c(rest);
        let rest_shift: u32 = Self::shift(rest.len());
        Self {
            bytes,
            rest_checksum,
            rest_shift,
        }
    }
}

impl EncodedRecord {
    //! Conversions

    /// Gets the record as the commit with the `sequence` number, for the log with the `salt`.
    pub(crate) fn into_bytes(mut self, salt: u64, sequence: u64) -> Vec<u8> {
        let header: usize = LogRecord::HEADER_LEN;
        let sequence: [u8; Self::SEQUENCE_LEN] = sequence.to_le_bytes();
        self.bytes[header..header + Self::SEQUENCE_LEN].copy_from_slice(&sequence);
        let first: u32 = crc32c::crc32c_append(crc32c::crc32c(&salt.to_le_bytes()), &sequence);
        let checksum: u32 = Self::multiply(self.rest_shift, first) ^ self.rest_checksum;
        let len: u64 = (self.bytes.len() - header) as u64;
        self.bytes[..8].copy_from_slice(&len.to_le_bytes());
        self.bytes[8..header].copy_from_slice(&checksum.to_le_bytes());
        self.bytes
    }
}

impl EncodedRecord {
    //! Polynomials

    /// Gets the `x^(2^k)` mod the polynomial for each `k`.
    const fn powers() -> [u32; 64] {
        let mut powers: [u32; 64] = [0; 64];
        let mut power: u32 = 1 << 30;
        let mut k: usize = 0;
        while k < powers.len() {
            powers[k] = power;
            power = Self::multiply(power, power);
            k += 1;
        }
        powers
    }

    /// Gets the `x^(8 * len)` mod the polynomial, which shifts a checksum past `len` bytes.
    ///
    /// # Note
    /// - A short shift is the checksum of zeros, which the hardware makes faster than products.
    fn shift(len: usize) -> u32 {
        const ZEROS: [u8; 1024] = [0; 1024];
        match ZEROS.get(..len) {
            Some(zeros) => !crc32c::crc32c_append(!(1 << 31), zeros),
            None => Self::x_to_the(8 * len as u64),
        }
    }

    /// Gets the `x^n` mod the polynomial.
    fn x_to_the(mut n: u64) -> u32 {
        let mut product: u32 = 1 << 31;
        let mut k: usize = 0;
        while n != 0 {
            if n & 1 == 1 {
                product = Self::multiply(Self::POWERS[k], product);
            }
            n >>= 1;
            k += 1;
        }
        product
    }

    /// Multiplies the `a` and the `b` mod the polynomial.
    const fn multiply(a: u32, mut b: u32) -> u32 {
        let mut product: u32 = 0;
        let mut bit: u32 = 1 << 31;
        while bit != 0 && a & (bit | (bit - 1)) != 0 {
            if a & bit != 0 {
                product ^= b;
            }
            b = match b & 1 {
                1 => (b >> 1) ^ Self::POLYNOMIAL,
                _ => b >> 1,
            };
            bit >>= 1;
        }
        product
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Bound;

    #[test]
    fn into_bytes_is_the_encoded_record() {
        let ranges: Vec<KeyRange> = vec![(Bound::Included(b"a".to_vec()), Bound::Unbounded)];
        let keys: KeyWrites = [
            (b"key".to_vec(), Some(vec![7; 5000])),
            (b"gone".to_vec(), None),
        ]
        .into_iter()
        .collect();
        let test_cases: [(&[KeyRange], &KeyWrites, u64); 3] = [
            (&[], &KeyWrites::default(), 1),
            (&ranges, &KeyWrites::default(), 9),
            (&ranges, &keys, u64::MAX),
        ];
        for (ranges, keys, sequence) in test_cases {
            let mut expected: Vec<u8> = Vec::default();
            LogRecord::encode(&mut expected, 0x5a17, sequence, ranges, keys);
            let bytes: Vec<u8> = EncodedRecord::new(ranges, keys).into_bytes(0x5a17, sequence);
            assert_eq!(bytes, expected, "sequence: {sequence}");
        }
    }

    #[test]
    fn a_shifted_checksum_is_the_combined_one() {
        let test_cases: [(&[u8], &[u8]); 6] = [
            (b"start", b""),
            (b"", b"rest"),
            (b"start", b"rest"),
            (&[9; 100], &[4; 1024]),
            (&[9; 100], &[4; 1025]),
            (&[9; 100], &[4; 70_000]),
        ];
        for (start, rest) in test_cases {
            let shift: u32 = EncodedRecord::shift(rest.len());
            let shifted: u32 = EncodedRecord::multiply(shift, crc32c::crc32c(start));
            let checksum: u32 = shifted ^ crc32c::crc32c(rest);
            let expected: u32 = crc32c::crc32c_append(crc32c::crc32c(start), rest);
            assert_eq!(
                checksum,
                expected,
                "start: {}, rest: {}",
                start.len(),
                rest.len()
            );
        }
    }
}
