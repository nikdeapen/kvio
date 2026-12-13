use crate::store::index::LaterWrites;
use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::{Arc, Weak};

/// The keys that the recent commits of a store wrote, which its transactions check reads against.
///
/// # Note
/// - A transaction that reads holds the writes after the last commit, and checks those later.
/// - A commit keeps its keys only if they are held, so they are kept while a check may need them.
/// - Total retained history is bounded. Old points are evicted so idle readers can't grow memory.
/// - Access is serialized by the index lock that holds this alongside the index.
#[derive(Debug)]
pub(super) struct RecentWrites {
    /// The writes after the last commit, which the next commit that keeps its keys adds them to.
    later: Arc<LaterWrites>,

    /// The commits currently retaining keys, oldest first, with each commit's byte size.
    nodes: VecDeque<(Weak<LaterWrites>, usize)>,

    /// The total retained bytes across `nodes`.
    bytes: usize,

    /// Maximum retained bytes before evicting the oldest commits.
    max_bytes: usize,
}

impl RecentWrites {
    //! Constants

    /// The default maximum bytes of commit history retained for open readers.
    const DEFAULT_MAX_BYTES: usize = 16 * 1024 * 1024;
}

impl Default for RecentWrites {
    fn default() -> Self {
        Self::with_max_bytes(Self::DEFAULT_MAX_BYTES)
    }
}

impl RecentWrites {
    //! Construction

    /// Creates a [RecentWrites] bounded to `max_bytes` of retained commit history.
    pub(super) fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            later: Arc::default(),
            nodes: VecDeque::default(),
            bytes: 0,
            max_bytes,
        }
    }
}

impl RecentWrites {
    //! Writes

    /// Gets the writes after the last commit, which are the keys that each later commit wrote.
    ///
    /// # Note
    /// - The index is locked, so that no commit is between the last commit and the caller's read.
    pub(super) fn later(&self) -> Arc<LaterWrites> {
        self.later.clone()
    }

    /// Checks whether any transaction holds the writes after the last commit.
    #[cfg(test)]
    pub(super) fn is_held(&self) -> bool {
        Arc::strong_count(&self.later) > 1
    }

    /// Gets the total retained bytes of commit history.
    #[cfg(test)]
    pub(super) fn retained_bytes(&self) -> usize {
        self.bytes
    }

    /// Sets the maximum retained bytes of commit history.
    #[cfg(test)]
    pub(super) fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    /// Estimates the retained memory in bytes of a commit's `keys`.
    fn entry_bytes(keys: &[Vec<u8>]) -> usize {
        let keys_bytes: usize = keys
            .iter()
            .map(|key| size_of::<Vec<u8>>() + key.len())
            .sum();
        size_of::<LaterWrites>() + keys_bytes
    }

    /// Drops front entries whose nodes are no longer held by any reader.
    fn prune_dropped(&mut self) {
        while let Some((weak, len)) = self.nodes.front() {
            if weak.strong_count() == 0 {
                self.bytes -= *len;
                self.nodes.pop_front();
            } else {
                break;
            }
        }
    }

    /// Adds the keys that a commit wrote, if a transaction holds the writes after the last commit.
    ///
    /// # Note
    /// - The index is locked for writing, so no transaction starts to hold the writes meanwhile.
    /// - The writes of an older commit that a transaction holds also hold the ones after the last.
    /// - The `written` function gives the keys in key order. It isn't called if they aren't kept.
    /// - If adding the commit would exceed `max_bytes`, the oldest commits are evicted first.
    pub(super) fn add(&mut self, written: impl FnOnce() -> Vec<Vec<u8>>) {
        self.prune_dropped();
        if Arc::strong_count(&self.later) <= 1 {
            self.nodes.clear();
            self.bytes = 0;
            return;
        }
        let keys: Vec<Vec<u8>> = written();
        let entry_bytes: usize = Self::entry_bytes(&keys);
        while self.bytes.saturating_add(entry_bytes) > self.max_bytes {
            let Some((weak, len)) = self.nodes.pop_front() else {
                break;
            };
            self.bytes -= len;
            if let Some(node) = weak.upgrade() {
                node.evict();
            }
            self.prune_dropped();
        }
        if self.bytes.saturating_add(entry_bytes) > self.max_bytes {
            self.later.evict();
            self.later = Arc::default();
            return;
        }
        if Arc::strong_count(&self.later) <= 1 {
            self.nodes.clear();
            self.bytes = 0;
            return;
        }
        let old: Weak<LaterWrites> = Arc::downgrade(&self.later);
        let next: Arc<LaterWrites> = self.later.add(keys);
        self.nodes.push_back((old, entry_bytes));
        self.bytes += entry_bytes;
        self.later = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::index::Reads;

    /// Makes the keys that a commit wrote.
    fn keys(keys: &[&[u8]]) -> Vec<Vec<u8>> {
        keys.iter().map(|key| key.to_vec()).collect()
    }

    #[test]
    fn add_keeps_keys_only_while_the_writes_are_held() {
        let mut recent: RecentWrites = RecentWrites::default();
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
        let mut recent: RecentWrites = RecentWrites::default();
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

    #[test]
    fn evicts_idle_readers_to_bound_memory_while_keeping_recent_readers() {
        let mut recent: RecentWrites = RecentWrites::with_max_bytes(512);
        let idle: Arc<LaterWrites> = recent.later();
        for i in 0u8..5 {
            recent.add(|| vec![vec![i; 80]]);
        }
        assert!(recent.retained_bytes() <= 512);
        let active: Arc<LaterWrites> = recent.later();
        recent.add(|| vec![vec![9; 80]]);
        assert!(recent.retained_bytes() <= 512);
        assert!(idle.check(&Reads::default()).is_none());
        let checked: Option<Arc<LaterWrites>> = active.check(&Reads::default());
        assert!(checked.is_some());
        assert!(Arc::ptr_eq(&checked.unwrap(), &recent.later()));
    }

    #[test]
    fn single_commit_larger_than_budget_evicts_all_readers() {
        let mut recent: RecentWrites = RecentWrites::with_max_bytes(128);
        let reader: Arc<LaterWrites> = recent.later();
        recent.add(|| vec![vec![1; 256]]);
        assert_eq!(recent.retained_bytes(), 0);
        assert!(reader.check(&Reads::default()).is_none());
    }
}
