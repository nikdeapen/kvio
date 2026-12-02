use crate::store::suite::Model;
use crate::{Direction, KeyValue};
use std::ops::Bound;

/// An operation that a transaction did. A read holds what it gave.
#[derive(Clone, Debug)]
pub(crate) enum Operation {
    /// A get of the `key`.
    Get {
        key: Vec<u8>,
        value: Option<Vec<u8>>,
    },

    /// A scan from the `start` key to the `end` key, with both included.
    Scan {
        start: Vec<u8>,
        end: Vec<u8>,
        direction: Direction,
        limit: usize,
        entries: Vec<KeyValue>,
    },

    /// A set of the `key`.
    Set { key: Vec<u8>, value: Vec<u8> },

    /// A delete of the `key`.
    Delete { key: Vec<u8> },

    /// A delete of the range from the `start` key to the `end` key, with both included.
    DeleteRange { start: Vec<u8>, end: Vec<u8> },
}

impl Operation {
    //! Properties

    /// Checks whether the operation is a write.
    pub(crate) fn is_write(&self) -> bool {
        matches!(
            self,
            Self::Set { .. } | Self::Delete { .. } | Self::DeleteRange { .. }
        )
    }
}

impl Operation {
    //! Replay

    /// Does the operation on the `model`.
    ///
    /// # Note
    /// - It gives whether a read gave what the `model` gives. A write always matches.
    pub(crate) fn replay(&self, model: &mut Model) -> bool {
        match self {
            Self::Get { key, value } => model.get(key) == *value,
            Self::Scan {
                start,
                end,
                direction,
                limit,
                entries,
            } => {
                let low: Bound<&[u8]> = Bound::Included(start);
                let high: Bound<&[u8]> = Bound::Included(end);
                model.scan(low, high, *direction, *limit) == *entries
            }
            Self::Set { key, value } => {
                model.set(key, value);
                true
            }
            Self::Delete { key } => {
                model.delete(key);
                true
            }
            Self::DeleteRange { start, end } => {
                model.delete_range(Bound::Included(start), Bound::Included(end));
                true
            }
        }
    }
}
