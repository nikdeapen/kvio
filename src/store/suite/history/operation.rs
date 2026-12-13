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

    /// A get of many `keys`.
    GetMany {
        keys: Vec<Vec<u8>>,
        values: Vec<Option<Vec<u8>>>,
    },

    /// An existence check of the `key`.
    Exists { key: Vec<u8>, exists: bool },

    /// A scan between `start` and `end`.
    Scan {
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        direction: Direction,
        limit: usize,
        entries: Vec<KeyValue>,
    },

    /// A key scan between `start` and `end`.
    ScanKeys {
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        direction: Direction,
        limit: usize,
        keys: Vec<Vec<u8>>,
    },

    /// A range count between `start` and `end`.
    CountRange {
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        count: u64,
    },

    /// A set of the `key`.
    Set { key: Vec<u8>, value: Vec<u8> },

    /// A delete of the `key`.
    Delete { key: Vec<u8> },

    /// A delete of the range between `start` and `end`.
    DeleteRange {
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
    },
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
            Self::GetMany { keys, values } => {
                let slices: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
                model.get_many(&slices) == *values
            }
            Self::Exists { key, exists } => model.exists(key) == *exists,
            Self::Scan {
                start,
                end,
                direction,
                limit,
                entries,
            } => {
                let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
                let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
                model.scan(low, high, *direction, *limit) == *entries
            }
            Self::ScanKeys {
                start,
                end,
                direction,
                limit,
                keys,
            } => {
                let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
                let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
                model.scan_keys(low, high, *direction, *limit) == *keys
            }
            Self::CountRange { start, end, count } => {
                let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
                let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
                model.count_range(low, high) == *count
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
                let low: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
                let high: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
                model.delete_range(low, high);
                true
            }
        }
    }
}
