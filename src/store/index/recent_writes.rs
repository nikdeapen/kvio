use crate::store::index::LaterWrites;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The keys that the recent commits of a store wrote, which its transactions check reads against.
///
/// # Note
/// - A transaction that reads holds the writes after the last commit, and checks those later.
/// - A commit keeps its keys only if they are held, so they are kept while a check may need them.
/// - A transaction that reads shares the lock, so the readers don't wait for each other.
#[derive(Debug, Default)]
pub(super) struct RecentWrites {
    /// The writes after the last commit, which the next commit that keeps its keys adds them to.
    later: RwLock<Arc<LaterWrites>>,
}

impl RecentWrites {
    //! Writes

    /// Gets the writes after the last commit, which are the keys that each later commit wrote.
    ///
    /// # Note
    /// - The index is locked, so that no commit is between the last commit and the caller's read.
    pub(super) fn later(&self) -> Arc<LaterWrites> {
        let later: RwLockReadGuard<Arc<LaterWrites>> =
            self.later.read().unwrap_or_else(PoisonError::into_inner);
        later.clone()
    }

    /// Adds the keys that a commit wrote, if a transaction holds the writes after the last commit.
    ///
    /// # Note
    /// - The index is locked for writing, so no transaction starts to hold the writes meanwhile.
    /// - The writes of an older commit that a transaction holds also hold the ones after the last.
    /// - The `written` function gives the keys in key order. It isn't called if they aren't kept.
    pub(super) fn add(&self, written: impl FnOnce() -> Vec<Vec<u8>>) {
        let mut later: RwLockWriteGuard<Arc<LaterWrites>> =
            self.later.write().unwrap_or_else(PoisonError::into_inner);
        if Arc::strong_count(&later) > 1 {
            let next: Arc<LaterWrites> = later.add(written());
            *later = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes the keys that a commit wrote.
    fn keys(keys: &[&[u8]]) -> Vec<Vec<u8>> {
        keys.iter().map(|key| key.to_vec()).collect()
    }

    #[test]
    fn add_keeps_keys_only_while_the_writes_are_held() {
        let recent: RecentWrites = RecentWrites::default();
        recent.add(|| panic!("the keys aren't kept"));
        let first: Arc<LaterWrites> = recent.later();
        recent.add(|| keys(&[b"a"]));
        recent.add(|| keys(&[b"b"]));
        assert_eq!(first.commits(), 2);
        let second: Arc<LaterWrites> = recent.later();
        assert_eq!(second.commits(), 0);
        drop(first);
        recent.add(|| keys(&[b"c"]));
        assert_eq!(second.commits(), 1);
        drop(second);
        recent.add(|| panic!("the keys aren't kept"));
    }

    #[test]
    fn later_gives_the_writes_after_the_last_commit() {
        let recent: RecentWrites = RecentWrites::default();
        let first: Arc<LaterWrites> = recent.later();
        assert!(Arc::ptr_eq(&first, &recent.later()));
        recent.add(|| keys(&[b"a"]));
        let second: Arc<LaterWrites> = recent.later();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(
            first
                .check(&Default::default())
                .is_some_and(|last| Arc::ptr_eq(&last, &second))
        );
    }
}
