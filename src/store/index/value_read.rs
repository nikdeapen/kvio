use crate::{Buffers, IndexValue};

/// What a read of a key gave, before it reads a value that is in the index's file.
#[derive(Debug)]
pub(crate) enum ValueRead<T> {
    /// Whether the key has a value. The read's buffer has the value, if it has a buffer.
    Done(bool),

    /// What the read needs to read the key's value from the index's file into its buffer.
    Stored(T),
}

impl<T> ValueRead<T> {
    //! Construction

    /// Reads the `value` into the `buffer`, unless it's in the index's file.
    ///
    /// # Note
    /// - Without a buffer, it only gives whether there's a value.
    /// - A value in the file is given to the `stored` function, which makes what its read needs.
    pub(crate) fn new<S>(
        value: Option<IndexValue<S>>,
        buffer: Option<&mut Vec<u8>>,
        stored: impl FnOnce(S) -> T,
    ) -> Self {
        match (value, buffer) {
            (Some(IndexValue::Stored(value)), Some(_)) => Self::Stored(stored(value)),
            (Some(IndexValue::Bytes(bytes)), Some(buffer)) => {
                Self::Done(Buffers::set_bytes(buffer, Some(bytes)))
            }
            (None, Some(buffer)) => Self::Done(Buffers::set_bytes(buffer, None)),
            (value, None) => Self::Done(value.is_some()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read as whether it's done with a value, or the place to read it from.
    type Outcome = Result<bool, u8>;

    /// A value, whether the read has a buffer, what the read gives, and the buffer after it.
    type Case<'a> = (Option<IndexValue<'a, u8>>, bool, Outcome, &'a [u8]);

    #[test]
    fn new() {
        let test_cases: &[Case] = &[
            (None, false, Ok(false), b"old"),
            (None, true, Ok(false), b""),
            (Some(IndexValue::Bytes(b"new")), false, Ok(true), b"old"),
            (Some(IndexValue::Bytes(b"new")), true, Ok(true), b"new"),
            (Some(IndexValue::Stored(7)), false, Ok(true), b"old"),
            (Some(IndexValue::Stored(7)), true, Err(8), b"old"),
        ];
        for (value, has_buffer, expected, expected_buffer) in test_cases {
            let mut buffer: Vec<u8> = b"old".to_vec();
            let buffer_arg: Option<&mut Vec<u8>> = has_buffer.then_some(&mut buffer);
            let read: ValueRead<u8> = ValueRead::new(*value, buffer_arg, |stored| stored + 1);
            let outcome: Outcome = match read {
                ValueRead::Done(exists) => Ok(exists),
                ValueRead::Stored(stored) => Err(stored),
            };
            assert_eq!(outcome, *expected, "value: {value:?}, buffer: {has_buffer}");
            assert_eq!(
                buffer, *expected_buffer,
                "value: {value:?}, buffer: {has_buffer}"
            );
        }
    }
}
