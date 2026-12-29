use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use super::{Claim, EndpointKind, Pool, SlotGuard};
use crate::{
    config::{Api, Backend, Engine},
    live::Snapshot,
};

/// Takes a slot for an API key on the least loaded backend that serves `model` in the format `api`.
///
/// Backends in `tried` already failed for this request. `sessions` is the number of sessions per
/// backend, which decides between equally loaded ones; leave it empty when they do not matter.
pub fn pick<'a>(
    snapshot: &'a Snapshot,
    model: &str,
    api: Api,
    endpoint: EndpointKind,
    tried: &[String],
    claim: Claim<'_>,
    sessions: &HashMap<String, u32>,
) -> Option<(&'a Backend, SlotGuard)> {
    sorted(snapshot, model, api, endpoint, tried, sessions)
        .into_iter()
        .find_map(|(backend, pool)| Some((backend, pool.try_acquire(claim, model)?)))
}

/// Whether the backend takes requests to this endpoint, if need be translated ones.
pub fn takes(backend: &Backend, api: Api, endpoint: EndpointKind) -> bool {
    backend.serves(api) || (endpoint == EndpointKind::Responses && backend.emulates_responses())
}

/// The backends that could serve a request, in the order of the config, whether or not a slot is
/// free.
pub fn usable<'a>(
    snapshot: &'a Snapshot,
    model: &str,
    api: Api,
    endpoint: EndpointKind,
    tried: &[String],
) -> impl Iterator<Item = (&'a Backend, &'a Arc<Pool>)> {
    snapshot.backends().filter(move |(backend, pool)| {
        backend.enabled
            && !pool.health.is_down()
            && backend.model == model
            && takes(backend, api, endpoint)
            && (endpoint != EndpointKind::Completions || backend.engine.has_completions())
            && !tried.contains(&backend.id)
    })
}

/// The [`usable`] backends, least loaded first. Those that do not know the format themselves come
/// last.
///
/// Load is relative to the backend's size, so that requests spread over the machines instead of
/// filling one first.
pub fn candidates<'a>(
    snapshot: &'a Snapshot,
    model: &str,
    api: Api,
    endpoint: EndpointKind,
    tried: &[String],
) -> Vec<(&'a Backend, &'a Arc<Pool>)> {
    sorted(snapshot, model, api, endpoint, tried, &HashMap::new())
}

fn sorted<'a>(
    snapshot: &'a Snapshot,
    model: &str,
    api: Api,
    endpoint: EndpointKind,
    tried: &[String],
    sessions: &HashMap<String, u32>,
) -> Vec<(&'a Backend, &'a Arc<Pool>)> {
    let mut candidates: Vec<_> = usable(snapshot, model, api, endpoint, tried).collect();
    if !candidates.is_empty() {
        // The sort is stable, so among equals the order that the cursor rotated decides.
        let start = snapshot.pools().cursor.fetch_add(1, Ordering::Relaxed) % candidates.len();
        candidates.rotate_left(start);
        candidates.sort_by_cached_key(|(_, pool)| {
            Load::of(pool, sessions.get(&pool.id).copied().unwrap_or_default())
        });
        // Workflows and translated chats are a stand-in for engines that know the format themselves.
        if api != Api::ComfyUi {
            candidates.sort_by_key(|(backend, _)| {
                backend.engine == Engine::ComfyUi || !backend.serves(api)
            });
        }
    }
    candidates
}

/// Orders by `used / capacity`, then by `sessions / capacity`, then by most free slots.
#[derive(PartialEq, Eq)]
struct Load {
    used: u64,
    sessions: u64,
    capacity: u64,
}

impl Load {
    fn of(pool: &Pool, sessions: u32) -> Self {
        Self {
            used: pool.in_flight().into(),
            sessions: sessions.into(),
            capacity: pool.capacity().into(),
        }
    }
}

impl Ord for Load {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Cross-multiplied, to compare the ratios exactly.
        (self.used * other.capacity)
            .cmp(&(other.used * self.capacity))
            .then((self.sessions * other.capacity).cmp(&(other.sessions * self.capacity)))
            // At the same ratios, the larger backend has more free slots.
            .then(other.capacity.cmp(&self.capacity))
    }
}

impl PartialOrd for Load {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Config, testing::config},
        router::{Pools, claim},
    };

    fn snapshot(edit: impl FnOnce(&mut Config)) -> Snapshot {
        let mut config = config();
        edit(&mut config);
        Snapshot::for_test(config, &Arc::new(Pools::default()))
    }

    /// Ids in the order they are picked while every request keeps running.
    fn fill(snapshot: &Snapshot, model: &str) -> Vec<String> {
        std::iter::repeat_with(|| {
            pick(
                snapshot,
                model,
                Api::OpenAi,
                EndpointKind::ChatCompletions,
                &[],
                claim("laptop", None),
                &HashMap::new(),
            )
        })
        .map_while(|picked| picked)
        .map(|(backend, guard)| {
            std::mem::forget(guard);
            backend.id.clone()
        })
        .collect()
    }

    #[test]
    fn spreads_requests_by_relative_load() {
        // a1 has 4 slots, a2 has 2.
        let snapshot = snapshot(|_| {});
        for _ in 0..2 {
            // From any position of the cursor.
            let guards: Vec<_> = (0..6)
                .map(|_| {
                    pick(
                        &snapshot,
                        "model-a",
                        Api::OpenAi,
                        EndpointKind::ChatCompletions,
                        &[],
                        claim("laptop", None),
                        &HashMap::new(),
                    )
                    .unwrap()
                })
                .collect();
            let ids: Vec<_> = guards.iter().map(|(b, _)| b.id.as_str()).collect();
            assert_eq!(ids, ["a1", "a2", "a1", "a1", "a2", "a1"]);
            assert!(
                pick(
                    &snapshot,
                    "model-a",
                    Api::OpenAi,
                    EndpointKind::ChatCompletions,
                    &[],
                    claim("laptop", None),
                    &HashMap::new()
                )
                .is_none()
            );
        }
    }

    #[test]
    fn takes_turns_between_equal_idle_backends() {
        let snapshot = snapshot(|c| c.backends[1].slots = 4);
        let ids: Vec<_> = (0..4)
            .map(|_| {
                pick(
                    &snapshot,
                    "model-a",
                    Api::OpenAi,
                    EndpointKind::ChatCompletions,
                    &[],
                    claim("laptop", None),
                    &HashMap::new(),
                )
                .unwrap()
                .0
                .id
                .as_str()
            })
            .collect();
        assert_eq!(ids, ["a1", "a2", "a1", "a2"]);
    }

    #[test]
    fn skips_backends_that_cannot_serve_the_request() {
        let snapshot = snapshot(|c| {
            c.backends[0].enabled = false;
            c.backends[1].api = vec![Api::Anthropic];
        });
        assert!(
            pick(
                &snapshot,
                "model-a",
                Api::OpenAi,
                EndpointKind::ChatCompletions,
                &[],
                claim("laptop", None),
                &HashMap::new()
            )
            .is_none()
        );
        assert!(
            pick(
                &snapshot,
                "model-a",
                Api::Anthropic,
                EndpointKind::Messages,
                &["a2".into()],
                claim("laptop", None),
                &HashMap::new(),
            )
            .is_none()
        );
        assert_eq!(
            pick(
                &snapshot,
                "model-a",
                Api::Anthropic,
                EndpointKind::Messages,
                &[],
                claim("laptop", None),
                &HashMap::new()
            )
            .unwrap()
            .0
            .id,
            "a2"
        );
        assert!(
            pick(
                &snapshot,
                "nope",
                Api::OpenAi,
                EndpointKind::ChatCompletions,
                &[],
                claim("laptop", None),
                &HashMap::new()
            )
            .is_none()
        );
        assert_eq!(fill(&snapshot, "model-b"), ["b1"; 4]);
    }

    #[test]
    fn some_engines_do_not_serve_raw_completions() {
        for engine in [Engine::Strata, Engine::QEngine] {
            let snapshot = snapshot(|c| {
                for backend in &mut c.backends {
                    backend.engine = engine;
                }
            });
            assert!(
                pick(
                    &snapshot,
                    "model-a",
                    Api::OpenAi,
                    EndpointKind::Completions,
                    &[],
                    claim("laptop", None),
                    &HashMap::new(),
                )
                .is_none()
            );
            assert!(
                pick(
                    &snapshot,
                    "model-a",
                    Api::OpenAi,
                    EndpointKind::ChatCompletions,
                    &[],
                    claim("laptop", None),
                    &HashMap::new(),
                )
                .is_some()
            );
        }
    }

    #[test]
    fn responses_prefer_backends_that_know_them() {
        let picked = |snapshot: &Snapshot, endpoint| {
            let picks = std::iter::repeat_with(|| {
                pick(
                    snapshot,
                    "model-a",
                    Api::Responses,
                    endpoint,
                    &[],
                    claim("laptop", None),
                    &HashMap::new(),
                )
            });
            // The slots stay taken.
            let picks: Vec<_> = picks.map_while(|picked| picked).collect();
            let ids = picks.iter().map(|(backend, _)| backend.id.clone());
            ids.collect::<Vec<_>>()
        };
        // a1 has 4 slots, a2 has 2.
        let chats = snapshot(|_| {});
        assert_eq!(picked(&chats, EndpointKind::Responses).len(), 6);
        let mixed = snapshot(|c| c.backends[1].api.push(Api::Responses));
        assert_eq!(
            picked(&mixed, EndpointKind::Responses),
            ["a2", "a2", "a1", "a1", "a1", "a1"]
        );
        // Only creating a response can be translated.
        let mixed = snapshot(|c| c.backends[1].api.push(Api::Responses));
        assert_eq!(picked(&mixed, EndpointKind::ResponsesCompact), ["a2", "a2"]);
        let others = snapshot(|c| {
            c.backends[0].api = vec![Api::Anthropic];
            c.backends[1].api = vec![Api::Images];
        });
        assert_eq!(picked(&others, EndpointKind::Responses), [""; 0]);
    }

    #[test]
    fn sessions_decide_between_equally_loaded_backends() {
        let snapshot = snapshot(|_| {});
        let first = |sessions: [(&str, u32); 2]| {
            let sessions = sessions.map(|(id, n)| (id.to_owned(), n)).into();
            pick(
                &snapshot,
                "model-a",
                Api::OpenAi,
                EndpointKind::ChatCompletions,
                &[],
                claim("laptop", None),
                &sessions,
            )
            .unwrap()
            .0
            .id
            .as_str()
        };
        // a1 has 4 slots, a2 has 2.
        assert_eq!(first([("a1", 1), ("a2", 0)]), "a2");
        assert_eq!(first([("a1", 1), ("a2", 1)]), "a1");
        assert_eq!(first([("a1", 2), ("a2", 1)]), "a1");
        assert_eq!(first([("a1", 3), ("a2", 1)]), "a2");
    }
}
