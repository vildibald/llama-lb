//! Counting of the slots in use.
//!
//! llama-lb is the only client of the backends, so its own count is exact and the engines are never
//! asked.

use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
};

use serde_json::Value;
use tokio::sync::Notify;

use super::{Affinity, Holder, Usage, health::HealthCell};
use crate::{
    config::{ApiKey, Config, User},
    db::now_ms,
};

/// Who asks for a slot, and how many slots they may hold.
#[derive(Debug, Clone, Copy)]
pub struct Claim<'a> {
    pub api_key_id: &'a str,
    pub max_slots: Option<u32>,
    /// The id of the user who issued the key, and the limit for all their keys together.
    pub user: Option<(i64, Option<u32>)>,
}

impl<'a> From<&'a ApiKey> for Claim<'a> {
    fn from(key: &'a ApiKey) -> Self {
        let limit = |user: &User| user.limits().and_then(|limits| limits.max_slots);
        Self {
            api_key_id: &key.id,
            max_slots: key.max_slots,
            user: key.user.as_ref().map(|user| (user.id, limit(user))),
        }
    }
}

impl Claim<'_> {
    /// How many slots they may hold at most.
    pub fn limit(&self) -> Option<u32> {
        let limits = [self.max_slots, self.user.and_then(|(_, limit)| limit)];
        limits.into_iter().flatten().min()
    }
}

#[derive(Debug, Default)]
struct Counts {
    keys: HashMap<String, u32>,
    users: HashMap<i64, u32>,
}

/// How many slots each API key and each user holds, across all backends.
#[derive(Debug, Default)]
pub struct KeyCounts(Mutex<Counts>);

impl Counts {
    /// Counts one more slot, unless a limit is reached.
    fn take(&mut self, claim: &Claim<'_>) -> bool {
        let is_full = |held: Option<&u32>, limit: Option<u32>| {
            limit.is_some_and(|limit| held.copied().unwrap_or_default() >= limit)
        };
        if is_full(self.keys.get(claim.api_key_id), claim.max_slots)
            || claim
                .user
                .is_some_and(|(id, limit)| is_full(self.users.get(&id), limit))
        {
            return false;
        }
        *self.keys.entry(claim.api_key_id.to_owned()).or_default() += 1;
        if let Some((id, _)) = claim.user {
            *self.users.entry(id).or_default() += 1;
        }
        true
    }

    fn release(&mut self, api_key_id: &str, user: Option<i64>) {
        decrement(&mut self.keys, api_key_id);
        if let Some(id) = user {
            decrement(&mut self.users, &id);
        }
    }
}

fn decrement<K: Hash + Eq + Borrow<Q>, Q: Hash + Eq + ?Sized>(
    counts: &mut HashMap<K, u32>,
    holder: &Q,
) {
    if let Some(held) = counts.get_mut(holder) {
        *held = held.saturating_sub(1);
        if *held == 0 {
            counts.remove(holder);
        }
    }
}

impl KeyCounts {
    fn lock(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release(&self, api_key_id: &str, user: Option<i64>) {
        self.lock().release(api_key_id, user);
    }
}

/// What an engine says about the model of a media backend.
#[derive(Debug)]
pub struct Card {
    /// Where it was read. The backend can be pointed at another engine or model later.
    pub url: String,
    /// Sizes, steps and features, which clients need to build a request.
    pub capabilities: Value,
}

/// The slots of one backend.
#[derive(Debug)]
pub struct Pool {
    pub id: String,
    capacity: AtomicU32,
    in_flight: AtomicU32,
    released: Arc<Notify>,
    usage: Arc<Usage>,
    key_counts: Arc<KeyCounts>,
    pub health: HealthCell,
    card: Mutex<Option<Arc<Card>>>,
}

impl Pool {
    fn new(
        id: &str,
        released: &Arc<Notify>,
        usage: &Arc<Usage>,
        key_counts: &Arc<KeyCounts>,
    ) -> Self {
        Self {
            id: id.to_owned(),
            capacity: AtomicU32::new(0),
            in_flight: AtomicU32::new(0),
            released: Arc::clone(released),
            usage: Arc::clone(usage),
            key_counts: Arc::clone(key_counts),
            health: HealthCell::default(),
            card: Mutex::default(),
        }
    }

    pub fn capacity(&self) -> u32 {
        self.capacity.load(Ordering::Acquire)
    }

    pub fn in_flight(&self) -> u32 {
        self.in_flight.load(Ordering::Acquire)
    }

    /// The card last read by a health check, if it still describes the backend.
    pub fn card(&self, url: &str) -> Option<Arc<Card>> {
        self.card
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .filter(|card| card.url == url)
    }

    pub fn set_card(&self, card: Card) {
        *self.card.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(card));
    }

    #[cfg(test)]
    pub fn live_slots(&self) -> Vec<super::usage::LiveSlot> {
        self.usage.live_slots()
    }

    /// Takes a slot for an API key if one is free and neither the key nor its user is at a limit.
    /// It is released when the guard is dropped.
    pub fn try_acquire(self: &Arc<Self>, claim: Claim<'_>, model: &str) -> Option<SlotGuard> {
        let owner = claim.user.map(|(id, _)| id);
        // The key count and the pool count are changed under the same lock,
        // so a request that finds the pool full never briefly holds a key
        // slot another request could have used.
        let mut counts = self.key_counts.lock();
        if !counts.take(&claim) {
            return None;
        }
        let mut used = self.in_flight();
        while used < self.capacity() {
            match self.in_flight.compare_exchange_weak(
                used,
                used + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let holder = Holder {
                        api_key_id: claim.api_key_id.to_owned(),
                        backend_id: self.id.clone(),
                        model: model.to_owned(),
                    };
                    drop(counts);
                    let id = self.usage.acquire(&holder, now_ms());
                    return Some(SlotGuard {
                        pool: Arc::clone(self),
                        holder,
                        user: owner,
                        id,
                    });
                }
                Err(now) => used = now,
            }
        }
        counts.release(claim.api_key_id, owner);
        None
    }
}

/// A slot in use.
#[derive(Debug)]
pub struct SlotGuard {
    pool: Arc<Pool>,
    holder: Holder,
    user: Option<i64>,
    id: u64,
}

impl SlotGuard {
    pub const fn pool(&self) -> &Arc<Pool> {
        &self.pool
    }

    /// Reports what the guard knows about this slot, for live context display.
    pub fn track(&self) -> (Arc<Usage>, u64) {
        (Arc::clone(&self.pool.usage), self.id)
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.pool.usage.release(&self.holder, self.id, now_ms());
        self.pool
            .key_counts
            .release(&self.holder.api_key_id, self.user);
        self.pool.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.pool.released.notify_waiters();
    }
}

/// The pools of all backends. They outlive config changes, so running requests stay counted.
#[derive(Debug, Default)]
pub struct Pools {
    by_id: Mutex<HashMap<String, Arc<Pool>>>,
    /// Breaks ties between equally loaded backends.
    pub cursor: AtomicUsize,
    /// Signalled whenever a slot becomes free on any backend.
    pub released: Arc<Notify>,
    pub usage: Arc<Usage>,
    pub key_counts: Arc<KeyCounts>,
    pub affinity: Affinity,
}

impl Pools {
    /// Adjusts the pools to the config and returns them in the order of `config.backends`.
    pub fn sync(&self, config: &Config) -> Vec<Arc<Pool>> {
        let mut by_id = self.by_id.lock().unwrap_or_else(PoisonError::into_inner);
        // A removed backend is kept while it still serves requests, in case it is added again.
        by_id
            .retain(|id, pool| pool.in_flight() > 0 || config.backends.iter().any(|b| b.id == *id));
        let pools = config
            .backends
            .iter()
            .map(|backend| {
                let pool = by_id.entry(backend.id.clone()).or_insert_with(|| {
                    Arc::new(Pool::new(
                        &backend.id,
                        &self.released,
                        &self.usage,
                        &self.key_counts,
                    ))
                });
                // Below the number of running requests, this only stops new ones.
                pool.capacity.store(backend.slots, Ordering::Release);
                Arc::clone(pool)
            })
            .collect();
        drop(by_id);
        pools
    }
}

/// The claim of a key without a user.
#[cfg(test)]
pub const fn claim(api_key_id: &str, max_slots: Option<u32>) -> Claim<'_> {
    Claim {
        api_key_id,
        max_slots,
        user: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::testing::config;

    #[test]
    fn a_user_limit_is_shared_by_all_their_keys_on_all_backends() {
        let shared = Pools::default();
        let pools = shared.sync(&config());
        let of = |api_key_id, user| Claim {
            api_key_id,
            max_slots: None,
            user: Some((user, Some(2))),
        };
        let first = pools[0].try_acquire(of("a", 1), "model-a").unwrap();
        let second = pools[1].try_acquire(of("b", 1), "model-a").unwrap();
        for key in ["a", "b", "c"] {
            assert!(pools[0].try_acquire(of(key, 1), "model-a").is_none());
        }
        // Someone else is not concerned.
        drop(pools[0].try_acquire(of("d", 2), "model-a").unwrap());
        drop(first);
        let third = pools[0].try_acquire(of("c", 1), "model-a").unwrap();
        drop((second, third));
        let counts = shared.key_counts.lock();
        assert!(counts.keys.is_empty() && counts.users.is_empty());
        drop(counts);
    }

    #[test]
    fn a_full_pool_or_key_does_not_use_up_the_user_limit() {
        let pools = Pools::default().sync(&config());
        let of = |api_key_id, max_slots| Claim {
            api_key_id,
            max_slots,
            user: Some((1, Some(2))),
        };
        let full: Vec<_> = (0..pools[1].capacity())
            .map(|_| pools[1].try_acquire(claim("x", None), "model-a").unwrap())
            .collect();
        assert!(pools[1].try_acquire(of("a", None), "model-a").is_none());
        let first = pools[0].try_acquire(of("a", Some(1)), "model-a").unwrap();
        assert!(pools[0].try_acquire(of("a", Some(1)), "model-a").is_none());
        let second = pools[0].try_acquire(of("b", None), "model-a").unwrap();
        assert!(pools[0].try_acquire(of("b", None), "model-a").is_none());
        drop((full, first, second));
    }

    #[test]
    fn a_slot_is_free_again_after_the_guard_is_dropped() {
        let pool = Arc::clone(&Pools::default().sync(&config())[1]);
        let first = pool.try_acquire(claim("laptop", None), "model-a").unwrap();
        let second = pool.try_acquire(claim("laptop", None), "model-a").unwrap();
        assert!(pool.try_acquire(claim("laptop", None), "model-a").is_none());
        assert_eq!((pool.in_flight(), pool.capacity()), (2, 2));
        drop(first);
        assert_eq!(pool.in_flight(), 1);
        assert_eq!(second.pool().id, "a2");
        drop(second);
        assert_eq!(pool.in_flight(), 0);
    }

    #[test]
    fn a_key_limit_blocks_only_that_key_and_frees_on_drop() {
        let pool = Arc::clone(&Pools::default().sync(&config())[0]);
        let first = pool
            .try_acquire(claim("laptop", Some(1)), "model-a")
            .unwrap();
        assert!(
            pool.try_acquire(claim("laptop", Some(1)), "model-a")
                .is_none()
        );
        // Another key is not limited by laptop's slot.
        let other = pool.try_acquire(claim("phone", None), "model-a").unwrap();
        assert_eq!(pool.in_flight(), 2);
        drop(first);
        assert!(
            pool.try_acquire(claim("laptop", Some(1)), "model-a")
                .is_some()
        );
        drop(other);
    }

    #[test]
    fn a_key_limit_spans_all_backends() {
        let pools = Pools::default().sync(&config());
        let first = pools[0]
            .try_acquire(claim("laptop", Some(1)), "model-a")
            .unwrap();
        // The second backend is free, but the key already holds its slot.
        assert!(
            pools[1]
                .try_acquire(claim("laptop", Some(1)), "model-a")
                .is_none()
        );
        assert!(
            pools[1]
                .try_acquire(claim("phone", None), "model-a")
                .is_some()
        );
        drop(first);
        assert!(
            pools[1]
                .try_acquire(claim("laptop", Some(1)), "model-a")
                .is_some()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_key_limit_is_never_exceeded_under_contention() {
        let pools = Arc::new(Pools::default().sync(&config()));
        let running = Arc::new(AtomicU32::new(0));
        let tasks: Vec<_> = (0..32)
            .map(|_| {
                let (pools, running) = (Arc::clone(&pools), Arc::clone(&running));
                tokio::spawn(async move {
                    for _ in 0..100 {
                        if let Some(guard) =
                            pools[0].try_acquire(claim("laptop", Some(2)), "model-a")
                        {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            assert!(now <= 2, "{now} slots for a key limited to 2");
                            tokio::task::yield_now().await;
                            running.fetch_sub(1, Ordering::SeqCst);
                            drop(guard);
                        }
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(pools[0].in_flight(), 0);
    }

    #[test]
    fn a_full_pool_does_not_consume_a_key_limit() {
        let pools = Pools::default();
        let pools_synced = pools.sync(&config());
        // Fill the pool with an unlimited key, then a limited key must still
        // be able to take a slot once one is free.
        let guards: Vec<_> = (0..pools_synced[0].capacity())
            .map(|_| {
                pools_synced[0]
                    .try_acquire(claim("phone", None), "model-a")
                    .unwrap()
            })
            .collect();
        assert!(
            pools_synced[0]
                .try_acquire(claim("laptop", Some(1)), "model-a")
                .is_none()
        );
        drop(guards);
        assert!(
            pools_synced[0]
                .try_acquire(claim("laptop", Some(1)), "model-a")
                .is_some()
        );
    }

    #[test]
    fn a_config_change_keeps_running_requests() {
        let pools = Pools::default();
        let mut config = config();
        let before = pools.sync(&config);
        let guards: Vec<_> = (0..3)
            .map(|_| {
                before[0]
                    .try_acquire(claim("laptop", None), "model-a")
                    .unwrap()
            })
            .collect();

        config.backends[0].slots = 2;
        let after = pools.sync(&config);
        assert!(Arc::ptr_eq(&before[0], &after[0]));
        assert_eq!((after[0].in_flight(), after[0].capacity()), (3, 2));
        assert!(
            after[0]
                .try_acquire(claim("laptop", None), "model-a")
                .is_none()
        );

        // Removed and added again while requests run.
        let backend = config.backends.remove(0);
        pools.sync(&config);
        config.backends.insert(0, backend);
        assert_eq!(pools.sync(&config)[0].in_flight(), 3);
        drop(guards);
        assert_eq!(after[0].in_flight(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn never_exceeds_the_capacity_under_contention() {
        let pool = Arc::clone(&Pools::default().sync(&config())[0]);
        let running = Arc::new(AtomicU32::new(0));
        let served = Arc::new(AtomicU32::new(0));
        let tasks: Vec<_> = (0..64)
            .map(|_| {
                let (pool, running, served) = (pool.clone(), running.clone(), served.clone());
                tokio::spawn(async move {
                    for _ in 0..200 {
                        if let Some(guard) = pool.try_acquire(claim("laptop", None), "model-a") {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            assert!(now <= 4, "{now} requests in 4 slots");
                            tokio::task::yield_now().await;
                            running.fetch_sub(1, Ordering::SeqCst);
                            served.fetch_add(1, Ordering::SeqCst);
                            drop(guard);
                        }
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert!(served.load(Ordering::SeqCst) > 0);
        assert_eq!(pool.in_flight(), 0);
    }
}
