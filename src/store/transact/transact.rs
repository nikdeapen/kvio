use crate::transact::{Durability, Isolation, Transaction};
use crate::{Error, Store};
use std::ops::Deref;
use std::sync::Arc;

/// Handle to the active transaction inside a [run] or [run_with] closure.
///
/// # Note
/// - Dereferences to the underlying [Transaction].
/// - Committing is handled automatically when the closure returns `Ok`.
#[derive(Debug)]
pub struct TransactGuard<T> {
    inner: Arc<T>,
}

impl<T> Deref for TransactGuard<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

/// Options for running a retried transaction.
#[must_use]
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct TransactOptions {
    /// The isolation level of each attempt.
    pub isolation: Isolation,

    /// The durability of the commit.
    pub durability: Durability,

    /// The maximum number of attempts before returning [Error::Conflict].
    ///
    /// # Note
    /// - `None` retries conflicts without a limit.
    /// - `Some(0)` is invalid and returns [Error::InvalidOptions].
    pub max_attempts: Option<usize>,
}

impl TransactOptions {
    /// Checks that the options are valid.
    ///
    /// # Errors
    /// - [Error::InvalidOptions] if `max_attempts` is `Some(0)`.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.max_attempts == Some(0) {
            return Err(Error::InvalidOptions);
        }
        Ok(())
    }
}

/// Runs `action` in a transaction on `store`, retrying on [Error::Conflict].
///
/// # Note
/// - Uses [TransactOptions::default] with `Serializable` isolation and `Immediate` durability.
/// - Commits when `action` returns `Ok`.
/// - Retries when `action` or commit returns [Error::Conflict].
/// - Drops the transaction without committing when `action` returns any other error.
pub async fn run<'s, S, T, F, Fut>(store: &'s S, action: F) -> Result<T, Error>
where
    S: Store + 's,
    F: FnMut(TransactGuard<S::Transaction<'s>>) -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    run_with(store, TransactOptions::default(), action).await
}

/// Runs `action` in a transaction on `store` with `options`, retrying on [Error::Conflict].
///
/// # Errors
/// - [Error::InvalidOptions] if `options.max_attempts` is `Some(0)`.
/// - [Error::Conflict] if `options.max_attempts` is exhausted.
/// - Any other error returned by `action` or commit.
pub async fn run_with<'s, S, T, F, Fut>(
    store: &'s S,
    options: TransactOptions,
    mut action: F,
) -> Result<T, Error>
where
    S: Store + 's,
    F: FnMut(TransactGuard<S::Transaction<'s>>) -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    options.validate()?;
    let mut attempts: usize = 0;
    loop {
        attempts += 1;
        let inner: Arc<S::Transaction<'s>> =
            Arc::new(store.begin_with_isolation(options.isolation));
        let guard: TransactGuard<S::Transaction<'s>> = TransactGuard {
            inner: inner.clone(),
        };
        let output: Result<T, Error> = match action(guard).await {
            Ok(value) => {
                let transaction: S::Transaction<'s> = Arc::into_inner(inner)
                    .expect("transaction handle must not escape its transact closure");
                transaction
                    .commit_with_durability(options.durability)
                    .await
                    .map(|_| value)
            }
            Err(error) => Err(error),
        };
        match output {
            Ok(value) => return Ok(value),
            Err(Error::Conflict) if options.max_attempts.is_none_or(|max| attempts < max) => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryStore;
    use crate::store::suite::block_on;
    use crate::{Get, Set};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    /// Verifies at compile time that `future` is `Send`.
    fn assert_send<F: Future + Send>(future: F) -> F {
        future
    }

    /// Runs a generic [run] call inside a `Send` future.
    async fn increment_generic<S: Store>(store: &S, key: &[u8]) -> Result<u64, Error> {
        run(store, async |tx| {
            let value: u64 = match tx.get(key).await? {
                Some(bytes) => u64::from_be_bytes(bytes.try_into().unwrap()),
                None => 0,
            };
            let next: u64 = value + 1;
            tx.set(key, &next.to_be_bytes()).await?;
            Ok(next)
        })
        .await
    }

    #[test]
    fn transact_retries_conflicts_and_supports_send_tasks() {
        let store: MemoryStore = MemoryStore::new();
        assert_eq!(block_on(store.set(b"counter", b"0")), Ok(()));
        let attempts: AtomicUsize = AtomicUsize::new(0);
        let result: Result<u64, Error> = block_on(store.transact(async |tx| {
            let attempt: usize = attempts.fetch_add(1, Ordering::Relaxed);
            let raw: Vec<u8> = tx.get(b"counter").await?.unwrap();
            let value: u64 = std::str::from_utf8(&raw).unwrap().parse().unwrap();
            if attempt == 0 {
                // Force a conflict on the first attempt.
                store.set(b"counter", b"10").await?;
            }
            let next: u64 = value + 1;
            tx.set(b"counter", next.to_string().as_bytes()).await?;
            Ok(next)
        }));
        assert_eq!(result, Ok(11));
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert_eq!(block_on(store.get(b"counter")), Ok(Some(b"11".to_vec())));

        // Verify Send compatibility with local borrows inside an async move task.
        let shared: Arc<MemoryStore> = Arc::new(store);
        let spawned_store: Arc<MemoryStore> = shared.clone();
        let value: Result<Option<Vec<u8>>, Error> = block_on(assert_send(async move {
            let key: Vec<u8> = b"counter".to_vec();
            spawned_store
                .transact(async |tx| {
                    let existing: Option<Vec<u8>> = tx.get(&key).await?;
                    tx.set(&key, b"12").await?;
                    Ok(existing)
                })
                .await
        }));
        assert_eq!(value, Ok(Some(b"11".to_vec())));
        assert_eq!(block_on(shared.get(b"counter")), Ok(Some(b"12".to_vec())));

        // Verify generic Store usage is also Send.
        let spawned_generic: Arc<MemoryStore> = shared.clone();
        let count: Result<u64, Error> = block_on(assert_send(async move {
            increment_generic(&*spawned_generic, b"generic").await
        }));
        assert_eq!(count, Ok(1));
    }

    #[test]
    fn transact_with_respects_max_attempts_and_validates_options() {
        let store: MemoryStore = MemoryStore::new();
        let invalid: TransactOptions = TransactOptions {
            max_attempts: Some(0),
            ..TransactOptions::default()
        };
        assert_eq!(
            block_on(store.transact_with(invalid, async |_| Ok(()))),
            Err(Error::InvalidOptions)
        );

        let attempts: AtomicUsize = AtomicUsize::new(0);
        let capped: TransactOptions = TransactOptions {
            max_attempts: Some(3),
            ..TransactOptions::default()
        };
        let result: Result<(), Error> = block_on(store.transact_with(capped, async |tx| {
            attempts.fetch_add(1, Ordering::Relaxed);
            tx.set(b"k", b"v").await?;
            Err(Error::Conflict)
        }));
        assert_eq!(result, Err(Error::Conflict));
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        assert_eq!(block_on(store.get(b"k")), Ok(None));
    }

    #[test]
    fn transact_aborts_without_committing_on_non_conflict_error() {
        let store: MemoryStore = MemoryStore::new();
        let result: Result<(), Error> = block_on(store.transact(async |tx| {
            tx.set(b"k", b"v").await?;
            Err(Error::UnknownSavepoint)
        }));
        assert_eq!(result, Err(Error::UnknownSavepoint));
        assert_eq!(block_on(store.get(b"k")), Ok(None));
    }

    #[test]
    fn transact_handles_concurrent_increment_contention() {
        let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
        assert_eq!(block_on(store.set(b"n", &0u64.to_be_bytes())), Ok(()));
        thread::scope(|scope| {
            for _ in 0..4 {
                let store: Arc<MemoryStore> = store.clone();
                scope.spawn(move || {
                    for _ in 0..50 {
                        let done: Result<u64, Error> = block_on(assert_send(async {
                            increment_generic(&*store, b"n").await
                        }));
                        assert!(done.is_ok());
                    }
                });
            }
        });
        let final_bytes: Vec<u8> = block_on(store.get(b"n")).unwrap().unwrap();
        assert_eq!(u64::from_be_bytes(final_bytes.try_into().unwrap()), 200);
    }

    #[test]
    fn transact_with_uses_isolation_and_durability_options() {
        let store: MemoryStore = MemoryStore::new();
        let options: TransactOptions = TransactOptions {
            isolation: Isolation::Snapshot,
            durability: Durability::Deferred,
            max_attempts: Some(2),
        };
        let seen: Result<Isolation, Error> = block_on(store.transact_with(options, async |tx| {
            tx.set(b"a", b"1").await?;
            Ok(tx.isolation())
        }));
        assert_eq!(seen, Ok(Isolation::Snapshot));
        assert_eq!(block_on(store.get(b"a")), Ok(Some(b"1".to_vec())));
    }
}
