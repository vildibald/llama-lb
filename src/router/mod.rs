//! Decides which backend serves a request.

mod affinity;
mod health;
mod plan;
mod select;
mod slots;
mod usage;

pub use affinity::{Affinity, Session};
#[cfg(test)]
pub use health::{Health, State};
pub use plan::{Choice, Needs, Plan};
pub use select::{candidates, pick, usable};
#[cfg(test)]
pub use slots::claim;
pub use slots::{Card, Claim, Pool, Pools, SlotGuard};
pub use usage::{Holder, SlotNumbers, Usage};

/// The client endpoint being routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    ChatCompletions,
    Completions,
    Responses,
    ResponsesInputTokens,
    ResponsesCompact,
    Messages,
    CountTokens,
    Images,
    Videos,
    ComfyUi,
}

/// How a request came to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    /// A backend of the requested model.
    Primary,
    /// A backend of another model, because the requested one had no free slot.
    ModelFallback,
    /// OpenRouter, because no local slot was free.
    OpenRouter,
}

impl RouteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::ModelFallback => "model_fallback",
            Self::OpenRouter => "openrouter",
        }
    }
}
