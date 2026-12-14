use crate::Error;

/// Something that deletes keys.
pub trait Delete: Sync {
    /// Deletes the `key`.
    fn delete(&self, key: &[u8]) -> impl Future<Output = Result<(), Error>> + Send;

    /// Deletes every key in `keys`.
    ///
    /// # Note
    /// - On a [Store](crate::Store), all deletes commit atomically in one transaction.
    fn delete_many(&self, keys: &[&[u8]]) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
            for key in keys {
                self.delete(key).await?;
            }
            Ok(())
        }
    }
}
