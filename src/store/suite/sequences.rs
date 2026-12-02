use crate::store::suite::block_on;
use crate::transact::{Durability, Transaction};
use crate::{Get, Set, Store};

/// Sets the `key` in a transaction and gives the sequence number of its commit.
fn set<S: Store>(store: &S, key: &[u8]) -> u64 {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(key, b"value")), Ok(()));
    block_on(transaction.commit()).expect("commit")
}

pub(crate) fn commits_increase<S: Store>(store: &S) {
    let first: u64 = set(store, b"a");
    let second: u64 = set(store, b"b");
    let third: u64 = set(store, b"a");
    assert!(first < second);
    assert!(second < third);
}

pub(crate) fn deferred_commits_increase<S: Store>(store: &S) {
    let first: u64 = set(store, b"a");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"b", b"value")), Ok(()));
    let second: u64 =
        block_on(transaction.commit_with_durability(Durability::Deferred)).expect("commit");
    let third: u64 = set(store, b"c");
    assert!(first < second);
    assert!(second < third);
}

pub(crate) fn of_store_ignores_open_transactions<S: Store>(store: &S) {
    let last: u64 = set(store, b"a");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"b", b"value")), Ok(()));
    assert_eq!(store.sequence(), last);
    drop(transaction);
    assert_eq!(store.sequence(), last);
}

pub(crate) fn of_transaction<S: Store>(store: &S) {
    let last: u64 = set(store, b"key");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.get(b"key")),
        Ok(Some(b"value".to_vec()))
    );
    assert_eq!(transaction.sequence(), last);
    assert_eq!(block_on(transaction.commit()), Ok(last));
}

pub(crate) fn of_transaction_before_its_commit<S: Store>(store: &S) {
    let last: u64 = set(store, b"a");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"value".to_vec())));
    assert_eq!(block_on(transaction.set(b"b", b"value")), Ok(()));
    assert_eq!(transaction.sequence(), last);
    let committed: u64 = block_on(transaction.commit()).expect("commit");
    assert!(last < committed);
    assert_eq!(store.sequence(), committed);
}
