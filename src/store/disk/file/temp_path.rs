use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A path for a test's file.
///
/// # Note
/// - No other [TempPath] of any process has the same path.
/// - The file is removed when this is dropped. A store that has the file open keeps it until then.
#[derive(Debug)]
pub(crate) struct TempPath {
    path: PathBuf,
}

impl TempPath {
    //! Construction

    /// Creates the [TempPath] with no file at it. The `name` shows in the path.
    pub(crate) fn new(name: &str) -> Self {
        static COUNT: AtomicU64 = AtomicU64::new(0);

        let count: u64 = COUNT.fetch_add(1, Ordering::Relaxed);
        let file_name: String = format!("kvio-{}-{count}-{name}", std::process::id());
        let path: PathBuf = std::env::temp_dir().join(file_name);
        let _ = std::fs::remove_file(&path);
        Self { path }
    }
}

impl TempPath {
    //! Properties

    /// Gets the path.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
