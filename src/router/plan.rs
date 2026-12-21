use std::{cmp::Reverse, pin::pin};

use tokio::time::{Instant, timeout_at};

use super::{RouteKind, SlotGuard, candidates, pick};
use crate::{
    config::{Api, ApiKey, Backend, Model},
    live::Snapshot,
};

/// Finds local backends for one request, one after the other.
pub struct Plan<'a> {
    pub snapshot: &'a Snapshot,
    pub key: &'a ApiKey,
    pub model: &'a Model,
    pub api: Api,
    /// Backends that failed for this request.
    pub tried: Vec<String>,
    /// When to stop waiting for a slot.
    pub deadline: Instant,
}

pub struct Choice<'a> {
    pub backend: &'a Backend,
    pub slot: SlotGuard,
    pub route: RouteKind,
}

impl<'a> Plan<'a> {
    pub fn new(snapshot: &'a Snapshot, key: &'a ApiKey, model: &'a Model, api: Api) -> Self {
        Self {
            snapshot,
            key,
            model,
            api,
            tried: Vec::new(),
            deadline: Instant::now() + snapshot.config().routing.queue_wait(),
        }
    }

    /// Takes a slot on the best backend, waiting for one to become free if that is configured.
    pub async fn next(&self) -> Option<Choice<'a>> {
        let released = &self.snapshot.pools().released;
        loop {
            // Registered before looking, so that a release in between is not missed.
            let mut wake = pin!(released.notified());
            wake.as_mut().enable();
            if let Some(choice) = self.choose() {
                return Some(choice);
            }
            if !self.is_only_full() || timeout_at(self.deadline, wake).await.is_err() {
                return None;
            }
        }
    }

    fn choose(&self) -> Option<Choice<'a>> {
        self.models().into_iter().find_map(|(name, route)| {
            let (backend, slot) = pick(self.snapshot, name, self.api, &self.tried, &self.key.id)?;
            Some(Choice {
                backend,
                slot,
                route,
            })
        })
    }

    /// Whether some backend could serve the request once it has a free slot.
    pub fn is_only_full(&self) -> bool {
        self.models()
            .iter()
            .any(|(name, _)| !candidates(self.snapshot, name, self.api, &self.tried).is_empty())
    }

    /// The models that may serve the request, best first.
    fn models(&self) -> Vec<(&'a str, RouteKind)> {
        let config = self.snapshot.config();
        let mut models = vec![(self.model.name.as_str(), RouteKind::Primary)];
        if !config.routing.model_fallback || !self.key.allow_model_fallback {
            return models;
        }
        let mut fallback: Vec<&str> = if self.model.fallback_order.is_empty() {
            let others = config.models.iter().map(|m| m.name.as_str());
            others.filter(|name| *name != self.model.name).collect()
        } else {
            self.model
                .fallback_order
                .iter()
                .map(String::as_str)
                .collect()
        };
        fallback.retain(|name| self.key.allows(name));
        if self.model.fallback_order.is_empty() {
            fallback.sort_by_cached_key(|name| Reverse(self.free_slots(name)));
        }
        models.extend(
            fallback
                .into_iter()
                .map(|name| (name, RouteKind::ModelFallback)),
        );
        models
    }

    fn free_slots(&self, model: &str) -> u32 {
        candidates(self.snapshot, model, self.api, &self.tried)
            .iter()
            .map(|(_, pool)| pool.capacity().saturating_sub(pool.in_flight()))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::{
        config::{Config, testing::config},
        router::Pools,
    };

    fn snapshot(edit: impl FnOnce(&mut Config)) -> Snapshot {
        let mut config = config();
        // A third model, on one large backend.
        let mut model = config.models[1].clone();
        model.name = "model-c".into();
        config.models.push(model);
        let mut backend = config.backends[2].clone();
        backend.id = "c1".into();
        backend.model = "model-c".into();
        backend.slots = 5;
        config.backends.push(backend);
        edit(&mut config);
        Snapshot::for_test(config, &Arc::new(Pools::default()))
    }

    fn plan<'a>(snapshot: &'a Snapshot, model: &str) -> Plan<'a> {
        let key = &snapshot.config().api_keys[0];
        Plan::new(snapshot, key, snapshot.model(model).unwrap(), Api::OpenAi)
    }

    fn take(snapshot: &Snapshot, model: &str, slots: usize) -> Vec<SlotGuard> {
        (0..slots)
            .map(|_| pick(snapshot, model, Api::OpenAi, &[], "laptop").unwrap().1)
            .collect()
    }

    /// Where a request for `model` goes, if anywhere.
    async fn route(snapshot: &Snapshot, model: &str) -> Option<(String, RouteKind)> {
        let choice = plan(snapshot, model).next().await?;
        Some((choice.backend.id.clone(), choice.route))
    }

    fn to(id: &str, route: RouteKind) -> (String, RouteKind) {
        (id.to_owned(), route)
    }

    #[tokio::test]
    async fn follows_the_fallback_order_only_when_the_model_is_full() {
        // model-a falls back to model-b, although model-c has more free slots.
        let snapshot = snapshot(|_| {});
        assert_eq!(
            route(&snapshot, "model-a").await.unwrap(),
            to("a1", RouteKind::Primary)
        );
        let _a = take(&snapshot, "model-a", 6);
        assert_eq!(
            route(&snapshot, "model-a").await.unwrap(),
            to("b1", RouteKind::ModelFallback)
        );
        let _b = take(&snapshot, "model-b", 4);
        // model-c is not in the list.
        assert_eq!(route(&snapshot, "model-a").await, None);
    }

    #[tokio::test]
    async fn without_an_order_the_model_with_most_free_slots_is_next() {
        let snapshot = snapshot(|c| c.models[0].fallback_order.clear());
        let _a = take(&snapshot, "model-a", 6);
        assert_eq!(
            route(&snapshot, "model-a").await.unwrap(),
            to("c1", RouteKind::ModelFallback)
        );
        let _c = take(&snapshot, "model-c", 2);
        assert_eq!(
            route(&snapshot, "model-a").await.unwrap(),
            to("b1", RouteKind::ModelFallback)
        );
    }

    #[tokio::test]
    async fn a_model_without_healthy_backends_falls_back() {
        let snapshot = snapshot(|c| {
            c.backends[0].enabled = false;
            c.backends[1].enabled = false;
        });
        assert_eq!(
            route(&snapshot, "model-a").await.unwrap(),
            to("b1", RouteKind::ModelFallback)
        );
    }

    #[tokio::test]
    async fn fallback_needs_both_switches_and_the_permission() {
        let edits: [fn(&mut Config); 3] = [
            |c| c.routing.model_fallback = false,
            |c| c.api_keys[0].allow_model_fallback = false,
            |c| c.api_keys[0].models = vec!["model-a".into(), "model-c".into()],
        ];
        for edit in edits {
            let snapshot = snapshot(edit);
            let _a = take(&snapshot, "model-a", 6);
            assert_eq!(route(&snapshot, "model-a").await, None);
        }
    }

    #[tokio::test]
    async fn waits_for_a_slot_that_becomes_free() {
        let snapshot = Arc::new(snapshot(|c| {
            c.routing.model_fallback = false;
            c.routing.queue_wait_ms = 10_000;
        }));
        let slots = take(&snapshot, "model-a", 6);
        let waiting = tokio::spawn({
            let snapshot = Arc::clone(&snapshot);
            async move { route(&snapshot, "model-a").await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        drop(slots);
        let (_, kind) = waiting.await.unwrap().unwrap();
        assert_eq!(kind, RouteKind::Primary);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_waiting_at_the_deadline_or_when_waiting_is_pointless() {
        let full = snapshot(|c| {
            c.routing.model_fallback = false;
            c.routing.queue_wait_ms = 300;
        });
        let _slots = take(&full, "model-b", 4);
        let start = Instant::now();
        assert_eq!(route(&full, "model-b").await, None);
        assert_eq!(start.elapsed().as_millis(), 300);

        let disabled = snapshot(|c| {
            c.routing.queue_wait_ms = 300;
            c.backends.iter_mut().for_each(|b| b.enabled = false);
        });
        let start = Instant::now();
        assert_eq!(route(&disabled, "model-b").await, None);
        assert_eq!(start.elapsed().as_millis(), 0);
    }
}
