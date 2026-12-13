use crate::Error;

/// Something that sets keys stamped with the sequence number of their commit.
pub trait SetStamped {
    /// What setting a stamped key gives, such as the commit's sequence number on a store.
    type Output;

    /// Sets the `value` of the key made of the `prefix`, the sequence number of the commit, and
    /// the `suffix`.
    ///
    /// # Note
    /// - The sequence number is 8 bytes with the highest byte first, so the keys of a `prefix` are
    ///   in commit order.
    /// - Reads in the transaction don't see the key, since it isn't known until the commit.
    fn set_stamped(
        &self,
        prefix: &[u8],
        suffix: &[u8],
        value: &[u8],
    ) -> impl Future<Output = Result<Self::Output, Error>> + Send;
}
