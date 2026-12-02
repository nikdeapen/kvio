use crate::{Delete, DeleteRange, Set};

/// Something with every write operation.
///
/// # Note
/// - It is an alias. Everything with these operations is a [Write].
pub trait Write: Set + Delete + DeleteRange {}

impl<T: Set + Delete + DeleteRange> Write for T {}
