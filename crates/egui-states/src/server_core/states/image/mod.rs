//! Image and ImageMulti, and what they share.

pub(crate) mod common;
pub(crate) mod multi;
pub(crate) mod single;

/// Only images can be refreshed on an active connection. The generation
/// belongs to the requesting session, even if a worker starts much later.
pub(crate) trait ImageSync: Send + Sync {
    fn generation(&self) -> Option<u64>;
    fn refresh(&self, generation: u64) -> Result<(), ()>;
}
