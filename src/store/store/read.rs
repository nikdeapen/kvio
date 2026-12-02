use crate::{CountRange, Exists, Get, GetMany, Scan, ScanKeys};

/// Something with every read operation.
///
/// # Note
/// - It is an alias. Everything with these operations is a [Read].
pub trait Read: Get + GetMany + Exists + Scan + ScanKeys + CountRange {}

impl<T: Get + GetMany + Exists + Scan + ScanKeys + CountRange> Read for T {}
