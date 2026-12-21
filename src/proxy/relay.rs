//! Passes an answer on to the client while measuring it.

use axum::body::{Body, Bytes};
use futures::{Stream, StreamExt, stream};
use serde_json::Value;

use crate::{
    metrics::{Recording, Splitter, data},
    router::SlotGuard,
};

/// Answers that are not streamed are only read for their token counts, not beyond this size.
const MAX_WHOLE: usize = 32 << 20;

/// How the answer is read on its way.
pub enum Format {
    Events {
        splitter: Splitter,
        /// Drop the usage event, which the client did not ask for.
        hide_usage: bool,
    },
    Whole {
        collected: Vec<u8>,
        /// The latest chunk, held back until the next one or the end arrives. The server stops
        /// reading an answer when its announced length is reached, so the end has to be noticed
        /// before the last chunk is passed on.
        held: Bytes,
    },
}

impl Format {
    pub const fn whole() -> Self {
        Self::Whole {
            collected: Vec::new(),
            held: Bytes::new(),
        }
    }
}

/// Holds the slot until the answer is complete or the client is gone.
struct Relay<S> {
    upstream: S,
    format: Format,
    recording: Recording,
    _slot: Option<SlotGuard>,
}

pub fn body<S, E>(
    upstream: S,
    format: Format,
    recording: Recording,
    slot: Option<SlotGuard>,
) -> Body
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let relay = Relay {
        upstream,
        format,
        recording,
        _slot: slot,
    };
    Body::from_stream(stream::unfold(Some(relay), async |relay| {
        let mut relay = relay?;
        loop {
            match relay.upstream.next().await {
                Some(Ok(chunk)) => {
                    let out = relay.read(chunk);
                    // Part of an event: there is nothing to pass on yet.
                    if !out.is_empty() {
                        return Some((Ok(out), Some(relay)));
                    }
                }
                Some(Err(error)) => {
                    let reason = format!("{:#}", anyhow::Error::from(error));
                    tracing::warn!("answer cut off: {reason}");
                    relay.recording.finish(Some(format!("cut off: {reason}")));
                    // The error closes the connection, so the client can tell.
                    return Some((Err(std::io::Error::other(reason)), None));
                }
                None => {
                    let rest = relay.end();
                    relay.recording.finish(None);
                    return (!rest.is_empty()).then_some((Ok(rest), None));
                }
            }
        }
    }))
}

impl<S> Relay<S> {
    fn read(&mut self, chunk: Bytes) -> Bytes {
        match &mut self.format {
            Format::Whole { collected, held } => {
                if collected.len() + chunk.len() <= MAX_WHOLE {
                    collected.extend_from_slice(&chunk);
                }
                std::mem::replace(held, chunk)
            }
            Format::Events {
                splitter,
                hide_usage,
            } => {
                let mut out = Vec::new();
                for event in splitter.push(&chunk) {
                    let value = data(&event).and_then(|d| serde_json::from_str::<Value>(&d).ok());
                    if let Some(value) = value {
                        self.recording.meter.event(&value);
                        if *hide_usage && is_usage_event(&value) {
                            continue;
                        }
                    }
                    out.extend(event);
                }
                out.into()
            }
        }
    }

    fn end(&mut self) -> Bytes {
        match &mut self.format {
            Format::Whole { collected, held } => {
                if let Ok(answer) = serde_json::from_slice(collected) {
                    self.recording.meter.whole(&answer);
                }
                std::mem::take(held)
            }
            Format::Events { splitter, .. } => splitter.finish().into(),
        }
    }
}

/// The extra event of `include_usage`: it has token counts and no choices.
fn is_usage_event(event: &Value) -> bool {
    event["usage"].is_object() && event["choices"].as_array().is_some_and(Vec::is_empty)
}
