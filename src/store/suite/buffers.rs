use crate::store::suite::block_on;
use crate::{Error, Get, GetMany, Set, Store};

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
