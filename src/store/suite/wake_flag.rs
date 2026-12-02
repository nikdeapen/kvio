use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Wake;

/// A waker that notes that it was woken.
#[derive(Debug, Default)]
pub(crate) struct WakeFlag {
    woken: AtomicBool,
}

impl WakeFlag {
    //! Properties

    /// Checks if it was woken.
    pub(crate) fn is_woken(&self) -> bool {
        self.woken.load(Ordering::Relaxed)
    }
}

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Relaxed);
    }
}
