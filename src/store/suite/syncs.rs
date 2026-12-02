use crate::store::suite::block_on;
use crate::transact::{Durability, Transaction};
use crate::{Get, Set, Snapshot, Store};

pub(crate) fn empty_store<S: Store>(store: &S) {
    assert_eq!(block_on(store.sync()), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
}

pub(crate) fn keeps_commits<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"immediate", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"deferred", b"2")), Ok(()));
    assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
    let before: u64 = store.snapshot().sequence();
    assert_eq!(block_on(store.sync()), Ok(()));
    assert_eq!(block_on(store.sync()), Ok(()));
    assert_eq!(block_on(store.get(b"immediate")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(store.get(b"deferred")), Ok(Some(b"2".to_vec())));
    assert_eq!(store.snapshot().sequence(), before);
}

pub(crate) fn ignores_open_transactions<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.sync()), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"value".to_vec())));
}
