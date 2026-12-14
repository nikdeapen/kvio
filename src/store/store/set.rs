use crate::Error;

/// Something that sets keys.
pub trait Set: Sync {
    /// Sets the `value` of the `key`.
    fn set(&self, key: &[u8], value: &[u8]) -> impl Future<Output = Result<(), Error>> + Send;

    /// Sets every `(key, value)` pair in `entries`.
    ///
    /// # Note
    /// - On a [Store](crate::Store), all writes commit atomically in one transaction.
    fn set_many(
        &self,
        entries: &[(&[u8], &[u8])],
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
            for (key, value) in entries {
                self.set(key, value).await?;
            }
            Ok(())
        }
    }
}
