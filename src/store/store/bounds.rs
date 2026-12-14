use std::ops::Bound;

/// Computes the exclusive upper bound key for keys starting with `prefix`.
///
/// # Note
/// - Returns `None` when `prefix` is empty or consists only of `0xff` bytes.
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let pos: usize = prefix.iter().rposition(|byte| *byte < u8::MAX)?;
    let mut end: Vec<u8> = prefix[..=pos].to_vec();
    end[pos] += 1;
    Some(end)
}

/// Returns the inclusive start and exclusive end bounds covering all keys with `prefix`.
///
/// # Note
/// - Handles empty prefixes and trailing `0xff` bytes without overflow.
pub fn prefix_bounds(prefix: &[u8]) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let start: Bound<Vec<u8>> = if prefix.is_empty() {
        Bound::Unbounded
    } else {
        Bound::Included(prefix.to_vec())
    };
    let end: Bound<Vec<u8>> = prefix_end(prefix).map_or(Bound::Unbounded, Bound::Excluded);
    (start, end)
}

/// The checks on the bounds of a range of keys.
pub(crate) struct Bounds;

impl Bounds {
    //! Checks

    /// Checks whether no key can be between the `start` and the `end`.
    pub(crate) fn is_empty(start: Bound<&[u8]>, end: Bound<&[u8]>) -> bool {
        match (start, end) {
            (Bound::Included(start), Bound::Included(end)) => start > end,
            (Bound::Included(start), Bound::Excluded(end))
            | (Bound::Excluded(start), Bound::Included(end))
            | (Bound::Excluded(start), Bound::Excluded(end)) => start >= end,
            (Bound::Unbounded, Bound::Excluded(end)) => end.is_empty(),
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds of a range, and whether the range is empty.
    type Check<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>, bool);

    #[test]
    fn is_empty() {
        let (low, high): (&[u8], &[u8]) = (b"a", b"b");
        let included = Bound::Included;
        let excluded = Bound::Excluded;
        let checks: [Check; 12] = [
            (included(low), included(low), false),
            (included(low), included(high), false),
            (included(high), included(low), true),
            (included(low), excluded(low), true),
            (included(low), excluded(high), false),
            (excluded(low), included(low), true),
            (excluded(low), included(high), false),
            (excluded(low), excluded(low), true),
            (excluded(low), excluded(high), false),
            (excluded(high), excluded(low), true),
            (Bound::Unbounded, included(low), false),
            (excluded(high), Bound::Unbounded, false),
        ];
        for (start, end, empty) in checks {
            assert_eq!(Bounds::is_empty(start, end), empty, "{start:?} to {end:?}");
        }
        assert!(!Bounds::is_empty(Bound::Unbounded, Bound::Unbounded));
        assert!(Bounds::is_empty(Bound::Unbounded, excluded(b"")));
        assert!(!Bounds::is_empty(Bound::Unbounded, included(b"")));
    }

    #[test]
    fn prefix_bounds_cases() {
        assert_eq!(prefix_end(b""), None);
        assert_eq!(prefix_end(&[0xff]), None);
        assert_eq!(prefix_end(&[0xff, 0xff]), None);
        assert_eq!(prefix_end(b"a"), Some(b"b".to_vec()));
        assert_eq!(prefix_end(b"log/"), Some(b"log0".to_vec()));
        assert_eq!(prefix_end(&[0x01, 0xff]), Some(vec![0x02]));
        assert_eq!(
            prefix_end(&[0x01, 0x02, 0xff, 0xff]),
            Some(vec![0x01, 0x03])
        );

        assert_eq!(prefix_bounds(b""), (Bound::Unbounded, Bound::Unbounded));
        assert_eq!(
            prefix_bounds(&[0xff, 0xff]),
            (Bound::Included(vec![0xff, 0xff]), Bound::Unbounded)
        );
        assert_eq!(
            prefix_bounds(b"user/"),
            (
                Bound::Included(b"user/".to_vec()),
                Bound::Excluded(b"user0".to_vec())
            )
        );
    }
}
