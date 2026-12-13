use crate::disk::{StoreHeader, Waiters};
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;

/// The header of a store's latest checkpoint, and the turns to write the next one.
///
/// # Note
/// - One task writes a checkpoint at a time. The others wait for their turn.
/// - An early write of pages takes a turn too, so it never runs with a checkpoint.
#[derive(Debug)]
pub(crate) struct Checkpoints {
    state: Mutex<CheckpointsState>,
}

/// The latest header of [Checkpoints], and its turns.
#[derive(Debug)]
struct CheckpointsState {
    /// The header of the latest checkpoint.
    latest: StoreHeader,

    /// Whether a task has the turn.
    writing: bool,

    /// The tasks that wait for the turn.
    waiters: Waiters,
}

/// The turn of a task to write the next checkpoint of a store.
///
/// # Note
/// - Dropping it lets another task write one.
#[derive(Debug)]
pub(crate) struct CheckpointTurn<'a> {
    checkpoints: &'a Checkpoints,
}

impl Checkpoints {
    //! Construction

    /// Creates the [Checkpoints] whose latest one has the `latest` header.
    pub(crate) fn new(latest: StoreHeader) -> Self {
        let state: CheckpointsState = CheckpointsState {
            latest,
            writing: false,
            waiters: Waiters::default(),
        };
        Self {
            state: Mutex::new(state),
        }
    }
}

impl Checkpoints {
    //! Conversion

    /// Converts the checkpoints into the header of the latest one.
    pub(crate) fn into_latest(self) -> StoreHeader {
        let state: CheckpointsState = self
            .state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        state.latest
    }
}

impl Checkpoints {
    //! Locks

    /// Locks the state.
    fn state(&self) -> MutexGuard<'_, CheckpointsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Checkpoints {
    //! Properties

    /// Gets the header of the latest checkpoint.
    pub(crate) fn latest(&self) -> StoreHeader {
        self.state().latest
    }
}

impl Checkpoints {
    //! Turns

    /// Waits for the turn to write the next checkpoint.
    pub(crate) fn turn(&self) -> impl Future<Output = CheckpointTurn<'_>> + Send {
        poll_fn(move |context| {
            let mut state: MutexGuard<CheckpointsState> = self.state();
            if state.writing {
                state.waiters.add_waker(context.waker());
                return Poll::Pending;
            }
            state.writing = true;
            Poll::Ready(CheckpointTurn { checkpoints: self })
        })
    }
}

impl Checkpoints {
    //! Early Writes

    /// Takes the turn to write the next checkpoint, unless a task has it.
    pub(crate) fn try_turn(&self) -> Option<CheckpointTurn<'_>> {
        let mut state: MutexGuard<CheckpointsState> = self.state();
        if state.writing {
            return None;
        }
        state.writing = true;
        Some(CheckpointTurn { checkpoints: self })
    }
}

impl CheckpointTurn<'_> {
    //! Latest

    /// Gets the header of the latest checkpoint.
    pub(crate) fn header(&self) -> StoreHeader {
        self.checkpoints.state().latest
    }

    /// Makes the checkpoint with the `header` the latest one.
    pub(crate) fn replace(&self, header: StoreHeader) {
        self.checkpoints.state().latest = header;
    }
}

impl Drop for CheckpointTurn<'_> {
    fn drop(&mut self) {
        let waiters: Waiters = {
            let mut state: MutexGuard<CheckpointsState> = self.checkpoints.state();
            state.writing = false;
            state.waiters.take()
        };
        waiters.wake_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BlockId, LogPosition};
    use crate::store::suite::{WakeFlag, block_on};
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::{Context, Waker};

    /// Makes the header with the `number`.
    fn header(number: u64) -> StoreHeader {
        StoreHeader {
            number,
            sequence: number,
            root: BlockId::new(2),
            map: BlockId::new(3),
            log: LogPosition {
                segment: BlockId::new(3),
                block: 0,
                sequence: number,
            },
            salt: 0x5A17,
        }
    }

    #[test]
    fn turn_waits_for_the_one_before() {
        let checkpoints: Checkpoints = Checkpoints::new(header(0));
        let first: CheckpointTurn<'_> = block_on(checkpoints.turn());
        let mut second: Pin<&mut _> = pin!(checkpoints.turn());
        let flag: Arc<WakeFlag> = Arc::new(WakeFlag::default());
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        drop(first);
        assert!(flag.is_woken());
        assert!(second.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn drop_wakes_waiters_after_releasing_the_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::Wake;

        struct Reentrant {
            checkpoints: Arc<Checkpoints>,
            woken: AtomicBool,
        }

        impl Wake for Reentrant {
            fn wake(self: Arc<Self>) {
                let _ = self.checkpoints.latest();
                self.woken.store(true, Ordering::Release);
            }
        }

        let checkpoints: Arc<Checkpoints> = Arc::new(Checkpoints::new(header(0)));
        let first: CheckpointTurn<'_> = block_on(checkpoints.turn());
        let mut second: Pin<&mut _> = pin!(checkpoints.turn());
        let reentrant: Arc<Reentrant> = Arc::new(Reentrant {
            checkpoints: checkpoints.clone(),
            woken: AtomicBool::new(false),
        });
        let waker: Waker = Waker::from(reentrant.clone());
        let mut context: Context = Context::from_waker(&waker);
        assert!(second.as_mut().poll(&mut context).is_pending());
        drop(first);
        assert!(reentrant.woken.load(Ordering::Acquire));
    }

    #[test]
    fn replace_the_latest() {
        let checkpoints: Checkpoints = Checkpoints::new(header(0));
        let turn: CheckpointTurn<'_> = block_on(checkpoints.turn());
        assert_eq!(turn.header(), header(0));
        turn.replace(header(1));
        assert_eq!(turn.header(), header(1));
        drop(turn);
        assert_eq!(checkpoints.into_latest(), header(1));
    }
}
