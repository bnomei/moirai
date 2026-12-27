//! Deferred structural mutation for idle worlds and non-render systems.
//!
//! [`Commands`] borrows the world's command queue. Operations apply after preflight
//! validation at schedule flush boundaries or an explicit [`World::flush`](crate::World::flush).

mod queue;

pub use queue::Commands;

pub(crate) use queue::{Batch, CommandOp, CommandQueue, ErasedComponentValue};
