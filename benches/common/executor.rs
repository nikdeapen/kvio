use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

/// Thread waker reused across polls to avoid per-operation allocation overhead.
struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl ThreadWaker {
    /// Parks until woken.
    fn park(&self) {
        while !self.woken.swap(false, Ordering::Acquire) {
            thread::park();
        }
    }
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Reusable single-thread future executor with minimal per-poll overhead.
pub struct Executor {
    thread_waker: Arc<ThreadWaker>,
    waker: Waker,
}

impl Executor {
    /// Creates an executor bound to the current thread.
    pub fn new() -> Self {
        let thread_waker: Arc<ThreadWaker> = Arc::new(ThreadWaker {
            thread: thread::current(),
            woken: AtomicBool::new(false),
        });
        let waker: Waker = Waker::from(thread_waker.clone());
        Self {
            thread_waker,
            waker,
        }
    }

    /// Polls `future` to completion on the current thread.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        let mut context: Context<'_> = Context::from_waker(&self.waker);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => self.thread_waker.park(),
            }
        }
    }
}
