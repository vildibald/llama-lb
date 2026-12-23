//! What the request handlers share.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::http::{HeaderMap, header};
use tokio::{sync::watch, task::JoinHandle};

use crate::{
    auth::{api_key, limit::Limiter, session::Sessions},
    config::ApiKey,
    db::Db,
    error::ApiError,
    live::{Live, Snapshot},
    metrics::Metrics,
    proxy::effort::Refusals,
};

/// A machine in the local network or a VPN either answers within this time or is down.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// llama-server and Node close a connection after 5 idle seconds. A request that is sent just then
/// would be lost, so connections are given up before that.
const IDLE_TIMEOUT: Duration = Duration::from_secs(3);
const LAST_USED_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Backgrounds {
    tasks: Mutex<HashMap<(String, String), JoinHandle<()>>>,
}

pub struct App {
    pub live: Arc<Live>,
    pub db: Db,
    pub http: reqwest::Client,
    pub metrics: Arc<Metrics>,
    pub sessions: Sessions,
    backgrounds: Backgrounds,
    /// Failed logins to the admin UI.
    pub logins: Limiter,
    /// Wrong API keys on the usage page.
    pub key_logins: Limiter,
    /// Reasoning efforts that models rejected.
    pub refusals: Refusals,
    /// Turns true when the server shuts down, for answers that would otherwise never end.
    pub shutdown: watch::Sender<bool>,
    /// When `last_used_at` was last written, per API key.
    last_used: Mutex<HashMap<String, Instant>>,
}

/// An authenticated client, with the config that applies to its request from start to end.
#[derive(Clone)]
pub struct Caller {
    pub snapshot: Arc<Snapshot>,
    pub key: ApiKey,
}

impl App {
    pub fn new(live: Arc<Live>, db: Db, metrics: Arc<Metrics>) -> Result<Self> {
        let silence = live.snapshot().config().server.request_timeout_secs;
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(IDLE_TIMEOUT)
            // Not a limit on the whole answer: a long generation is fine while tokens arrive.
            .read_timeout(Duration::from_secs(silence))
            .build()
            .context("creating the HTTP client")?;
        Ok(Self {
            sessions: Sessions::new(&live.keys.jwt)?,
            logins: Limiter::default(),
            key_logins: Limiter::default(),
            refusals: Refusals::default(),
            live,
            db,
            http,
            metrics,
            shutdown: watch::Sender::new(false),
            backgrounds: Backgrounds::default(),
            last_used: Mutex::default(),
        })
    }

    /// Registers a detached Responses task under its owner and response ID.
    pub fn register_background(&self, api_key_id: &str, id: &str, task: JoinHandle<()>) {
        self.backgrounds
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((api_key_id.to_owned(), id.to_owned()), task);
    }

    /// Whether an owner has a live background task for this response.
    pub fn background_active(&self, api_key_id: &str, id: &str) -> bool {
        self.backgrounds
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&(api_key_id.to_owned(), id.to_owned()))
    }

    /// Aborts and awaits an owner's background task, if it is still registered.
    /// Awaiting the join handle drops upstream futures and slot guards before return.
    pub async fn cancel_background(&self, api_key_id: &str, id: &str) -> bool {
        let task = self
            .backgrounds
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(api_key_id.to_owned(), id.to_owned()));
        let Some(task) = task else {
            return false;
        };
        task.abort();
        let _ = task.await;
        true
    }

    /// Forgets a background task when its future finishes or is dropped.
    pub fn finish_background(&self, api_key_id: &str, id: &str) {
        self.backgrounds
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(api_key_id.to_owned(), id.to_owned()));
    }

    /// Identifies the client by `Authorization: Bearer` or `x-api-key`.
    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Caller, ApiError> {
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, key)| key.trim());
        let key = bearer
            .or_else(|| headers.get("x-api-key")?.to_str().ok())
            .ok_or(ApiError::Unauthorized)?;
        self.caller(key).ok_or(ApiError::Unauthorized)
    }

    /// The owner of an API key, if the key is valid and enabled.
    pub fn caller(&self, key: &str) -> Option<Caller> {
        let caller = self.key_holder(key)?;
        self.touch(&caller.key.id);
        Some(caller)
    }

    /// Like [`caller`](Self::caller), for something that is not a use of the key.
    pub fn key_holder(&self, key: &str) -> Option<Caller> {
        let snapshot = self.live.snapshot();
        let key = snapshot.api_key(&api_key::hash(key))?.clone();
        key.enabled.then_some(Caller { snapshot, key })
    }

    /// Notes that a key is in use, without making the request wait for the database.
    fn touch(&self, id: &str) {
        let now = Instant::now();
        {
            let mut last_used = self
                .last_used
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last_used
                .get(id)
                .is_some_and(|&last| now - last < LAST_USED_INTERVAL)
            {
                return;
            }
            last_used.insert(id.to_owned(), now);
        }
        let (db, id) = (self.db.clone(), id.to_owned());
        tokio::spawn(async move {
            if let Err(error) = db.touch_api_key(&id).await {
                tracing::warn!("last use of API key {id} not saved: {error:#}");
            }
        });
    }
}
