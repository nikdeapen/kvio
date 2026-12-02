use crate::{Exists, Get, GetMany};

/// Something with every read operation.
///
/// # Note
/// - It is an alias. Everything with these operations is a [Read].
pub trait Read: Get + GetMany + Exists {}

impl<T: Get + GetMany + Exists> Read for T {}
