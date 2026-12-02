use crate::store::suite::{block_on, key_values};
use crate::{Delete, Direction, Error, Get, GetMany, KeyValue, Scan, ScanKeys, Set, Store};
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

/// Converts the `keys` to bytes.
fn keys(keys: &[&str]) -> Vec<Vec<u8>> {
    keys.iter().map(|key| key.as_bytes().to_vec()).collect()
}

pub(crate) fn get_into_replaces<S: Store>(store: &S) {
    set_three(store);
    assert_eq!(block_on(store.set(b"empty", b"")), Ok(()));
    let mut value: Vec<u8> = b"an old value".to_vec();
    assert_eq!(block_on(store.get_into(b"a", &mut value)), Ok(true));
    assert_eq!(value, b"1");
    assert_eq!(block_on(store.get_into(b"missing", &mut value)), Ok(false));
    assert_eq!(value, b"");
    assert_eq!(block_on(store.get_into(b"b", &mut value)), Ok(true));
    assert_eq!(value, b"2");
    assert_eq!(block_on(store.get_into(b"empty", &mut value)), Ok(true));
    assert_eq!(value, b"");
}

pub(crate) fn get_into_reuses_allocation<S: Store>(store: &S) {
    set_three(store);
    let mut value: Vec<u8> = Vec::with_capacity(16);
    value.extend_from_slice(b"old");
    let allocation: *const u8 = value.as_ptr();
    assert_eq!(block_on(store.get_into(b"a", &mut value)), Ok(true));
    assert_eq!(value.as_ptr(), allocation);
    assert_eq!(block_on(store.get_into(b"missing", &mut value)), Ok(false));
    assert_eq!(value.as_ptr(), allocation);
}

pub(crate) fn get_many_into_replaces<S: Store>(store: &S) {
    set_three(store);
    let mut got: Vec<Option<Vec<u8>>> = values(&[None, Some("old"), Some("old"), Some("old")]);
    let filled: Result<(), Error> = block_on(store.get_many_into(&[b"a", b"x", b"c"], &mut got));
    assert_eq!(filled, Ok(()));
    assert_eq!(got, values(&[Some("1"), None, Some("3")]));
    assert_eq!(block_on(store.get_many_into(&[], &mut got)), Ok(()));
    assert_eq!(got, values(&[]));
    assert_eq!(
        block_on(store.get_many_into(&[b"b", b"b"], &mut got)),
        Ok(())
    );
    assert_eq!(got, values(&[Some("2"), Some("2")]));
}

pub(crate) fn get_many_into_reuses_allocations<S: Store>(store: &S) {
    set_three(store);
    let mut got: Vec<Option<Vec<u8>>> = Vec::with_capacity(4);
    got.push(Some(Vec::with_capacity(16)));
    let list: *const Option<Vec<u8>> = got.as_ptr();
    let first: Option<*const u8> = got[0].as_ref().map(Vec::as_ptr);
    assert_eq!(
        block_on(store.get_many_into(&[b"a", b"b"], &mut got)),
        Ok(())
    );
    assert_eq!(got, values(&[Some("1"), Some("2")]));
    assert_eq!(got.as_ptr(), list);
    assert_eq!(got[0].as_ref().map(Vec::as_ptr), first);
}

pub(crate) fn scan_into_replaces<S: Store>(store: &S) {
    set_three(store);
    let all: Bound<&[u8]> = Bound::Unbounded;
    let mut entries: Vec<KeyValue> =
        key_values(&[("old", "old"), ("w", "w"), ("x", "x"), ("y", "y")]);
    let filled: Result<(), Error> =
        block_on(store.scan_into(all, all, Direction::Forward, 10, &mut entries));
    assert_eq!(filled, Ok(()));
    assert_eq!(entries, key_values(&[("a", "1"), ("b", "2"), ("c", "3")]));
    entries.truncate(1);
    let filled: Result<(), Error> =
        block_on(store.scan_into(all, all, Direction::Reverse, 2, &mut entries));
    assert_eq!(filled, Ok(()));
    assert_eq!(entries, key_values(&[("c", "3"), ("b", "2")]));
    let filled: Result<(), Error> = block_on(store.scan_into(
        Bound::Included(b"b"),
        Bound::Included(b"a"),
        Direction::Forward,
        10,
        &mut entries,
    ));
    assert_eq!(filled, Ok(()));
    assert_eq!(entries, Vec::default());
}

pub(crate) fn scan_into_reuses_allocations<S: Store>(store: &S) {
    set_three(store);
    let all: Bound<&[u8]> = Bound::Unbounded;
    let mut entries: Vec<KeyValue> = Vec::with_capacity(4);
    entries.push((Vec::with_capacity(16), Vec::with_capacity(16)));
    let list: *const KeyValue = entries.as_ptr();
    let key: *const u8 = entries[0].0.as_ptr();
    let value: *const u8 = entries[0].1.as_ptr();
    let filled: Result<(), Error> =
        block_on(store.scan_into(all, all, Direction::Forward, 10, &mut entries));
    assert_eq!(filled, Ok(()));
    assert_eq!(entries, key_values(&[("a", "1"), ("b", "2"), ("c", "3")]));
    assert_eq!(entries.as_ptr(), list);
    assert_eq!(entries[0].0.as_ptr(), key);
    assert_eq!(entries[0].1.as_ptr(), value);
}

pub(crate) fn scan_keys_into_replaces<S: Store>(store: &S) {
    set_three(store);
    let all: Bound<&[u8]> = Bound::Unbounded;
    let mut scanned: Vec<Vec<u8>> = keys(&["old", "w", "x", "y"]);
    let filled: Result<(), Error> =
        block_on(store.scan_keys_into(all, all, Direction::Forward, 10, &mut scanned));
    assert_eq!(filled, Ok(()));
    assert_eq!(scanned, keys(&["a", "b", "c"]));
    scanned.truncate(1);
    let filled: Result<(), Error> =
        block_on(store.scan_keys_into(all, all, Direction::Reverse, 2, &mut scanned));
    assert_eq!(filled, Ok(()));
    assert_eq!(scanned, keys(&["c", "b"]));
    let filled: Result<(), Error> =
        block_on(store.scan_keys_into(all, all, Direction::Forward, 0, &mut scanned));
    assert_eq!(filled, Ok(()));
    assert_eq!(scanned, keys(&[]));
}

pub(crate) fn scan_keys_into_reuses_allocations<S: Store>(store: &S) {
    set_three(store);
    let all: Bound<&[u8]> = Bound::Unbounded;
    let mut scanned: Vec<Vec<u8>> = Vec::with_capacity(4);
    scanned.push(Vec::with_capacity(16));
    let list: *const Vec<u8> = scanned.as_ptr();
    let key: *const u8 = scanned[0].as_ptr();
    let filled: Result<(), Error> =
        block_on(store.scan_keys_into(all, all, Direction::Forward, 10, &mut scanned));
    assert_eq!(filled, Ok(()));
    assert_eq!(scanned, keys(&["a", "b", "c"]));
    assert_eq!(scanned.as_ptr(), list);
    assert_eq!(scanned[0].as_ptr(), key);
}

pub(crate) fn in_transaction<S: Store>(store: &S) {
    set_three(store);
    let all: Bound<&[u8]> = Bound::Unbounded;
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"a")), Ok(()));
    assert_eq!(block_on(transaction.set(b"d", b"4")), Ok(()));
    let mut value: Vec<u8> = b"old".to_vec();
    assert_eq!(block_on(transaction.get_into(b"d", &mut value)), Ok(true));
    assert_eq!(value, b"4");
    assert_eq!(block_on(transaction.get_into(b"a", &mut value)), Ok(false));
    assert_eq!(value, b"");
    let mut got: Vec<Option<Vec<u8>>> = Vec::default();
    let filled: Result<(), Error> = block_on(transaction.get_many_into(&[b"a", b"d"], &mut got));
    assert_eq!(filled, Ok(()));
    assert_eq!(got, values(&[None, Some("4")]));
    let mut entries: Vec<KeyValue> = Vec::default();
    let filled: Result<(), Error> =
        block_on(transaction.scan_into(all, all, Direction::Forward, 10, &mut entries));
    assert_eq!(filled, Ok(()));
    assert_eq!(entries, key_values(&[("b", "2"), ("c", "3"), ("d", "4")]));
    let mut scanned: Vec<Vec<u8>> = Vec::default();
    let filled: Result<(), Error> =
        block_on(transaction.scan_keys_into(all, all, Direction::Reverse, 2, &mut scanned));
    assert_eq!(filled, Ok(()));
    assert_eq!(scanned, keys(&["d", "c"]));
}

pub(crate) fn on_snapshot<S: Store>(store: &S) {
    set_three(store);
    let all: Bound<&[u8]> = Bound::Unbounded;
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.delete(b"a")), Ok(()));
    assert_eq!(block_on(store.set(b"d", b"4")), Ok(()));
    let mut value: Vec<u8> = b"old".to_vec();
    assert_eq!(block_on(snapshot.get_into(b"a", &mut value)), Ok(true));
    assert_eq!(value, b"1");
    assert_eq!(block_on(snapshot.get_into(b"d", &mut value)), Ok(false));
    assert_eq!(value, b"");
    let mut got: Vec<Option<Vec<u8>>> = values(&[Some("old")]);
    let filled: Result<(), Error> = block_on(snapshot.get_many_into(&[b"a", b"d"], &mut got));
    assert_eq!(filled, Ok(()));
    assert_eq!(got, values(&[Some("1"), None]));
    let mut entries: Vec<KeyValue> = key_values(&[("old", "old")]);
    let filled: Result<(), Error> =
        block_on(snapshot.scan_into(all, all, Direction::Reverse, 2, &mut entries));
    assert_eq!(filled, Ok(()));
    assert_eq!(entries, key_values(&[("c", "3"), ("b", "2")]));
    let mut scanned: Vec<Vec<u8>> = keys(&["old"]);
    let filled: Result<(), Error> =
        block_on(snapshot.scan_keys_into(all, all, Direction::Forward, 10, &mut scanned));
    assert_eq!(filled, Ok(()));
    assert_eq!(scanned, keys(&["a", "b", "c"]));
}
