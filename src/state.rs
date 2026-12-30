//! What the request handlers share.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::http::{HeaderMap, header};
use serde_json::Value;
use tokio::{sync::watch, task::JoinHandle};

use crate::{
    auth::{api_key, basic, limit::Limiter, oidc::Provider, session::Sessions},
    config::{ApiKey, Scope},
    db::{Db, NewResponse, now_ms},
    error::ApiError,
    files,
    jobs::Jobs,
    live::{Live, Snapshot},
    metrics::Metrics,
    proxy::{Indexer, Pictures, effort::Refusals},
};

/// A machine in the local network or a VPN either answers within this time or is down.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// llama-server and Node close a connection after 5 idle seconds. A request that is sent just then
/// would be lost, so connections are given up before that.
const IDLE_TIMEOUT: Duration = Duration::from_secs(3);
const LAST_USED_INTERVAL: Duration = Duration::from_secs(60);

pub type ResponseOwner = u64;
pub type TaskId = u64;
type ResponseKey = (String, String);

/// The insertion result which the shutdown drain must wait for. In particular,
/// a missing row is not a substitute for this result: SQLite work can still be
/// in flight when a handler future is dropped.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InsertionStatus {
    Pending,
    Inserted,
    Rejected,
    Failed,
}

struct LocalResponse {
    id: ResponseOwner,
    row: NewResponse,
    snapshot: Mutex<Value>,
    responses_days: u32,
    insertion: watch::Sender<InsertionStatus>,
}

impl LocalResponse {
    fn snapshot(&self) -> Value {
        self.snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Clone)]
enum TaskKind {
    Insertion { owner: ResponseOwner },
    Background { owner: ResponseOwner },
    Cleanup,
}

struct TaskEntry {
    kind: TaskKind,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct RegistryInner {
    closing: bool,
    next_owner: ResponseOwner,
    next_task: TaskId,
    owners: HashMap<ResponseOwner, Arc<LocalResponse>>,
    tasks: HashMap<TaskId, TaskEntry>,
    backgrounds: HashMap<ResponseKey, TaskId>,
    /// Owners with a cleanup-retry task that has been handed off but has not
    /// started yet. Spawning from a guard's `Drop` while tokio is shutting a
    /// task down can synchronously drop the new task again, so a handoff is
    /// claimed once per owner until the task actually starts.
    cleanup_scheduled: HashSet<ResponseOwner>,
}

/// Process-local ownership for Responses rows and their asynchronous owners.
///
/// The database has no process ID column. This registry is therefore the
/// authority for which rows this process may claim during shutdown. A row is
/// added only before its insertion starts, and is claimable only after the
/// insertion task explicitly reports that it inserted the row. Peer rows are
/// never enumerated or recovered here.
pub struct ResponseRegistry {
    db: Db,
    inner: Mutex<RegistryInner>,
}

impl ResponseRegistry {
    fn new(db: Db) -> Self {
        Self {
            db,
            inner: Mutex::new(RegistryInner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a reservation before any database await. Once shutdown has
    /// started, new reservations are refused; an already registered reservation
    /// remains visible to the drain even if its handler is cancelled.
    pub(crate) fn register_response(
        &self,
        row: NewResponse,
        snapshot: Value,
        responses_days: u32,
    ) -> Option<ResponseOwner> {
        let mut inner = self.lock();
        if inner.closing {
            return None;
        }
        let id = inner.next_owner;
        inner.next_owner += 1;
        let (insertion, _) = watch::channel(InsertionStatus::Pending);
        inner.owners.insert(
            id,
            Arc::new(LocalResponse {
                id,
                row,
                snapshot: Mutex::new(snapshot),
                responses_days,
                insertion,
            }),
        );
        drop(inner);
        Some(id)
    }

    pub(crate) fn unregister_response(&self, owner: ResponseOwner) {
        self.lock().owners.remove(&owner);
    }

    pub(crate) fn mark_insertion(&self, owner: ResponseOwner, status: InsertionStatus) {
        let owner = self.lock().owners.get(&owner).cloned();
        if let Some(owner) = owner {
            owner.insertion.send_replace(status);
        }
    }

    pub(crate) fn update_snapshot(&self, owner: ResponseOwner, snapshot: Value) {
        let owner = self.lock().owners.get(&owner).cloned();
        if let Some(owner) = owner {
            *owner
                .snapshot
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = snapshot;
        }
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.lock().closing
    }

    /// Claims the one cleanup-retry handoff for an owner that has not started
    /// yet. Returns false when a handoff is already in flight.
    pub(crate) fn try_schedule_cleanup(&self, owner: ResponseOwner) -> bool {
        self.lock().cleanup_scheduled.insert(owner)
    }

    pub(crate) fn clear_cleanup_schedule(&self, owner: ResponseOwner) {
        self.lock().cleanup_scheduled.remove(&owner);
    }

    pub(crate) fn allocate_task(&self) -> TaskId {
        let mut inner = self.lock();
        let id = inner.next_task;
        inner.next_task += 1;
        id
    }

    /// Rejects a task that was spawned before shutdown closed admissions.
    /// The task waits for a start signal which is never sent, so it provably
    /// never inserted a row; mark it rejected and forget the owner so the
    /// drain does not fail on a `Pending` reservation with no insertion task.
    fn reject_registration(&self, owner: ResponseOwner, handle: &JoinHandle<()>) -> bool {
        handle.abort();
        self.mark_insertion(owner, InsertionStatus::Rejected);
        self.unregister_response(owner);
        false
    }

    pub(crate) fn register_insertion(
        &self,
        id: TaskId,
        owner: ResponseOwner,
        handle: JoinHandle<()>,
    ) -> bool {
        let mut inner = self.lock();
        if inner.closing {
            drop(inner);
            return self.reject_registration(owner, &handle);
        }
        inner.tasks.insert(
            id,
            TaskEntry {
                kind: TaskKind::Insertion { owner },
                handle,
            },
        );
        true
    }

    pub(crate) fn register_cleanup(
        &self,
        id: TaskId,
        _owner: ResponseOwner,
        handle: JoinHandle<()>,
    ) -> bool {
        let mut inner = self.lock();
        if inner.closing {
            // The retry has not been started yet. Aborting it before the start
            // signal prevents a task from appearing just after the drain's
            // final quiescence check.
            handle.abort();
            return false;
        }
        inner.tasks.insert(
            id,
            TaskEntry {
                kind: TaskKind::Cleanup,
                handle,
            },
        );
        true
    }

    pub(crate) fn register_background(
        &self,
        key: ResponseKey,
        id: TaskId,
        owner: ResponseOwner,
        handle: JoinHandle<()>,
    ) -> bool {
        let mut inner = self.lock();
        if inner.closing {
            drop(inner);
            return self.reject_registration(owner, &handle);
        }
        inner.backgrounds.insert(key, id);
        inner.tasks.insert(
            id,
            TaskEntry {
                kind: TaskKind::Background { owner },
                handle,
            },
        );
        true
    }

    pub(crate) fn task_finish(self: &Arc<Self>, id: TaskId) -> TaskFinish {
        TaskFinish {
            registry: Arc::clone(self),
            id,
        }
    }

    fn finish_task(&self, id: TaskId) {
        let mut inner = self.lock();
        if let Some(entry) = inner.tasks.remove(&id)
            && matches!(entry.kind, TaskKind::Background { .. })
        {
            inner.backgrounds.retain(|_, task| *task != id);
        }
    }

    fn background_active(&self, api_key_id: &str, id: &str) -> bool {
        self.lock()
            .backgrounds
            .contains_key(&(api_key_id.to_owned(), id.to_owned()))
    }

    async fn cancel_background(&self, api_key_id: &str, id: &str) -> bool {
        let key = (api_key_id.to_owned(), id.to_owned());
        let task = {
            let mut inner = self.lock();
            let Some(task_id) = inner.backgrounds.remove(&key) else {
                return false;
            };
            inner.tasks.remove(&task_id)
        };
        let Some(task) = task else {
            return false;
        };
        task.handle.abort();
        let _ = task.handle.await;
        true
    }

    /// Stops admissions and drains every local response owner. The insertion
    /// result is awaited before a row is claimed; confirmed rows are claimed
    /// with the same active-only, attachment-checked update used by cleanup.
    /// Only after those claims are complete are task handles aborted and
    /// awaited. A database error is returned so the caller can keep the pool
    /// open rather than closing it with an active local row.
    pub async fn drain(&self) -> Result<()> {
        self.lock().closing = true;
        loop {
            let (owners, insertion_owners) = {
                let inner = self.lock();
                let owners = inner.owners.values().cloned().collect::<Vec<_>>();
                let insertion_owners = inner
                    .tasks
                    .values()
                    .filter_map(|entry| match entry.kind {
                        TaskKind::Insertion { owner } | TaskKind::Background { owner } => {
                            Some(owner)
                        }
                        TaskKind::Cleanup => None,
                    })
                    .collect::<HashSet<_>>();
                drop(inner);
                (owners, insertion_owners)
            };

            let mut failure = None;
            for owner in &owners {
                let mut insertion = owner.insertion.subscribe();
                let status = if *insertion.borrow() == InsertionStatus::Pending {
                    if !insertion_owners.contains(&owner.id) {
                        failure = Some(anyhow::anyhow!(
                            "local Responses reservation {} has no insertion owner",
                            owner.row.id
                        ));
                        break;
                    }
                    if insertion
                        .wait_for(|status| *status != InsertionStatus::Pending)
                        .await
                        .is_err()
                    {
                        InsertionStatus::Failed
                    } else {
                        *insertion.borrow()
                    }
                } else {
                    *insertion.borrow()
                };
                match status {
                    InsertionStatus::Inserted => {
                        if let Err(error) = self.claim(owner).await {
                            failure = Some(error);
                            break;
                        }
                        self.unregister_response(owner.id);
                    }
                    InsertionStatus::Rejected | InsertionStatus::Failed => {
                        // Neither result proves ownership of an existing row.
                        // In particular, a colliding ID may belong to a peer.
                        self.unregister_response(owner.id);
                    }
                    InsertionStatus::Pending => unreachable!(),
                }
            }

            // Tasks registered while the claims above were running are picked
            // up by the next iteration. Clearing the background index here also
            // prevents a concurrent cancellation from taking a handle which the
            // drain is about to await.
            let tasks = {
                let mut inner = self.lock();
                inner.backgrounds.clear();
                std::mem::take(&mut inner.tasks)
                    .into_iter()
                    .map(|(id, entry)| (id, entry.handle))
                    .collect::<Vec<_>>()
            };
            for (_, task) in &tasks {
                task.abort();
            }
            for (_, task) in tasks {
                let _ = task.await;
            }

            if let Some(error) = failure {
                return Err(error);
            }
            let quiescent = {
                let inner = self.lock();
                inner.owners.is_empty() && inner.tasks.is_empty()
            };
            if quiescent {
                return Ok(());
            }
        }
    }

    async fn claim(&self, owner: &LocalResponse) -> Result<()> {
        let row = &owner.row;
        let snapshot = owner.snapshot();
        let updated = self
            .db
            .update_active_response_for(
                &row.api_key_id,
                &row.id,
                row.parent_response_id.as_deref(),
                row.conversation_id.as_deref(),
                "failed",
                Some(snapshot.clone()),
                owner.responses_days,
            )
            .await
            .with_context(|| format!("claiming local Responses row {}", row.id))?;
        if updated {
            return Ok(());
        }

        // A terminal row or a deleted row needs no further action. If an active
        // row remains, do not guess that it is ours: its attachments or identity
        // may have changed. This is deliberately fail-closed so shutdown does
        // not close the pool while such a row is still active.
        let current = self
            .db
            .load_response(&row.api_key_id, &row.id)
            .await
            .with_context(|| format!("checking local Responses row {}", row.id))?;
        if current.is_some_and(|current| {
            matches!(
                current.status.as_str(),
                "pending" | "queued" | "in_progress"
            )
        }) {
            bail!(
                "local Responses row {} is still active after the terminal claim",
                row.id
            );
        }
        Ok(())
    }
}

/// Drops the registry's handle when a task exits, including on abort or panic.
pub struct TaskFinish {
    registry: Arc<ResponseRegistry>,
    id: TaskId,
}

impl Drop for TaskFinish {
    fn drop(&mut self) {
        self.registry.finish_task(self.id);
    }
}

pub struct App {
    pub live: Arc<Live>,
    pub db: Db,
    pub http: reqwest::Client,
    pub metrics: Arc<Metrics>,
    pub sessions: Sessions,
    /// Where users log in, if not here.
    pub oidc: Option<Provider>,
    pub(crate) responses: Arc<ResponseRegistry>,
    /// Failed logins to the admin UI.
    pub logins: Limiter,
    /// Wrong API keys on the usage page.
    pub key_logins: Limiter,
    /// Wrong API keys on the install scripts.
    pub install_logins: Limiter,
    /// Reasoning efforts that models rejected.
    pub refusals: Refusals,
    /// Media jobs that backends are working on.
    pub jobs: Jobs,
    /// Pictures of the MCP tools.
    pub pictures: Pictures,
    /// The text of files that clients send.
    pub files: files::Reader,
    /// Prepares files in vector stores for searches.
    pub indexer: Indexer,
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
            oidc: Provider::from_config(live.snapshot().config())?,
            logins: Limiter::default(),
            key_logins: Limiter::default(),
            install_logins: Limiter::default(),
            refusals: Refusals::default(),
            jobs: Jobs::default(),
            pictures: Pictures::default(),
            files: files::Reader::default(),
            indexer: Indexer::default(),
            live,
            db: db.clone(),
            http,
            metrics,
            shutdown: watch::Sender::new(false),
            responses: Arc::new(ResponseRegistry::new(db)),
            last_used: Mutex::default(),
        })
    }

    /// Registers a detached Responses task under its owner and response ID.
    pub fn register_background(
        &self,
        api_key_id: &str,
        id: &str,
        owner: ResponseOwner,
        task_id: TaskId,
        task: JoinHandle<()>,
    ) -> bool {
        self.responses.register_background(
            (api_key_id.to_owned(), id.to_owned()),
            task_id,
            owner,
            task,
        )
    }

    /// Whether an owner has a live background task for this response.
    pub fn background_active(&self, api_key_id: &str, id: &str) -> bool {
        self.responses.background_active(api_key_id, id)
    }

    /// Aborts and awaits an owner's background task, if it is still registered.
    /// Awaiting the join handle drops upstream futures and slot guards before return.
    pub async fn cancel_background(&self, api_key_id: &str, id: &str) -> bool {
        self.responses.cancel_background(api_key_id, id).await
    }

    /// Closes response admissions and drains all process-local response work.
    /// The caller must not close the database pool if this returns an error.
    pub async fn drain_responses(&self) -> Result<()> {
        self.shutdown.send_replace(true);
        self.responses.drain().await
    }

    /// Identifies the client, whose key must have one of the scopes. Without any, every valid key
    /// will do.
    pub fn authenticate(&self, headers: &HeaderMap, needs: &[Scope]) -> Result<Caller, ApiError> {
        let caller = self.identify(headers)?;
        if caller.key.has_scope(needs) {
            return Ok(caller);
        }
        let needs: Vec<_> = needs.iter().map(|scope| scope.as_str()).collect();
        Err(ApiError::Forbidden(format!(
            "this API key may not be used here, it needs the scope {}",
            needs.join(" or ")
        )))
    }

    /// Finds the key in `Authorization: Bearer`, `x-api-key` or HTTP Basic auth.
    fn identify(&self, headers: &HeaderMap) -> Result<Caller, ApiError> {
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, key)| key.trim());
        if let Some(key) = bearer.or_else(|| headers.get("x-api-key")?.to_str().ok()) {
            return self.caller(key).ok_or(ApiError::Unauthorized);
        }
        // Clients that only know a server URL put the key there: http://user:KEY@host.
        let (user, password) = basic(headers).ok_or(ApiError::Unauthorized)?;
        let key = if password.is_empty() { user } else { password };
        self.caller(&key).ok_or(ApiError::Unauthorized)
    }

    /// The owner of an API key, if the key is enabled and has not expired.
    pub fn caller(&self, key: &str) -> Option<Caller> {
        let caller = self.key_holder(key)?;
        self.touch(&caller.key.id);
        Some(caller)
    }

    /// Like [`caller`](Self::caller), for something that is not a use of the key.
    pub fn key_holder(&self, key: &str) -> Option<Caller> {
        let snapshot = self.live.snapshot();
        let key = snapshot.api_key(&api_key::hash(key))?.clone();
        key.is_valid(now_ms()).then_some(Caller { snapshot, key })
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
