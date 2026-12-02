use crate::Error;

/// Something that checks whether keys exist.
pub trait Exists {
    /// Checks whether the `key` exists.
    fn exists(&self, key: &[u8]) -> impl Future<Output = Result<bool, Error>> + Send;
}
