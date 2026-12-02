use crate::store::suite::block_on;
use crate::{Delete, Get, Set, Store};

pub(crate) fn get_missing<S: Store>(store: &S) {
    assert_eq!(block_on(store.get(b"key")), Ok(None));
}

pub(crate) fn set_then_get<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"value".to_vec())));
}

pub(crate) fn set_replaces<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"one")), Ok(()));
    assert_eq!(block_on(store.set(b"key", b"two")), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"two".to_vec())));
}

pub(crate) fn set_empty_value<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"")), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(Some(Vec::default())));
}

pub(crate) fn delete<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.delete(b"key")), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
}

pub(crate) fn delete_missing<S: Store>(store: &S) {
    assert_eq!(block_on(store.delete(b"key")), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
}

pub(crate) fn keys_are_separate<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"one", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"two", b"2")), Ok(()));
    assert_eq!(block_on(store.delete(b"one")), Ok(()));
    assert_eq!(block_on(store.get(b"one")), Ok(None));
    assert_eq!(block_on(store.get(b"two")), Ok(Some(b"2".to_vec())));
}

pub(crate) fn empty_key<S: Store>(store: &S) {
    assert_eq!(block_on(store.get(b"")), Ok(None));
    assert_eq!(block_on(store.set(b"", b"value")), Ok(()));
    assert_eq!(block_on(store.set(b"other", b"other")), Ok(()));
    assert_eq!(block_on(store.get(b"")), Ok(Some(b"value".to_vec())));
    assert_eq!(block_on(store.delete(b"")), Ok(()));
    assert_eq!(block_on(store.get(b"")), Ok(None));
    assert_eq!(block_on(store.get(b"other")), Ok(Some(b"other".to_vec())));
}

pub(crate) fn zero_bytes<S: Store>(store: &S) {
    let keys: [&[u8]; 5] = [b"a", b"a\0", b"a\0\0", b"\0a", b"\0"];
    for key in keys {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
    for key in keys {
        assert_eq!(
            block_on(store.get(key)),
            Ok(Some(key.to_vec())),
            "key: {key:?}"
        );
    }
    assert_eq!(block_on(store.delete(b"a\0")), Ok(()));
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"a".to_vec())));
    assert_eq!(block_on(store.get(b"a\0")), Ok(None));
    assert_eq!(block_on(store.get(b"a\0\0")), Ok(Some(b"a\0\0".to_vec())));
}

pub(crate) fn every_byte<S: Store>(store: &S) {
    let bytes: Vec<u8> = (0..=u8::MAX).collect();
    assert_eq!(block_on(store.set(&bytes, &bytes)), Ok(()));
    assert_eq!(block_on(store.get(&bytes)), Ok(Some(bytes.clone())));
    for byte in 0..=u8::MAX {
        assert_eq!(
            block_on(store.set(&[byte], &[byte])),
            Ok(()),
            "byte: {byte}"
        );
    }
    for byte in 0..=u8::MAX {
        assert_eq!(
            block_on(store.get(&[byte])),
            Ok(Some(vec![byte])),
            "byte: {byte}"
        );
    }
}

pub(crate) fn large_value<S: Store>(store: &S) {
    // The length of the pattern is a prime, so it doesn't line up with a page size.
    let value: Vec<u8> = (0..1 << 20)
        .map(|index: usize| (index % 251) as u8)
        .collect();
    assert_eq!(block_on(store.set(b"large", &value)), Ok(()));
    assert_eq!(block_on(store.set(b"small", b"value")), Ok(()));
    assert!(block_on(store.get(b"large")) == Ok(Some(value)));
    assert_eq!(block_on(store.get(b"small")), Ok(Some(b"value".to_vec())));
}

pub(crate) fn large_keys<S: Store>(store: &S) {
    // The keys share all but their last byte, and the first is the start of the others.
    let prefix: Vec<u8> = (0..1 << 16)
        .map(|index: usize| (index % 251) as u8)
        .collect();
    let low: Vec<u8> = [prefix.as_slice(), &[0x00]].concat();
    let high: Vec<u8> = [prefix.as_slice(), &[0xFF]].concat();
    assert_eq!(block_on(store.set(&prefix, b"prefix")), Ok(()));
    assert_eq!(block_on(store.set(&low, b"low")), Ok(()));
    assert_eq!(block_on(store.set(&high, b"high")), Ok(()));
    assert_eq!(block_on(store.get(&prefix)), Ok(Some(b"prefix".to_vec())));
    assert_eq!(block_on(store.get(&low)), Ok(Some(b"low".to_vec())));
    assert_eq!(block_on(store.get(&high)), Ok(Some(b"high".to_vec())));
    assert_eq!(block_on(store.delete(&low)), Ok(()));
    assert_eq!(block_on(store.get(&prefix)), Ok(Some(b"prefix".to_vec())));
    assert_eq!(block_on(store.get(&low)), Ok(None));
    assert_eq!(block_on(store.get(&high)), Ok(Some(b"high".to_vec())));
}
