use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Temporary file path removed automatically on drop.
pub struct TempPath {
    path: PathBuf,
}

impl TempPath {
    /// Creates a unique path in the system temporary directory.
    pub fn new(name: &str) -> Self {
        Self::in_dir(&std::env::temp_dir(), name)
    }

    /// Creates a unique path in the `dir`.
    pub fn in_dir(dir: &Path, name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
        let file_name: String = format!("kvio-bench-{}-{id}-{name}", std::process::id());
        let path: PathBuf = dir.join(file_name);
        let _ = std::fs::remove_file(&path);
        Self { path }
    }

    /// Gets the path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
