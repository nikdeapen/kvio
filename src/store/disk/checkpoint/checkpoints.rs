use crate::disk::{Checkpoint, StoreHeader, Waiters};
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;

/// The latest checkpoint of a store, and the turns to write the next one.
///
/// # Note
/// - One task writes a checkpoint at a time. The others wait for their turn.
#[derive(Debug)]
pub(crate) struct Checkpoints {
    state: Mutex<CheckpointsState>,
}

/// The latest checkpoint of [Checkpoints], and its turns.
#[derive(Debug)]
struct CheckpointsState {
    /// The latest checkpoint.
    latest: Checkpoint,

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

    /// Creates the [Checkpoints] whose latest one is the `latest`.
    pub(crate) fn new(latest: Checkpoint) -> Self {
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

    /// Converts the checkpoints into the latest one.
    pub(crate) fn into_latest(self) -> Checkpoint {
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

impl CheckpointTurn<'_> {
    //! Latest

    /// Gets the header of the latest checkpoint.
    pub(crate) fn header(&self) -> StoreHeader {
        self.checkpoints.state().latest.header
    }

    /// Replaces the latest checkpoint with the `checkpoint`, and gives the one it replaced.
    pub(crate) fn replace(&self, checkpoint: Checkpoint) -> Checkpoint {
        std::mem::replace(&mut self.checkpoints.state().latest, checkpoint)
    }
}

impl Drop for CheckpointTurn<'_> {
    fn drop(&mut self) {
        let mut state: MutexGuard<CheckpointsState> = self.checkpoints.state();
        state.writing = false;
        state.waiters.wake_all();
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

    /// Makes the checkpoint whose header has the `number`.
    fn checkpoint(number: u64) -> Checkpoint {
        let header: StoreHeader = StoreHeader {
            number,
            sequence: number,
            image: BlockId::new(2),
            log: LogPosition {
                segment: BlockId::new(3),
                block: 0,
                sequence: number,
            },
            salt: 0x5A17,
        };
        Checkpoint {
            header,
            image: vec![BlockId::new(2)],
        }
    }

    #[test]
    fn turn_waits_for_the_one_before() {
        let checkpoints: Checkpoints = Checkpoints::new(checkpoint(0));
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
    fn replace_the_latest() {
        let checkpoints: Checkpoints = Checkpoints::new(checkpoint(0));
        let turn: CheckpointTurn<'_> = block_on(checkpoints.turn());
        assert_eq!(turn.header(), checkpoint(0).header);
        assert_eq!(turn.replace(checkpoint(1)).header, checkpoint(0).header);
        assert_eq!(turn.header(), checkpoint(1).header);
        drop(turn);
        assert_eq!(checkpoints.into_latest().header, checkpoint(1).header);
    }
}
