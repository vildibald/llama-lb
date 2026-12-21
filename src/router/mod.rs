//! Decides which backend serves a request.

mod select;
mod slots;

pub use select::pick;
pub use slots::{Pool, Pools, SlotGuard};
