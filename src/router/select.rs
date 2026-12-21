use std::sync::{Arc, atomic::Ordering};

use super::{Pool, SlotGuard};
use crate::{
    config::{Api, Backend},
    live::Snapshot,
};

/// Takes a slot for an API key on the least loaded backend that serves `model` in the format `api`.
///
/// Backends in `tried` already failed for this request.
pub fn pick<'a>(
    snapshot: &'a Snapshot,
    model: &str,
    api: Api,
    tried: &[String],
    api_key_id: &str,
) -> Option<(&'a Backend, SlotGuard)> {
    candidates(snapshot, model, api, tried)
        .into_iter()
        .find_map(|(backend, pool)| Some((backend, pool.try_acquire(api_key_id, model)?)))
}

/// The backends that could serve a request, least loaded first, whether or not a slot is free.
///
/// Load is relative to the backend's size, so that requests spread over the machines instead of
/// filling one first.
pub fn candidates<'a>(
    snapshot: &'a Snapshot,
    model: &str,
    api: Api,
    tried: &[String],
) -> Vec<(&'a Backend, &'a Arc<Pool>)> {
    let mut candidates: Vec<_> = snapshot
        .backends()
        .filter(|(backend, pool)| {
            backend.enabled
                && !pool.health.is_down()
                && backend.model == model
                && backend.api.contains(&api)
                && !tried.contains(&backend.id)
        })
        .collect();
    if !candidates.is_empty() {
        // The sort is stable, so among equals the order that the cursor rotated decides.
        let start = snapshot.pools().cursor.fetch_add(1, Ordering::Relaxed) % candidates.len();
        candidates.rotate_left(start);
        candidates.sort_by_cached_key(|(_, pool)| Load::of(pool));
    }
    candidates
}

/// Orders by `used / capacity`, then by most free slots.
#[derive(PartialEq, Eq)]
struct Load {
    used: u64,
    capacity: u64,
}

impl Load {
    fn of(pool: &Pool) -> Self {
        Self {
            used: pool.in_flight().into(),
            capacity: pool.capacity().into(),
        }
    }
}

impl Ord for Load {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Cross-multiplied, to compare the ratios exactly.
        (self.used * other.capacity)
            .cmp(&(other.used * self.capacity))
            // At the same ratio, the larger backend has more free slots.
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
        router::Pools,
    };

    fn snapshot(edit: impl FnOnce(&mut Config)) -> Snapshot {
        let mut config = config();
        edit(&mut config);
        Snapshot::for_test(config, &Arc::new(Pools::default()))
    }

    /// Ids in the order they are picked while every request keeps running.
    fn fill(snapshot: &Snapshot, model: &str) -> Vec<String> {
        std::iter::repeat_with(|| pick(snapshot, model, Api::OpenAi, &[], "laptop"))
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
                .map(|_| pick(&snapshot, "model-a", Api::OpenAi, &[], "laptop").unwrap())
                .collect();
            let ids: Vec<_> = guards.iter().map(|(b, _)| b.id.as_str()).collect();
            assert_eq!(ids, ["a1", "a2", "a1", "a1", "a2", "a1"]);
            assert!(pick(&snapshot, "model-a", Api::OpenAi, &[], "laptop").is_none());
        }
    }

    #[test]
    fn takes_turns_between_equal_idle_backends() {
        let snapshot = snapshot(|c| c.backends[1].slots = 4);
        let ids: Vec<_> = (0..4)
            .map(|_| {
                pick(&snapshot, "model-a", Api::OpenAi, &[], "laptop")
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
        assert!(pick(&snapshot, "model-a", Api::OpenAi, &[], "laptop").is_none());
        assert!(
            pick(
                &snapshot,
                "model-a",
                Api::Anthropic,
                &["a2".into()],
                "laptop"
            )
            .is_none()
        );
        assert_eq!(
            pick(&snapshot, "model-a", Api::Anthropic, &[], "laptop")
                .unwrap()
                .0
                .id,
            "a2"
        );
        assert!(pick(&snapshot, "nope", Api::OpenAi, &[], "laptop").is_none());
        assert_eq!(fill(&snapshot, "model-b"), ["b1"; 4]);
    }
}
