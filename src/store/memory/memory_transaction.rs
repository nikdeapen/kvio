use crate::memory::{Entry, MemoryStore, Reads, State, Writes};
use crate::transact::{Durability, Isolation, Transaction};
use crate::{Buffers, Delete, Error, Exists, Get, GetMany, Set};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLockReadGuard, RwLockWriteGuard};

/// A transaction on a [MemoryStore].
///
/// # Note
/// - Each read checks that the earlier reads still match.
#[derive(Debug)]
pub struct MemoryTransaction<'a> {
    store: &'a MemoryStore,
    isolation: Isolation,
    access: Mutex<AccessSet>,
}

/// The reads and writes of a [MemoryTransaction].
#[derive(Debug, Default)]
struct AccessSet {
    /// The store's version when the reads were last checked.
    version: u64,

    reads: Reads,
    writes: Writes,
}

impl<'a> MemoryTransaction<'a> {
    //! Construction

    /// Creates the [MemoryTransaction].
    pub(super) fn new(store: &'a MemoryStore, isolation: Isolation) -> Self {
        let access: AccessSet = AccessSet {
            version: store.read().version(),
            ..AccessSet::default()
        };
        Self {
            store,
            isolation,
            access: Mutex::new(access),
        }
    }
}

impl MemoryTransaction<'_> {
    //! Locks

    /// Locks the reads and writes.
    fn access(&self) -> MutexGuard<'_, AccessSet> {
        self.access.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MemoryTransaction<'_> {
    //! Reads

    /// Reads the `key` and gives what the `convert` function makes of its value.
    fn read<T>(&self, key: &[u8], convert: impl FnOnce(Option<&[u8]>) -> T) -> Result<T, Error> {
        let mut access: MutexGuard<AccessSet> = self.access();
        if let Some(value) = access.writes.get(key) {
            return Ok(convert(value.map(Vec::as_slice)));
        }
        let state: RwLockReadGuard<State> = self.store.read();
        state.validate(access.version, &access.reads)?;
        access.version = state.version();
        let entry: Option<&Entry> = state.get(key);
        access.reads.add_key(key, entry.map(|entry| entry.version));
        Ok(convert(entry.map(|entry| entry.value.as_slice())))
    }
}

impl Get for MemoryTransaction<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read(key, |bytes| Buffers::set_bytes(value, bytes))
    }
}

impl GetMany for MemoryTransaction<'_> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        values.truncate(keys.len());
        for (index, key) in keys.iter().enumerate() {
            self.read(key, |value| Buffers::set_value(values, index, value))?;
        }
        Ok(())
    }
}

impl Exists for MemoryTransaction<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read(key, |value| value.is_some())
    }
}

impl Set for MemoryTransaction<'_> {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.access().writes.add_set(key, value);
        Ok(())
    }
}

impl Delete for MemoryTransaction<'_> {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.access().writes.add_delete(key);
        Ok(())
    }
}

impl Transaction for MemoryTransaction<'_> {
    fn isolation(&self) -> Isolation {
        self.isolation
    }

    fn sequence(&self) -> u64 {
        self.access().version
    }

    async fn commit_with_durability(self, _durability: Durability) -> Result<u64, Error> {
        let access: AccessSet = self
            .access
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if access.writes.is_empty() {
            return Ok(access.version);
        }
        let mut state: RwLockWriteGuard<State> = self.store.write();
        state.validate(access.version, &access.reads)?;
        state.apply(access.writes);
        Ok(state.version())
    }
}
