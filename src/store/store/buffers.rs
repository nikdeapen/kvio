/// The buffers that reads fill.
///
/// # Note
/// - Each function writes over what a buffer held, so that its allocations are reused.
pub(crate) struct Buffers;

impl Buffers {
    //! Bytes

    /// Sets the `buffer` to the `bytes`. Without bytes, the buffer is emptied.
    ///
    /// # Note
    /// - It gives whether there were bytes.
    pub(crate) fn set_bytes(buffer: &mut Vec<u8>, bytes: Option<&[u8]>) -> bool {
        buffer.clear();
        if let Some(bytes) = bytes {
            buffer.extend_from_slice(bytes);
        }
        bytes.is_some()
    }
}

impl Buffers {
    //! Lists

    /// Sets the value at the `index` of the `values` to the `value`.
    ///
    /// # Panics
    /// - If the `index` is past the end of the `values`.
    pub(crate) fn set_value(values: &mut Vec<Option<Vec<u8>>>, index: usize, value: Option<&[u8]>) {
        debug_assert!(index <= values.len());

        if index == values.len() {
            values.push(None);
        }
        match (&mut values[index], value) {
            (Some(buffer), Some(value)) => {
                Self::set_bytes(buffer, Some(value));
            }
            (buffer, value) => *buffer = value.map(<[u8]>::to_vec),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes that may be missing.
    type Bytes<'a> = Option<&'a [u8]>;

    #[test]
    fn set_bytes() {
        let test_cases: &[(&[u8], Bytes, &[u8], bool)] = &[
            (b"", None, b"", false),
            (b"old", None, b"", false),
            (b"", Some(b""), b"", true),
            (b"old", Some(b""), b"", true),
            (b"", Some(b"new"), b"new", true),
            (b"old", Some(b"new"), b"new", true),
            (b"older", Some(b"new"), b"new", true),
        ];

        for (old, bytes, expected, expected_found) in test_cases {
            let mut buffer: Vec<u8> = old.to_vec();
            let found: bool = Buffers::set_bytes(&mut buffer, *bytes);
            assert_eq!(buffer, *expected, "old: {old:?}, bytes: {bytes:?}");
            assert_eq!(found, *expected_found, "old: {old:?}, bytes: {bytes:?}");
        }
    }

    #[test]
    fn set_bytes_reuses_allocation() {
        let mut buffer: Vec<u8> = Vec::with_capacity(16);
        buffer.extend_from_slice(b"old");
        let allocation: *const u8 = buffer.as_ptr();
        Buffers::set_bytes(&mut buffer, Some(b"new value"));
        assert_eq!(buffer.as_ptr(), allocation);
        Buffers::set_bytes(&mut buffer, None);
        assert_eq!(buffer.as_ptr(), allocation);
    }

    #[test]
    fn set_value() {
        let test_cases: &[(&[Bytes], usize, Bytes, &[Bytes])] = &[
            (&[], 0, None, &[None]),
            (&[], 0, Some(b"new"), &[Some(b"new")]),
            (&[None], 0, Some(b"new"), &[Some(b"new")]),
            (&[Some(b"old")], 0, None, &[None]),
            (&[Some(b"old")], 0, Some(b"new"), &[Some(b"new")]),
            (&[Some(b"a")], 1, Some(b"new"), &[Some(b"a"), Some(b"new")]),
            (
                &[Some(b"a"), Some(b"old")],
                1,
                Some(b""),
                &[Some(b"a"), Some(b"")],
            ),
        ];

        for (old, index, value, expected) in test_cases {
            let mut values: Vec<Option<Vec<u8>>> =
                old.iter().map(|value| value.map(<[u8]>::to_vec)).collect();
            Buffers::set_value(&mut values, *index, *value);
            let expected: Vec<Option<Vec<u8>>> = expected
                .iter()
                .map(|value| value.map(<[u8]>::to_vec))
                .collect();
            assert_eq!(values, expected, "old: {old:?}, index: {index}");
        }
    }
}
