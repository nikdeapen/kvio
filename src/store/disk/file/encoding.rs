/// The encoding of numbers and bytes in a store's file.
///
/// # Note
/// - A number is 8 bytes, little-endian. Bytes start with their length as a number.
/// - A take gives `None` if the bytes end too soon.
pub(crate) struct Encoding;

impl Encoding {
    //! Put

    /// Appends the `number` to the `buffer`.
    pub(crate) fn put_number(buffer: &mut Vec<u8>, number: u64) {
        buffer.extend_from_slice(&number.to_le_bytes());
    }

    /// Appends the `bytes` to the `buffer`, after their length.
    pub(crate) fn put_bytes(buffer: &mut Vec<u8>, bytes: &[u8]) {
        Self::put_number(buffer, bytes.len() as u64);
        buffer.extend_from_slice(bytes);
    }
}

impl Encoding {
    //! Take

    /// Takes a number from the front of the `bytes`.
    pub(crate) fn take_number(bytes: &mut &[u8]) -> Option<u64> {
        let (number, rest): (&[u8; 8], &[u8]) = bytes.split_first_chunk()?;
        *bytes = rest;
        Some(u64::from_le_bytes(*number))
    }

    /// Takes bytes from the front of the `bytes`, after their length.
    pub(crate) fn take_bytes(bytes: &mut &[u8]) -> Option<Vec<u8>> {
        Self::take_slice(bytes).map(<[u8]>::to_vec)
    }

    /// Takes bytes from the front of the `bytes`, after their length, without a copy.
    pub(crate) fn take_slice<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
        let len: usize = usize::try_from(Self::take_number(bytes)?).ok()?;
        let (taken, rest): (&[u8], &[u8]) = bytes.split_at_checked(len)?;
        *bytes = rest;
        Some(taken)
    }

    /// Takes a tag from the front of the `bytes`.
    pub(crate) fn take_tag(bytes: &mut &[u8]) -> Option<u8> {
        let (tag, rest): (&u8, &[u8]) = bytes.split_first()?;
        *bytes = rest;
        Some(*tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_then_take() {
        let mut buffer: Vec<u8> = Vec::default();
        Encoding::put_number(&mut buffer, 7);
        Encoding::put_bytes(&mut buffer, b"abc");
        buffer.push(2);
        assert_eq!(buffer.len(), 8 + 8 + 3 + 1);
        let mut rest: &[u8] = &buffer;
        assert_eq!(Encoding::take_number(&mut rest), Some(7));
        assert_eq!(Encoding::take_bytes(&mut rest), Some(b"abc".to_vec()));
        assert_eq!(Encoding::take_tag(&mut rest), Some(2));
        assert!(rest.is_empty());
    }

    #[test]
    fn take_too_soon() {
        let test_cases: &[(&str, &[u8])] = &[
            ("empty", &[]),
            ("short number", &[1, 0, 0, 0, 0, 0, 0]),
            ("short bytes", &[2, 0, 0, 0, 0, 0, 0, 0, 1]),
            ("huge bytes", &[0xff; 9]),
        ];
        for (name, bytes) in test_cases {
            let mut rest: &[u8] = bytes;
            let taken: Option<Vec<u8>> = Encoding::take_bytes(&mut rest);
            assert_eq!(taken, None, "case: {name}");
        }
        assert_eq!(Encoding::take_tag(&mut [].as_slice()), None);
    }
}
