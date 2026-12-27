//! Query selection, traversal, caching, and safe mutation.
//!
//! [`QuerySpec`] selects entities by component presence, tags, exact IDs, or changes.
//! [`Query1`] and [`Query2`] yield matching rows. For repeated traversals, [`PreparedQuery1`]
//! and [`PreparedQuery2`] reuse a plan and optionally retain entity IDs via [`QueryPolicy`].
//!
//! [`QueryWindow`] bounds `added` and `changed` filters for each execution. A [`QueryCursor`]
//! tracks that window across runs. Use [`QueryEffects`] to defer structural changes during traversal.

mod cache;
mod cursor;
mod effects;
#[allow(dead_code)]
mod entity;
mod error;
mod exact_id;
mod iter;
#[allow(dead_code)]
mod params;
mod prepared;
mod spec;

pub(crate) use cache::{QueryCache, QueryResultCache};
pub use cursor::QueryCursor;
pub use effects::{QueryCommands, QueryEffects};
#[allow(unused_imports)]
pub(crate) use entity::{EntityRef, QueryEntities, QueryIds};
pub use error::QueryError;
pub use exact_id::ExactIdPolicy;
pub(crate) use iter::{KnownRows, Reading};
pub use iter::{Query1, Query2};
pub(crate) use params::QueryParams;
pub(crate) use prepared::{decode_delta_row, encode_delta_row};
pub use prepared::{PreparedQuery1, PreparedQuery2, QueryPolicy, QueryWindow};
pub use spec::QuerySpec;
