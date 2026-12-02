use crate::{Delete, Set};

/// Something with every write operation.
///
/// # Note
/// - It is an alias. Everything with these operations is a [Write].
pub trait Write: Set + Delete {}

impl<T: Set + Delete> Write for T {}
