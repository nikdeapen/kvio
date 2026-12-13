use crate::memory::{Entry, MemoryIndex, MemorySnapshot, MemoryTransaction};
use crate::transact::{self, Isolation, TransactGuard, TransactOptions};
use crate::{Error, IndexStore, Store};
use std::collections::BTreeMap;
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

#[cfg(test)]
mod tests {
    use super::*;

    crate::store::suite::store_suite!(MemoryStore::new());
}
