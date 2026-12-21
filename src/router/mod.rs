//! Decides which backend serves a request.

mod select;
mod slots;

pub use select::{candidates, pick};
pub use slots::{Pool, Pools, SlotGuard};

/// How a request came to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    /// A backend of the requested model.
    Primary,
}

impl RouteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
        }
    }
}
