use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
    pin::pin,
    sync::Arc,
    time::Duration,
};

use tokio::time::{Instant, timeout_at};

use super::{EndpointKind, Pool, RouteKind, Session, SlotGuard, candidates, pick, takes, usable};
use crate::{
    config::{Api, ApiKey, Backend, Config, Modality, Model, Purpose},
    error::ApiError,
    live::Snapshot,
};

/// While waiting for a slot of one backend, how often to check that it is still up.
const HOME_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// What a backend must be able to take and make for a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Needs {
    pub input: BTreeSet<Modality>,
    pub output: BTreeSet<Modality>,
    /// Whether a picture is to be changed.
    pub is_edit: bool,
}

impl Needs {
    fn met_by(&self, config: &Config, backend: &Backend) -> bool {
        let is_prepared = if self.is_edit {
            backend.edits()
        } else {
            let made = [
                (Modality::Image, Purpose::Generations),
                (Modality::Video, Purpose::Videos),
            ];
            made.into_iter()
                .all(|(kind, p)| !self.output.contains(&kind) || backend.is_prepared_for(p))
        };
        is_prepared
            && self.input.is_subset(&config.inputs(backend))
            && self.output.is_subset(&config.outputs(backend))
    }
}

/// Finds local backends for one request, one after the other.
pub struct Plan<'a> {
    pub snapshot: &'a Snapshot,
    pub key: &'a ApiKey,
    pub model: &'a Model,
    pub api: Api,
    pub endpoint: EndpointKind,
    /// Backends that failed for this request.
    pub tried: Vec<String>,
    needs: Needs,
    /// Backends whose tags do not meet the needs.
    incapable: Vec<String>,
    /// Why the request cannot be translated for backends without the Responses API.
    untranslatable: Option<String>,
    /// When to stop waiting for a slot.
    pub deadline: Instant,
    session: Option<Session>,
    /// A stateful continuation must stay on the backend that owns its history.
    pinned: Option<String>,
    /// When to stop waiting for a slot on the session's own backend.
    home_deadline: Instant,
}

pub struct Choice<'a> {
    pub backend: &'a Backend,
    pub slot: SlotGuard,
    pub route: RouteKind,
}

impl<'a> Plan<'a> {
    /// `session` is the client's id of the conversation, if it sent one.
    pub fn new(
        snapshot: &'a Snapshot,
        key: &'a ApiKey,
        model: &'a Model,
        api: Api,
        endpoint: EndpointKind,
        session: Option<&str>,
    ) -> Self {
        let (routing, now) = (&snapshot.config().routing, Instant::now());
        let session = session
            .filter(|_| routing.session_affinity)
            .map(|id| Session {
                api_key_id: key.id.clone(),
                model: model.name.clone(),
                id: id.to_owned(),
            });
        Self {
            snapshot,
            key,
            model,
            api,
            endpoint,
            tried: Vec::new(),
            needs: Needs::default(),
            incapable: Vec::new(),
            untranslatable: None,
            deadline: now + routing.queue_wait(),
            session,
            pinned: None,
            home_deadline: now + routing.affinity_wait(),
        }
    }

    /// Leaves out the backends whose tags do not meet the needs of the request.
    pub fn requiring(mut self, needs: Needs) -> Self {
        let config = self.snapshot.config();
        self.incapable = self
            .snapshot
            .backends()
            .filter(|(backend, _)| !needs.met_by(config, backend))
            .map(|(backend, _)| backend.id.clone())
            .collect();
        self.needs = needs;
        self
    }

    /// Leaves out the backends that could only answer a translated request.
    pub fn without_emulation(mut self, reason: String) -> Self {
        let emulating = self
            .snapshot
            .backends()
            .filter(|(backend, _)| backend.emulates_responses())
            .map(|(backend, _)| backend.id.clone());
        self.incapable.extend(emulating);
        self.untranslatable = Some(reason);
        self
    }

    /// Leaves out a backend that cannot do what the request asks for.
    pub fn leave_out(&mut self, backend: &Backend) {
        self.incapable.push(backend.id.clone());
    }

    /// Why no backend could ever serve the request, if its tags or its formats are the reason.
    pub fn unsupported(&self) -> Option<ApiError> {
        let (config, models) = (self.snapshot.config(), self.models());
        let mut serving: Vec<_> = self
            .snapshot
            .backends()
            .map(|(backend, _)| backend)
            .filter(|backend| {
                backend.enabled
                    && (backend.serves(self.api)
                        || (self.api == Api::Responses && backend.emulates_responses()))
                    && models.iter().any(|(name, _)| *name == backend.model)
                    && self.pinned.as_deref().is_none_or(|id| backend.id == id)
            })
            .collect();
        if self.api == Api::Responses
            && !serving.is_empty()
            && !serving.iter().any(|backend| backend.serves(self.api))
        {
            if self.endpoint != EndpointKind::Responses {
                return Some(ApiError::no_responses_operation(&self.model.name));
            }
            if let Some(reason) = &self.untranslatable {
                return Some(ApiError::BadRequest(format!(
                    "the backends of {:?} have no Responses API of their own, and {reason}",
                    self.model.name
                )));
            }
        }
        serving.retain(|backend| takes(backend, self.api, self.endpoint));
        if serving.is_empty() || serving.iter().any(|b| self.needs.met_by(config, b)) {
            return None;
        }
        let input = self
            .needs
            .input
            .iter()
            .find(|m| !serving.iter().any(|b| config.inputs(b).contains(m)));
        let output = self
            .needs
            .output
            .iter()
            .find(|m| !serving.iter().any(|b| config.outputs(b).contains(m)));
        let none_edits = self.needs.is_edit && !serving.iter().any(|b| b.edits());
        let what = match (input, output) {
            _ if none_edits => "edits pictures".to_owned(),
            (Some(m), _) => format!("accepts {} input", m.as_str()),
            (None, Some(m)) => format!("makes {} output", m.as_str()),
            (None, None) => "handles this combination of content".to_owned(),
        };
        Some(ApiError::BadRequest(format!(
            "no backend of {:?} {what}",
            self.model.name
        )))
    }

    /// The backends not to choose: those that failed and those that are incapable.
    fn skipped(&self) -> Vec<String> {
        [&self.tried[..], &self.incapable[..]].concat()
    }

    /// Restricts this plan to one backend, without model fallback or session affinity.
    pub fn with_pinned_backend(mut self, backend_id: impl Into<String>) -> Self {
        self.pinned = Some(backend_id.into());
        self.session = None;
        self
    }

    /// Lets a pinned plan wait for its backend as long as a session does, for callers which would
    /// otherwise leave it.
    pub fn waiting_like_a_session(mut self) -> Self {
        self.deadline = self.deadline.max(self.home_deadline);
        self
    }

    /// Takes a slot on the session's own backend or else on the best one, waiting for one to become
    /// free if that is configured.
    pub async fn next(&self) -> Option<Choice<'a>> {
        if let Some(backend_id) = &self.pinned {
            return self.at_pinned(backend_id).await;
        }
        if let Some(session) = &self.session
            && let Some(choice) = self.at_home(session).await
        {
            return Some(choice);
        }
        let released = &self.snapshot.pools().released;
        loop {
            // Registered before looking, so that a release in between is not missed.
            let mut wake = pin!(released.notified());
            wake.as_mut().enable();
            // The home backend still wins over the least loaded one while
            // waiting, even after the affinity wait has run out.
            if let Some(session) = &self.session
                && let Some(choice) = self.at_home_once(session)
            {
                return Some(choice);
            }
            if let Some(choice) = self.choose() {
                return Some(choice);
            }
            if !self.is_only_full() || timeout_at(self.deadline, wake).await.is_err() {
                return None;
            }
        }
    }

    /// Takes a slot on a stateful response's owning backend, waiting while it is full.
    async fn at_pinned(&self, backend_id: &str) -> Option<Choice<'a>> {
        let pools = self.snapshot.pools();
        loop {
            let mut wake = pin!(pools.released.notified());
            wake.as_mut().enable();
            let (backend, pool) = self
                .usable()
                .find(|(backend, _)| backend.id == backend_id)?;
            if let Some(slot) = pool.try_acquire(self.key.into(), &self.model.name) {
                return Some(Choice {
                    backend,
                    slot,
                    route: RouteKind::Primary,
                });
            }
            if !self.is_only_full() {
                return None;
            }
            let now = Instant::now();
            if now >= self.deadline {
                return None;
            }
            // Health changes do not release slots, so poll while a pinned backend is full.
            let until = self.deadline.min(now + HOME_CHECK_INTERVAL);
            let _ = timeout_at(until, wake).await;
        }
    }

    /// Takes a slot on the session's backend without waiting, if one is free.
    fn at_home_once(&self, session: &Session) -> Option<Choice<'a>> {
        let pools = self.snapshot.pools();
        let home = pools.affinity.home(session, Instant::now())?;
        let (backend, pool) = self.usable().find(|(backend, _)| backend.id == home)?;
        let slot = pool.try_acquire(self.key.into(), &self.model.name)?;
        Some(Choice {
            backend,
            slot,
            route: RouteKind::Primary,
        })
    }

    /// Takes a slot on the backend the session belongs to, waiting for one while it is usable.
    async fn at_home(&self, session: &Session) -> Option<Choice<'a>> {
        let pools = self.snapshot.pools();
        let home = pools.affinity.home(session, Instant::now())?;
        loop {
            let mut wake = pin!(pools.released.notified());
            wake.as_mut().enable();
            let (backend, pool) = self.usable().find(|(backend, _)| backend.id == home)?;
            if let Some(slot) = pool.try_acquire(self.key.into(), &self.model.name) {
                return Some(Choice {
                    backend,
                    slot,
                    route: RouteKind::Primary,
                });
            }
            let now = Instant::now();
            if now >= self.home_deadline {
                return None;
            }
            // Nothing wakes us when the backend goes down.
            let until = self.home_deadline.min(now + HOME_CHECK_INTERVAL);
            let _ = timeout_at(until, wake).await;
        }
    }

    /// The backends of the requested model that could serve the request.
    fn usable(&self) -> impl Iterator<Item = (&'a Backend, &'a Arc<Pool>)> {
        usable(
            self.snapshot,
            &self.model.name,
            self.api,
            self.endpoint,
            &self.skipped(),
        )
        .collect::<Vec<_>>()
        .into_iter()
        .filter(|(backend, _)| self.pinned.as_deref().is_none_or(|id| backend.id == id))
    }

    fn choose(&self) -> Option<Choice<'a>> {
        let affinity = &self.snapshot.pools().affinity;
        let sessions = if self.session.is_some() {
            affinity.sessions(Instant::now())
        } else {
            HashMap::new()
        };
        self.models().into_iter().find_map(|(name, route)| {
            let (backend, slot) = pick(
                self.snapshot,
                name,
                self.api,
                self.endpoint,
                &self.skipped(),
                self.key.into(),
                &sessions,
            )?;
            // Another model is only a stand-in, so the session does not move there.
            if let Some(session) = &self.session
                && route == RouteKind::Primary
            {
                let is_usable = |id: &str| self.usable().any(|(backend, _)| backend.id == id);
                affinity.settle(session, &backend.id, is_usable, Instant::now());
            }
            Some(Choice {
                backend,
                slot,
                route,
            })
        })
    }

    /// Whether some backend could serve the request once it has a free slot.
    pub fn is_only_full(&self) -> bool {
        if self.pinned.is_some() {
            return self.usable().next().is_some();
        }
        self.models().iter().any(|(name, _)| {
            !candidates(
                self.snapshot,
                name,
                self.api,
                self.endpoint,
                &self.skipped(),
            )
            .is_empty()
        })
    }

    /// The models that may serve the request, best first.
    fn models(&self) -> Vec<(&'a str, RouteKind)> {
        // Vectors of different models cannot be compared, so nothing stands in for one.
        if self.pinned.is_some() || self.api == Api::Embeddings {
            return vec![(self.model.name.as_str(), RouteKind::Primary)];
        }
        let config = self.snapshot.config();
        let mut models = vec![(self.model.name.as_str(), RouteKind::Primary)];
        if !config.routing.model_fallback || !self.key.may_fall_back() {
            return models;
        }
        // Sizes, steps and adapters fit one media model only, so another one has to be named.
        if self.api.is_media() && self.model.fallback_order.is_empty() {
            return models;
        }
        let mut fallback: Vec<&str> = if self.model.fallback_order.is_empty() {
            let others = self.snapshot.enabled_models().map(|m| m.name.as_str());
            others.filter(|name| *name != self.model.name).collect()
        } else {
            self.model
                .fallback_order
                .iter()
                .map(String::as_str)
                .collect()
        };
        fallback.retain(|name| self.key.allows(name) && self.snapshot.model_named(name).is_some());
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
        candidates(
            self.snapshot,
            model,
            self.api,
            self.endpoint,
            &self.skipped(),
        )
        .iter()
        .map(|(_, pool)| pool.capacity().saturating_sub(pool.in_flight()))
        .sum()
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

    fn plan<'a>(snapshot: &'a Snapshot, model: &str, session: Option<&str>) -> Plan<'a> {
        let key = &snapshot.config().api_keys[0];
        let model = snapshot.model(model).unwrap();
        Plan::new(
            snapshot,
            key,
            model,
            Api::OpenAi,
            EndpointKind::ChatCompletions,
            session,
        )
    }

    fn pinned<'a>(snapshot: &'a Snapshot, model: &str, backend: &str) -> Plan<'a> {
        plan(snapshot, model, None).with_pinned_backend(backend)
    }

    fn take(snapshot: &Snapshot, model: &str, slots: usize) -> Vec<SlotGuard> {
        (0..slots)
            .map(|_| {
                pick(
                    snapshot,
                    model,
                    Api::OpenAi,
                    EndpointKind::ChatCompletions,
                    &[],
                    claim("laptop", None),
                    &HashMap::new(),
                )
                .unwrap()
                .1
            })
            .collect()
    }

    /// Where a request for `model` goes, if anywhere.
    async fn route(snapshot: &Snapshot, model: &str) -> Option<(String, RouteKind)> {
        let choice = plan(snapshot, model, None).next().await?;
        Some((choice.backend.id.clone(), choice.route))
    }

    fn to(id: &str, route: RouteKind) -> (String, RouteKind) {
        (id.to_owned(), route)
    }

    #[tokio::test]
    async fn a_pinned_plan_does_not_fall_back_when_its_backend_is_unavailable() {
        let snapshot = snapshot(|config| config.routing.model_fallback = true);
        let key = &snapshot.config().api_keys[0];
        let model = snapshot.model("model-a").unwrap();
        let missing = Plan::new(
            &snapshot,
            key,
            model,
            Api::OpenAi,
            EndpointKind::ChatCompletions,
            None,
        )
        .with_pinned_backend("missing");
        assert!(missing.next().await.is_none());

        let pools = snapshot.pools().sync(snapshot.config());
        pools[0].health.set(&Err("down".into()));
        let down = Plan::new(
            &snapshot,
            key,
            model,
            Api::OpenAi,
            EndpointKind::ChatCompletions,
            None,
        )
        .with_pinned_backend("a1");
        assert!(down.next().await.is_none());
    }

    #[tokio::test]
    async fn a_full_pinned_backend_does_not_fall_back() {
        let snapshot = snapshot(|config| config.routing.model_fallback = true);
        let key = &snapshot.config().api_keys[0];
        let model = snapshot.model("model-a").unwrap();
        let pools = snapshot.pools().sync(snapshot.config());
        let guards: Vec<_> = (0..pools[0].capacity())
            .map(|_| {
                pools[0]
                    .try_acquire(claim(&key.id, None), &model.name)
                    .unwrap()
            })
            .collect();
        let plan = Plan::new(
            &snapshot,
            key,
            model,
            Api::OpenAi,
            EndpointKind::ChatCompletions,
            None,
        )
        .with_pinned_backend("a1");
        assert!(plan.next().await.is_none());
        drop(guards);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pinned_plan_can_wait_like_a_session() {
        let snapshot = snapshot(|c| {
            c.routing.affinity_wait_ms = 5000;
            c.backends[0].slots = 1;
        });
        let first = pinned(&snapshot, "model-a", "a1").next().await.unwrap();
        let started = Instant::now();
        let waiting = pinned(&snapshot, "model-a", "a1").waiting_like_a_session();
        assert!(waiting.next().await.is_none());
        assert_eq!(started.elapsed().as_secs(), 5);
        drop(first);
    }

    #[test]
    fn a_pinned_plan_excludes_other_backends_and_models() {
        let snapshot = snapshot(|config| config.routing.model_fallback = true);
        let key = &snapshot.config().api_keys[0];
        let model = snapshot.model("model-a").unwrap();
        let plan = Plan::new(
            &snapshot,
            key,
            model,
            Api::OpenAi,
            EndpointKind::ChatCompletions,
            None,
        )
        .with_pinned_backend("a1");
        assert!(plan.usable().all(|(backend, _)| backend.id == "a1"));
        assert_eq!(plan.models(), [("model-a", RouteKind::Primary)]);
    }

    #[tokio::test]
    async fn a_pinned_plan_respects_max_slots_even_when_its_backend_has_free_slots() {
        let snapshot = snapshot(|c| {
            c.routing.queue_wait_ms = 0;
            c.api_keys[0].max_slots = Some(1);
        });
        let first = pinned(&snapshot, "model-a", "a1").next().await.unwrap();
        assert_eq!(first.backend.id, "a1");
        // a1 still has free slots; only the key's limit can refuse the next one.
        let pools = snapshot.pools().sync(snapshot.config());
        assert_eq!((pools[0].in_flight(), pools[0].capacity()), (1, 4));
        assert!(pinned(&snapshot, "model-a", "a1").next().await.is_none());
        drop(first.slot);
        let again = pinned(&snapshot, "model-a", "a1").next().await.unwrap();
        assert_eq!(again.backend.id, "a1");
    }

    #[tokio::test]
    async fn a_pinned_plan_respects_max_slots_hit_on_another_backend() {
        let snapshot = snapshot(|c| {
            c.routing.queue_wait_ms = 0;
            c.api_keys[0].max_slots = Some(1);
        });
        // A slot held on b1 counts against the key, not just against a1.
        let first = plan(&snapshot, "model-b", None).next().await.unwrap();
        assert_eq!(first.backend.id, "b1");
        let pools = snapshot.pools().sync(snapshot.config());
        assert_eq!(pools[0].in_flight(), 0);
        assert!(pinned(&snapshot, "model-a", "a1").next().await.is_none());
        drop(first.slot);
        let again = pinned(&snapshot, "model-a", "a1").next().await.unwrap();
        assert_eq!(again.backend.id, "a1");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pinned_plan_waits_for_max_slots_until_the_deadline() {
        let snapshot = snapshot(|c| {
            c.routing.queue_wait_ms = 5000;
            c.api_keys[0].max_slots = Some(1);
        });
        let first = pinned(&snapshot, "model-a", "a1").next().await.unwrap();
        assert_eq!(first.backend.id, "a1");
        let start = Instant::now();
        assert!(pinned(&snapshot, "model-a", "a1").next().await.is_none());
        assert_eq!(start.elapsed().as_millis(), 5000);
        drop(first.slot);
        assert!(pinned(&snapshot, "model-a", "a1").next().await.is_some());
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
    async fn a_disabled_model_is_no_fallback() {
        for clear_order in [false, true] {
            let snapshot = snapshot(|c| {
                c.models[1].enabled = false;
                if clear_order {
                    c.models[0].fallback_order.clear();
                }
            });
            let _a = take(&snapshot, "model-a", 6);
            let next = route(&snapshot, "model-a").await;
            assert_eq!(
                next,
                clear_order.then(|| to("c1", RouteKind::ModelFallback))
            );
        }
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
    async fn a_key_max_slots_blocks_the_next_request_until_a_slot_frees() {
        let snapshot = snapshot(|c| {
            c.routing.model_fallback = false;
            c.api_keys[0].max_slots = Some(1);
        });
        let first = plan(&snapshot, "model-a", None).next().await.unwrap();
        assert!(plan(&snapshot, "model-a", None).next().await.is_none());
        drop(first.slot);
        assert!(plan(&snapshot, "model-a", None).next().await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_at_its_limit_waits_for_the_home_backend_like_a_full_one() {
        let snapshot = snapshot(|c| {
            c.routing.affinity_wait_ms = 5000;
            c.routing.queue_wait_ms = 0;
            c.api_keys[0].max_slots = Some(1);
        });
        let first = plan(&snapshot, "model-a", Some("s")).next().await.unwrap();
        assert_eq!(first.backend.id, "a1");
        let start = Instant::now();
        assert!(plan(&snapshot, "model-a", Some("s")).next().await.is_none());
        assert_eq!(start.elapsed().as_millis(), 5000);
        drop(first.slot);
        assert!(plan(&snapshot, "model-a", Some("s")).next().await.is_some());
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

    /// Takes a slot for a request of a session, and tells where.
    async fn turn(snapshot: &Snapshot, session: &str) -> Option<(String, SlotGuard)> {
        let choice = plan(snapshot, "model-a", Some(session)).next().await?;
        Some((choice.backend.id.clone(), choice.slot))
    }

    async fn target(snapshot: &Snapshot, session: &str) -> String {
        turn(snapshot, session).await.unwrap().0
    }

    /// Takes all slots of a1 for the session `s`.
    async fn fill_home(snapshot: &Snapshot) -> Vec<SlotGuard> {
        let mut slots = Vec::new();
        for _ in 0..4 {
            let (id, slot) = turn(snapshot, "s").await.unwrap();
            assert_eq!(id, "a1");
            slots.push(slot);
        }
        slots
    }

    fn set_down(snapshot: &Snapshot, id: &str, down: bool) {
        let (_, pool) = snapshot.backends().find(|(b, _)| b.id == id).unwrap();
        let result = if down { Err("test".to_owned()) } else { Ok(()) };
        pool.health.set(&result);
    }

    #[tokio::test]
    async fn a_session_stays_on_its_backend_although_another_is_less_loaded() {
        let snapshot = snapshot(|_| {});
        let (home, _first) = turn(&snapshot, "s").await.unwrap();
        assert_eq!(home, "a1");
        let (again, _second) = turn(&snapshot, "s").await.unwrap();
        assert_eq!(again, "a1");
        // Others go to the less loaded one.
        assert_eq!(route(&snapshot, "model-a").await.unwrap().0, "a2");
    }

    #[tokio::test]
    async fn new_sessions_spread_over_idle_backends_by_size() {
        let snapshot = snapshot(|_| {});
        let mut on_a1 = 0;
        for session in 0..12 {
            on_a1 += u32::from(target(&snapshot, &session.to_string()).await == "a1");
        }
        // a1 has 4 slots, a2 has 2.
        assert_eq!(on_a1, 8);
    }

    #[tokio::test]
    async fn without_affinity_a_session_goes_to_the_least_loaded_backend() {
        let snapshot = snapshot(|c| c.routing.session_affinity = false);
        let (first, _first) = turn(&snapshot, "s").await.unwrap();
        let (second, _second) = turn(&snapshot, "s").await.unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("a1", "a2"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_waits_for_its_backend_and_returns_after_an_overflow() {
        let snapshot = snapshot(|c| c.routing.affinity_wait_ms = 5000);
        let mut slots = fill_home(&snapshot).await;
        let start = Instant::now();
        let overflow = turn(&snapshot, "s").await.unwrap();
        assert_eq!(overflow.0, "a2");
        assert_eq!(start.elapsed().as_millis(), 5000);

        // A slot that becomes free in time is used at once.
        let start = Instant::now();
        let release = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(slots.pop());
        };
        let (next, ()) = tokio::join!(target(&snapshot, "s"), release);
        assert_eq!(next, "a1");
        assert_eq!(start.elapsed().as_millis(), 300);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_prefers_its_home_during_the_general_wait() {
        let snapshot = snapshot(|c| {
            c.routing.model_fallback = false;
            c.routing.affinity_wait_ms = 500;
            c.routing.queue_wait_ms = 10_000;
        });
        let mut home = fill_home(&snapshot).await;
        // Fill a2 as well, so the request has to wait in the general wait
        // once the affinity wait has run out.
        let mut other = take(&snapshot, "model-a", 2);
        let start = Instant::now();
        let release = async {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            // Free a slot on each backend at once. Least-loaded picking
            // would take a2 (1/2 used against 3/4), so only the home
            // check in the general wait lands this on a1.
            drop(home.pop());
            drop(other.pop());
        };
        let (next, ()) = tokio::join!(target(&snapshot, "s"), release);
        assert_eq!(next, "a1");
        assert_eq!(start.elapsed().as_millis(), 1000);
    }

    #[tokio::test]
    async fn a_session_moves_when_its_backend_is_down_and_stays_there() {
        let snapshot = snapshot(|_| {});
        assert_eq!(target(&snapshot, "s").await, "a1");
        set_down(&snapshot, "a1", true);
        assert_eq!(target(&snapshot, "s").await, "a2");
        set_down(&snapshot, "a1", false);
        assert_eq!(target(&snapshot, "s").await, "a2");
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_moves_when_its_backend_goes_down_while_it_waits() {
        let snapshot = snapshot(|_| {});
        let _slots = fill_home(&snapshot).await;
        let start = Instant::now();
        let fail = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            set_down(&snapshot, "a1", true);
        };
        let (next, ()) = tokio::join!(target(&snapshot, "s"), fail);
        assert_eq!(next, "a2");
        assert_eq!(start.elapsed().as_millis(), 2000);
    }

    #[tokio::test]
    async fn a_session_moves_when_its_backend_failed_for_the_request() {
        let snapshot = snapshot(|_| {});
        assert_eq!(target(&snapshot, "s").await, "a1");
        let mut plan = plan(&snapshot, "model-a", Some("s"));
        plan.tried.push("a1".into());
        assert_eq!(plan.next().await.unwrap().backend.id, "a2");
        assert_eq!(target(&snapshot, "s").await, "a2");
    }

    #[tokio::test]
    async fn a_session_survives_config_changes_unless_its_backend_is_gone() {
        let pools = Arc::new(Pools::default());
        let load = |edit: fn(&mut Config)| {
            let mut config = config();
            edit(&mut config);
            Snapshot::for_test(config, &pools)
        };
        assert_eq!(target(&load(|_| {}), "s").await, "a1");
        assert_eq!(target(&load(|c| c.backends[1].slots = 9), "s").await, "a1");
        let disabled = load(|c| c.backends[0].enabled = false);
        assert_eq!(target(&disabled, "s").await, "a2");
        let removed = load(|c| drop(c.backends.remove(1)));
        assert_eq!(target(&removed, "s").await, "a1");
    }

    #[tokio::test]
    async fn a_session_returns_from_another_model() {
        let snapshot = snapshot(|c| c.backends[1].enabled = false);
        assert_eq!(target(&snapshot, "s").await, "a1");
        set_down(&snapshot, "a1", true);
        assert_eq!(target(&snapshot, "s").await, "b1");
        let session = Session {
            api_key_id: "laptop".into(),
            model: "model-a".into(),
            id: "s".into(),
        };
        let home = || {
            let affinity = &snapshot.pools().affinity;
            affinity.home(&session, Instant::now()).unwrap()
        };
        assert_eq!(home(), "a1");
        set_down(&snapshot, "a1", false);
        assert_eq!(target(&snapshot, "s").await, "a1");
    }
}
