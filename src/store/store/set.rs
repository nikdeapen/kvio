use crate::Error;

/// Something that sets keys.
pub trait Set {
    /// Sets the `value` of the `key`.
    fn set(&self, key: &[u8], value: &[u8]) -> impl Future<Output = Result<(), Error>> + Send;
}
