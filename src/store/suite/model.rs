use crate::{Direction, KeyValue};
use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds};

/// A plain map with the operations of a store, to check a store against.
#[derive(Clone, Debug, Default)]
pub(crate) struct Model {
    values: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Model {
    //! Reads

    /// Gets the value of the `key`.
    pub(crate) fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.values.get(key).cloned()
    }

    /// Gets the value of each of the `keys`.
    pub(crate) fn get_many(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        keys.iter().map(|key| self.get(key)).collect()
    }

    /// Checks whether the `key` exists.
    pub(crate) fn exists(&self, key: &[u8]) -> bool {
        self.values.contains_key(key)
    }

    /// Gets the entries between the `start` and the `end`, in the `direction`, up to the `limit`.
    pub(crate) fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
    ) -> Vec<KeyValue> {
        let entries = self
            .values
            .iter()
            .filter(|(key, _)| RangeBounds::<[u8]>::contains(&(start, end), key.as_slice()))
            .map(|(key, value)| (key.clone(), value.clone()));
        match direction {
            Direction::Forward => entries.take(limit).collect(),
            Direction::Reverse => entries.rev().take(limit).collect(),
        }
    }

    /// Gets the keys between the `start` and the `end`, in the `direction`, up to the `limit`.
    pub(crate) fn scan_keys(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
    ) -> Vec<Vec<u8>> {
        let entries: Vec<KeyValue> = self.scan(start, end, direction, limit);
        entries.into_iter().map(|(key, _)| key).collect()
    }

    /// Counts the keys between the `start` and the `end`.
    pub(crate) fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> u64 {
        self.values
            .keys()
            .filter(|key| RangeBounds::<[u8]>::contains(&(start, end), key.as_slice()))
            .count() as u64
    }
}

impl Model {
    //! Writes

    /// Sets the `value` of the `key`.
    pub(crate) fn set(&mut self, key: &[u8], value: &[u8]) {
        self.values.insert(key.to_vec(), value.to_vec());
    }

    /// Deletes the `key`.
    pub(crate) fn delete(&mut self, key: &[u8]) {
        self.values.remove(key);
    }

    /// Deletes the keys between the `start` and the `end`.
    pub(crate) fn delete_range(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>) {
        self.values
            .retain(|key, _| !RangeBounds::<[u8]>::contains(&(start, end), key.as_slice()));
    }
}
