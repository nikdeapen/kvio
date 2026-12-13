use std::ops::Bound;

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
}
