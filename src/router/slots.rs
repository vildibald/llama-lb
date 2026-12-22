//! Counting of the slots in use.
//!
//! llama-lb is the only client of the backends, so its own count is exact and the engines are never
//! asked.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
};

use tokio::sync::Notify;

use super::{Affinity, Holder, Usage, health::HealthCell};
use crate::{config::Config, db::now_ms};

/// The slots of one backend.
#[derive(Debug)]
pub struct Pool {
    pub id: String,
    capacity: AtomicU32,
    in_flight: AtomicU32,
    released: Arc<Notify>,
    usage: Arc<Usage>,
    pub health: HealthCell,
}

impl Pool {
    fn new(id: &str, released: &Arc<Notify>, usage: &Arc<Usage>) -> Self {
        Self {
            id: id.to_owned(),
            capacity: AtomicU32::new(0),
            in_flight: AtomicU32::new(0),
            released: Arc::clone(released),
            usage: Arc::clone(usage),
            health: HealthCell::default(),
        }
    }

    pub fn capacity(&self) -> u32 {
        self.capacity.load(Ordering::Acquire)
    }

    pub fn in_flight(&self) -> u32 {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Takes a slot for an API key if one is free. It is released when the guard is dropped.
    pub fn try_acquire(self: &Arc<Self>, api_key_id: &str, model: &str) -> Option<SlotGuard> {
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
                        api_key_id: api_key_id.to_owned(),
                        backend_id: self.id.clone(),
                        model: model.to_owned(),
                    };
                    self.usage.acquire(&holder, now_ms());
                    return Some(SlotGuard {
                        pool: Arc::clone(self),
                        holder,
                    });
                }
                Err(now) => used = now,
            }
        }
        None
    }
}

/// A slot in use.
#[derive(Debug)]
pub struct SlotGuard {
    pool: Arc<Pool>,
    holder: Holder,
}

impl SlotGuard {
    pub const fn pool(&self) -> &Arc<Pool> {
        &self.pool
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.pool.usage.release(&self.holder, now_ms());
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
                    Arc::new(Pool::new(&backend.id, &self.released, &self.usage))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::testing::config;

    #[test]
    fn a_slot_is_free_again_after_the_guard_is_dropped() {
        let pool = Arc::clone(&Pools::default().sync(&config())[1]);
        let first = pool.try_acquire("laptop", "model-a").unwrap();
        let second = pool.try_acquire("laptop", "model-a").unwrap();
        assert!(pool.try_acquire("laptop", "model-a").is_none());
        assert_eq!((pool.in_flight(), pool.capacity()), (2, 2));
        drop(first);
        assert_eq!(pool.in_flight(), 1);
        assert_eq!(second.pool().id, "a2");
        drop(second);
        assert_eq!(pool.in_flight(), 0);
    }

    #[test]
    fn a_config_change_keeps_running_requests() {
        let pools = Pools::default();
        let mut config = config();
        let before = pools.sync(&config);
        let guards: Vec<_> = (0..3)
            .map(|_| before[0].try_acquire("laptop", "model-a").unwrap())
            .collect();

        config.backends[0].slots = 2;
        let after = pools.sync(&config);
        assert!(Arc::ptr_eq(&before[0], &after[0]));
        assert_eq!((after[0].in_flight(), after[0].capacity()), (3, 2));
        assert!(after[0].try_acquire("laptop", "model-a").is_none());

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
                        if let Some(guard) = pool.try_acquire("laptop", "model-a") {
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
