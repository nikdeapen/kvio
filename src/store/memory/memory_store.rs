use crate::memory::{Entry, MemoryIndex, MemorySnapshot, MemoryTransaction};
use crate::transact::{self, Isolation, TransactGuard, TransactOptions};
use crate::{
    CountRange, Direction, Error, Exists, Get, GetMany, IndexStore, KeyValue, Scan, ScanKeys, Store,
};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

/// A key-value store held in memory.
///
/// # Note
/// - It is an example only and not optimized for performance.
/// - Its commits are never durable.
#[derive(Debug, Default)]
pub struct MemoryStore {
    store: IndexStore<MemoryIndex>,
}

impl MemoryStore {
    //! Construction

    /// Creates the [MemoryStore].
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `action` in a transaction, retrying on [Error::Conflict].
    pub async fn transact<'s, T, F, Fut>(&'s self, action: F) -> Result<T, Error>
    where
        F: FnMut(TransactGuard<MemoryTransaction<'s>>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        transact::run(self, action).await
    }

    /// Runs `action` in a transaction with `options`, retrying on [Error::Conflict].
    pub async fn transact_with<'s, T, F, Fut>(
        &'s self,
        options: TransactOptions,
        action: F,
    ) -> Result<T, Error>
    where
        F: FnMut(TransactGuard<MemoryTransaction<'s>>) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        transact::run_with(self, options, action).await
    }
}

impl Store for MemoryStore {
    type Transaction<'a> = MemoryTransaction<'a>;
    type Snapshot<'a> = MemorySnapshot;

    fn begin_with_isolation(&self, isolation: Isolation) -> MemoryTransaction<'_> {
        MemoryTransaction::new(self.store.begin(isolation, &()))
    }

    fn snapshot(&self) -> MemorySnapshot {
        let (sequence, values): (u64, Arc<BTreeMap<Vec<u8>, Entry>>) = self.store.read().snapshot();
        MemorySnapshot::new(sequence, values)
    }

    fn sequence(&self) -> u64 {
        self.store.sequence()
    }

    async fn sync(&self) -> Result<(), Error> {
        Ok(())
    }
}

impl Get for MemoryStore {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.snapshot().get_into(key, value).await
    }
}

impl GetMany for MemoryStore {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        self.snapshot().get_many_into(keys, values).await
    }
}

impl Exists for MemoryStore {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.snapshot().exists(key).await
    }
}

impl Scan for MemoryStore {
    async fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> Result<(), Error> {
        self.snapshot()
            .scan_into(start, end, direction, limit, entries)
            .await
    }
}

impl ScanKeys for MemoryStore {
    async fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        self.snapshot()
            .scan_keys_into(start, end, direction, limit, keys)
            .await
    }
}

impl CountRange for MemoryStore {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        self.snapshot().count_range(start, end).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    crate::store::suite::store_suite!(MemoryStore::new());
}
