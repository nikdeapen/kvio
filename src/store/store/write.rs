use crate::{Delete, DeleteRange, Set, SetStamped};

/// Something with every write operation.
///
/// # Note
/// - It is an alias. Everything with these operations is a [Write].
pub trait Write: Set + SetStamped + Delete + DeleteRange {}

impl<T: Set + SetStamped + Delete + DeleteRange> Write for T {}
