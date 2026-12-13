use std::task::Waker;

/// The tasks that wait for their turn.
#[derive(Debug, Default)]
pub(crate) struct Waiters {
    wakers: Vec<Waker>,
}

impl Waiters {
    //! Change

    /// Adds the `waker`, unless it would wake the same task as one of the waiters.
    pub(crate) fn add_waker(&mut self, waker: &Waker) {
        if !self.wakers.iter().any(|added| added.will_wake(waker)) {
            self.wakers.push(waker.clone());
        }
    }

    /// Takes every waiter, to wake them once the lock is dropped.
    pub(crate) fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Wakes every waiter.
    pub(crate) fn wake_all(self) {
        for waker in self.wakers {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::WakeFlag;
    use std::sync::Arc;

    #[test]
    fn wake_all_wakes_each_task_once() {
        let flags: [Arc<WakeFlag>; 2] = Default::default();
        let wakers: [Waker; 2] = flags.clone().map(Waker::from);
        let mut waiters: Waiters = Waiters::default();
        for waker in [&wakers[0], &wakers[0], &wakers[1]] {
            waiters.add_waker(waker);
        }
        assert_eq!(waiters.wakers.len(), 2);
        waiters.take().wake_all();
        assert!(flags.iter().all(|flag| flag.is_woken()));
        assert!(waiters.wakers.is_empty());
    }
}
