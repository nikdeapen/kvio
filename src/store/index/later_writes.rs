use crate::store::index::Reads;
use std::fmt::{Debug, Formatter};
use std::mem;
use std::sync::{Arc, RwLock};

/// The link from one [LaterWrites] point to the next commit.
#[derive(Default)]
enum Link {
    /// No commit has happened after this point yet.
    #[default]
    End,

    /// The next commit wrote these sorted keys, followed by the writes after it.
    Commit(Vec<Vec<u8>>, Arc<LaterWrites>),

    /// This point's history was evicted to bound memory, so validation must conflict.
    Evicted,
}

/// The keys that the commits of a store wrote after a point, which reads at the point check.
///
/// # Note
/// - It starts with no commits. Each commit adds its keys to the writes after the last commit.
/// - A transaction's reads still match if no commit since their last check wrote a key of them.
/// - So a check reads nothing from the index, and takes as long as the commits since wrote keys.
/// - Old points can be evicted to bound memory, in which case checks from them conflict.
/// - A commit's keys are dropped with the last holder of the writes after a point before it.
/// - They are dropped one commit at a time, so that many commits don't fill the stack.
#[derive(Default)]
pub(super) struct LaterWrites {
    next: RwLock<Link>,
}

impl LaterWrites {
    //! Commits

    /// Adds the `keys` that the next commit wrote, and gives the writes after that commit.
    ///
    /// # Note
    /// - The `keys` are in key order.
    ///
    /// # Panics
    /// - If the next commit was added or evicted already.
    pub(super) fn add(&self, keys: Vec<Vec<u8>>) -> Arc<Self> {
        debug_assert!(keys.is_sorted());

        let next: Arc<Self> = Arc::default();
        let mut guard = self.next.write().expect("later writes lock poisoned");
        debug_assert!(matches!(*guard, Link::End));
        *guard = Link::Commit(keys, next.clone());
        next
    }

    /// Evicts this point's commit keys and link to later commits, freeing their memory.
    ///
    /// # Note
    /// - Any transaction validating from this point will conflict.
    pub(super) fn evict(&self) {
        let old: Link = {
            let mut guard = self.next.write().expect("later writes lock poisoned");
            mem::replace(&mut *guard, Link::Evicted)
        };
        drop(old);
    }

    /// Gets the number of commits that added their keys.
    pub(super) fn commits(&self) -> usize {
        let mut count: usize = 0;
        let mut current: Option<Arc<Self>> = self.next_node();
        while let Some(node) = current {
            count += 1;
            current = node.next_node();
        }
        count
    }

    /// Gets the next node in the chain, if a commit was added and not evicted.
    fn next_node(&self) -> Option<Arc<Self>> {
        let guard = self.next.read().expect("later writes lock poisoned");
        match &*guard {
            Link::Commit(_, later) => Some(later.clone()),
            Link::End | Link::Evicted => None,
        }
    }
}

impl LaterWrites {
    //! Reads

    /// Checks that no commit wrote a key of the `reads`, and gives the writes after the last one.
    ///
    /// # Note
    /// - It gives nothing if a commit wrote a key of the `reads`, or if history was evicted.
    pub(super) fn check(self: &Arc<Self>, reads: &Reads) -> Option<Arc<Self>> {
        let mut last: Arc<Self> = self.clone();
        loop {
            let next: Arc<Self> = {
                let guard = last.next.read().expect("later writes lock poisoned");
                match &*guard {
                    Link::End => return Some(last.clone()),
                    Link::Evicted => return None,
                    Link::Commit(keys, later) => {
                        if reads.has_any(keys) {
                            return None;
                        }
                        later.clone()
                    }
                }
            };
            last = next;
        }
    }
}

impl Drop for LaterWrites {
    fn drop(&mut self) {
        let Ok(link) = self.next.get_mut() else {
            return;
        };
        let mut next: Link = mem::replace(link, Link::End);
        while let Link::Commit(_, later) = next {
            next = Arc::into_inner(later).map_or(Link::End, |mut later| {
                later
                    .next
                    .get_mut()
                    .map_or(Link::End, |link| mem::replace(link, Link::End))
            });
        }
    }
}

impl Debug for LaterWrites {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaterWrites")
            .field("commits", &self.commits())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Bound;
    use std::sync::Weak;

    /// Makes the keys that a commit wrote.
    fn keys(keys: &[&[u8]]) -> Vec<Vec<u8>> {
        keys.iter().map(|key| key.to_vec()).collect()
    }

    /// Makes the writes after each of the `commits`, with the writes before them first.
    fn writes_of(commits: &[&[&[u8]]]) -> Vec<Arc<LaterWrites>> {
        let mut writes: Vec<Arc<LaterWrites>> = vec![Arc::default()];
        for commit in commits {
            let later: Arc<LaterWrites> = writes[writes.len() - 1].add(keys(commit));
            writes.push(later);
        }
        writes
    }

    #[test]
    fn check() {
        let mut reads: Reads = Reads::default();
        reads.add_key(b"b");
        reads.add_range(Bound::Included(b"m"), Bound::Excluded(b"p"));
        let writes: Vec<Arc<LaterWrites>> =
            writes_of(&[&[b"a", b"b"], &[b"n"], &[b"c", b"p"], &[b"z"]]);
        let test_cases: &[(usize, bool)] =
            &[(0, false), (1, false), (2, true), (3, true), (4, true)];
        for (commit, expected) in test_cases {
            let last: Option<Arc<LaterWrites>> = writes[*commit].check(&reads);
            assert_eq!(last.is_some(), *expected, "commit: {commit}");
            if let Some(last) = last {
                assert!(Arc::ptr_eq(&last, &writes[4]), "commit: {commit}");
            }
        }
    }

    #[test]
    fn commits() {
        let writes: Vec<Arc<LaterWrites>> = writes_of(&[&[b"a"], &[], &[b"b"]]);
        let test_cases: &[(usize, usize)] = &[(0, 3), (1, 2), (2, 1), (3, 0)];
        for (commit, expected) in test_cases {
            assert_eq!(writes[*commit].commits(), *expected, "commit: {commit}");
        }
        assert_eq!(format!("{:?}", writes[0]), "LaterWrites { commits: 3 }");
    }

    #[test]
    fn drop_keeps_the_commits_that_something_else_holds() {
        let mut writes: Vec<Arc<LaterWrites>> = writes_of(&[&[b"a"], &[b"b"], &[b"c"]]);
        let dropped: Vec<Weak<LaterWrites>> = writes.iter().map(Arc::downgrade).collect();
        let last: Arc<LaterWrites> = writes.remove(3);
        let held: Arc<LaterWrites> = writes.remove(1);
        drop(writes);
        let is_dropped: Vec<bool> = dropped
            .iter()
            .map(|writes| writes.upgrade().is_none())
            .collect();
        assert_eq!(is_dropped, [true, false, false, false]);
        assert_eq!(held.commits(), 2);
        drop(held);
        assert!(dropped[2].upgrade().is_none());
        assert_eq!(Arc::strong_count(&last), 1);
    }

    #[test]
    fn drop_of_many_commits_doesnt_fill_the_stack() {
        let first: Arc<LaterWrites> = Arc::default();
        let mut last: Arc<LaterWrites> = first.clone();
        for _ in 0..1_000_000 {
            last = last.add(Vec::default());
        }
        let end: Weak<LaterWrites> = Arc::downgrade(&last);
        drop(last);
        assert!(end.upgrade().is_some());
        drop(first);
        assert!(end.upgrade().is_none());
    }
}
