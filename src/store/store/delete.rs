use crate::Error;

/// Something that deletes keys.
pub trait Delete {
    /// Deletes the `key`.
    fn delete(&self, key: &[u8]) -> impl Future<Output = Result<(), Error>> + Send;
}
