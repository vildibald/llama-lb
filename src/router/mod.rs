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
pub use select::{candidates, pick, takes, usable};
#[cfg(test)]
pub use slots::claim;
pub use slots::{Card, Claim, Pool, Pools, SlotGuard};
pub use usage::{Holder, SlotNumbers, Usage};

use crate::config::Scope;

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
    Embeddings,
    Images,
    Videos,
    ComfyUi,
}

impl EndpointKind {
    /// What an API key needs for the endpoint.
    pub const fn scope(self) -> Scope {
        match self {
            Self::ChatCompletions | Self::Completions | Self::Messages | Self::CountTokens => {
                Scope::Chat
            }
            Self::Responses | Self::ResponsesInputTokens | Self::ResponsesCompact => {
                Scope::Responses
            }
            Self::Embeddings => Scope::Embeddings,
            Self::Images => Scope::Images,
            Self::Videos => Scope::Videos,
            Self::ComfyUi => Scope::ComfyUi,
        }
    }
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
