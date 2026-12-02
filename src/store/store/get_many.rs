use crate::Error;

/// Something that gets many keys.
pub trait GetMany: Sync {
    /// Gets the value of each of the `keys` into the `values` buffer.
    ///
    /// # Note
    /// - The values are in the order of the `keys`. A missing key has no value.
    /// - The buffer is replaced, and its allocations are reused.
    fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Gets the value of each of the `keys`.
    ///
    /// # Note
    /// - The values are in the order of the `keys`.
    /// - The values are new allocations. See [GetMany::get_many_into].
    fn get_many(
        &self,
        keys: &[&[u8]],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, Error>> + Send {
        async move {
            let mut values: Vec<Option<Vec<u8>>> = Vec::default();
            self.get_many_into(keys, &mut values).await?;
            Ok(values)
        }
    }
}
