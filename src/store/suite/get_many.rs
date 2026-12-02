use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{Delete, DeleteRange, Error, Get, GetMany, Set, Store};
use std::ops::Bound;

/// Sets the keys `a`, `b` and `c` to `1`, `2` and `3`.
fn set_three<S: Store>(store: &S) {
    let pairs: [(&[u8], &[u8]); 3] = [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")];
    for (key, value) in pairs {
        assert_eq!(block_on(store.set(key, value)), Ok(()), "key: {key:?}");
    }
}

/// Converts the `values` to bytes.
fn values(values: &[Option<&str>]) -> Vec<Option<Vec<u8>>> {
    values
        .iter()
        .map(|value| value.map(|value| value.as_bytes().to_vec()))
        .collect()
}

pub(crate) fn in_order_of_keys<S: Store>(store: &S) {
    set_three(store);
    let got: Result<Vec<Option<Vec<u8>>>, Error> = block_on(store.get_many(&[b"c", b"a", b"b"]));
    assert_eq!(got, Ok(values(&[Some("3"), Some("1"), Some("2")])));
}

pub(crate) fn missing_keys<S: Store>(store: &S) {
    set_three(store);
    let got: Result<Vec<Option<Vec<u8>>>, Error> = block_on(store.get_many(&[b"x", b"b", b"y"]));
    assert_eq!(got, Ok(values(&[None, Some("2"), None])));
}

pub(crate) fn no_keys<S: Store>(store: &S) {
    set_three(store);
    assert_eq!(block_on(store.get_many(&[])), Ok(Vec::default()));
}

pub(crate) fn repeated_keys<S: Store>(store: &S) {
    set_three(store);
    let got: Result<Vec<Option<Vec<u8>>>, Error> = block_on(store.get_many(&[b"a", b"x", b"a"]));
    assert_eq!(got, Ok(values(&[Some("1"), None, Some("1")])));
}

pub(crate) fn own_writes<S: Store>(store: &S) {
    set_three(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"new")), Ok(()));
    assert_eq!(block_on(transaction.delete(b"b")), Ok(()));
    assert_eq!(block_on(transaction.set(b"d", b"4")), Ok(()));
    let got: Result<Vec<Option<Vec<u8>>>, Error> =
        block_on(transaction.get_many(&[b"a", b"b", b"c", b"d"]));
    assert_eq!(got, Ok(values(&[Some("new"), None, Some("3"), Some("4")])));
}

pub(crate) fn own_delete_range<S: Store>(store: &S) {
    set_three(store);
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Included(b"a"), Bound::Included(b"b")));
    assert_eq!(deleted, Ok(()));
    let got: Result<Vec<Option<Vec<u8>>>, Error> =
        block_on(transaction.get_many(&[b"a", b"b", b"c"]));
    assert_eq!(got, Ok(values(&[None, None, Some("3")])));
}

pub(crate) fn changed_read_conflicts<S: Store>(store: &S) {
    set_three(store);
    let transaction: S::Transaction<'_> = store.begin();
    let got: Result<Vec<Option<Vec<u8>>>, Error> = block_on(transaction.get_many(&[b"a", b"b"]));
    assert_eq!(got, Ok(values(&[Some("1"), Some("2")])));
    assert_eq!(block_on(store.set(b"b", b"new")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn missing_read_conflicts<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    let got: Result<Vec<Option<Vec<u8>>>, Error> = block_on(transaction.get_many(&[b"a", b"b"]));
    assert_eq!(got, Ok(values(&[None, None])));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn ignores_other_keys<S: Store>(store: &S) {
    set_three(store);
    let transaction: S::Transaction<'_> = store.begin();
    let got: Result<Vec<Option<Vec<u8>>>, Error> = block_on(transaction.get_many(&[b"a", b"x"]));
    assert_eq!(got, Ok(values(&[Some("1"), None])));
    assert_eq!(block_on(store.set(b"b", b"new")), Ok(()));
    assert_eq!(block_on(store.set(b"y", b"new")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn is_consistent_with_earlier_reads<S: Store>(store: &S) {
    set_three(store);
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"1".to_vec())));
    let other: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(other.set(b"a", b"new")), Ok(()));
    assert_eq!(block_on(other.set(b"b", b"new")), Ok(()));
    assert!(block_on(other.commit()).is_ok());
    // The read may conflict, or see the state from before the other commit.
    match block_on(transaction.get_many(&[b"b", b"c"])) {
        Err(error) => assert_eq!(error, Error::Conflict),
        Ok(got) => assert_eq!(got, values(&[Some("2"), Some("3")])),
    }
}

pub(crate) fn snapshot_keeps_values<S: Store>(store: &S) {
    set_three(store);
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.set(b"a", b"new")), Ok(()));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    let got: Result<Vec<Option<Vec<u8>>>, Error> =
        block_on(snapshot.get_many(&[b"a", b"b", b"c", b"d"]));
    assert_eq!(got, Ok(values(&[Some("1"), Some("2"), Some("3"), None])));
    let stored: Result<Vec<Option<Vec<u8>>>, Error> =
        block_on(store.get_many(&[b"a", b"b", b"c", b"d"]));
    assert_eq!(
        stored,
        Ok(values(&[Some("new"), None, Some("3"), Some("4")]))
    );
}
