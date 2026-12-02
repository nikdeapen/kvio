/// A level of durability for a commit.
///
/// # Note
/// - Once a commit is durable, so is every commit before it.
/// - A commit that wrote nothing makes nothing durable. A [Store::sync](crate::Store::sync) makes
///   the commits before it durable.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug, Default)]
pub enum Durability {
    /// The commit is durable when it returns.
    #[default]
    Immediate,

    /// The commit can return before it is durable, so a crash can lose it.
    Deferred,
}
