use crate::Error;

/// Something that gets keys.
pub trait Get: Sync {
    /// Gets the value of the `key` into the `value` buffer, and gives whether the key exists.
    ///
    /// # Note
    /// - The buffer is replaced, and its allocation is reused. A missing key leaves it empty.
    fn get_into(
        &self,
        key: &[u8],
        value: &mut Vec<u8>,
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Gets the value of the `key`.
    ///
    /// # Note
    /// - The value is a new allocation. See [Get::get_into].
    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send {
        async move {
            let mut value: Vec<u8> = Vec::default();
            let exists: bool = self.get_into(key, &mut value).await?;
            Ok(exists.then_some(value))
        }
    }
}
