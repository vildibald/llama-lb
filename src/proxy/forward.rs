//! Passes a request to a target and streams the answer back.

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, HeaderName, HeaderValue, header},
    response::{IntoResponse, Response},
};
use futures::{Stream, StreamExt, future::join_all, stream};
use http_body_util::LengthLimitError;
use rand::{RngExt, distr::Alphanumeric};
use serde_json::{Map, Value, json};
use tokio::sync::{oneshot, watch};

use super::{
    attachments,
    containers::{self, Attached, Session},
    effort::{self, Effort, Step},
    mcp_client::{self, Servers},
    modality, pictures,
    relay::{self, Format},
    responses,
    responses_chat::{
        self, Drawn, Executed, FileSearch, Hosted, Made, McpCall, Order, Preparation,
    },
    tool_names, vector_stores, web_search,
};
use crate::{
    config::{Api, Backend, Engine, Model, OpenRouterAccount, Secret, WebSearch},
    db::{Db, NewConversationItem, NewResponse, ResponseState, is_constraint_error, now_ms},
    error::ApiError,
    health,
    metrics::{Recording, Splitter, data},
    router::{self, EndpointKind, Plan, Pool, RouteKind, SlotGuard},
    state::{App, Caller, InsertionStatus, ResponseOwner, ResponseRegistry},
};

const TARGET_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-target");
const ROUTE_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-route");
/// Stateful whole responses are parsed and persisted before they are returned.
const MAX_STATEFUL_WHOLE: usize = 32 << 20;
/// Operation responses are buffered so their shape can be validated before relaying.
const MAX_RESPONSE_OPERATION: usize = 32 << 20;
/// The effort that was used, when the model rejected the requested one.
const EFFORT_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-effort");

/// Serializes continuation preparation and reservation. A reserved active row
/// fences later conversation readers; foreground paths transfer this guard to
/// their response body. Background admission and detached tasks do not hold it.
static STATEFUL_PREPARATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
type PreparationGuard = tokio::sync::MutexGuard<'static, ()>;

/// Client headers that mean something to an engine. Everything else, credentials above all, stays
/// here; without `accept-encoding`, answers arrive uncompressed.
const FORWARDED_HEADERS: [HeaderName; 3] = [
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    HeaderName::from_static("anthropic-beta"),
];

/// Client headers with an id of the conversation, best first. Without one, `prompt_cache_key` in the
/// body is used.
pub(super) const SESSION_HEADERS: [HeaderName; 5] = [
    HeaderName::from_static("x-session-affinity"),
    HeaderName::from_static("x-claude-code-session-id"),
    HeaderName::from_static("x-session-id"),
    HeaderName::from_static("session-id"),
    HeaderName::from_static("session_id"),
];
/// Longer ids are ignored, because they are kept in memory.
pub(super) const MAX_SESSION_ID: usize = 256;

/// Headers about the connection to the upstream rather than about its answer.
const HOP_HEADERS: [HeaderName; 4] = [
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    HeaderName::from_static("keep-alive"),
];

/// An endpoint of the client API.
#[derive(Debug, Clone, Copy)]
pub struct Endpoint {
    pub path: &'static str,
    pub api: Api,
    pub kind: EndpointKind,
    /// Whether the engine generates, which needs a slot.
    pub takes_slot: bool,
}

/// What a backend without the Responses API is asked instead.
const CHAT: Endpoint = Endpoint {
    path: "/v1/chat/completions",
    api: Api::OpenAi,
    kind: EndpointKind::ChatCompletions,
    takes_slot: true,
};

pub async fn handle(
    app: &Arc<App>,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if *app.shutdown.borrow() {
        return shutdown_error().response(endpoint.api);
    }
    // No shutdown race here: graceful shutdown must let stateless requests
    // finish. Stored requests race shutdown only after they own a row, so
    // the drain can claim them promptly (see `forward`).
    match forward(app, endpoint, headers, body).await {
        Ok(response) => response,
        Err(error) => error.response(endpoint.api),
    }
}

/// Waits until shutdown starts. Only stored requests use this: their rows
/// must be claimed by the drain before the database pool closes, while
/// stateless requests are allowed to finish.
async fn shutdown_wait(app: &App) {
    let mut shutdown = app.shutdown.subscribe();
    let _ = shutdown.wait_for(|stop| *stop).await;
}

pub(super) fn shutdown_error() -> ApiError {
    ApiError::Unavailable("the server is shutting down".to_owned())
}

// The preparation guard covers only the critical section that reconstructs and
// reserves state. Upstream and client I/O never hold it.
#[allow(clippy::too_many_lines, clippy::significant_drop_tightening)]
async fn forward(
    app: &Arc<App>,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = app.authenticate(headers, &[endpoint.kind.scope()])?;
    let limit = caller.snapshot.config().server.max_body_mb << 20;
    let body = to_bytes(body, limit).await.map_err(|error| {
        if error.into_inner().is::<LengthLimitError>() {
            ApiError::BodyTooLarge
        } else {
            ApiError::BadRequest("the request body was cut off".to_owned())
        }
    })?;
    let mut body: Map<String, Value> = serde_json::from_slice(&body)
        .map_err(|error| ApiError::BadRequest(format!("the body is not a JSON object: {error}")))?;
    let continuation = endpoint.kind == EndpointKind::Responses
        && ["previous_response_id", "conversation"]
            .into_iter()
            .any(|field| body.get(field).is_some_and(|value| !value.is_null()));
    Box::pin(attachments::check(app, &caller, endpoint, &mut body)).await?;
    let preparation = if continuation {
        Some(STATEFUL_PREPARATION.lock().await)
    } else {
        None
    };
    let stateful = prepare_responses(app, &caller, endpoint, &mut body).await?;
    if endpoint.kind == EndpointKind::ResponsesInputTokens {
        drop(preparation);
        return count(app, &caller, endpoint, headers, body, stateful.as_ref()).await;
    }
    let compact = endpoint.kind == EndpointKind::ResponsesCompact;
    if !compact && !endpoint.takes_slot {
        drop(preparation);
        return count(app, &caller, endpoint, headers, body, None).await;
    }

    let mut recording = Recording::new(&app.metrics, &caller.key.id, endpoint.api);
    recording.record.stream = body.get("stream") == Some(&Value::Bool(true));
    if let Some(Value::String(name)) = body.get("model") {
        recording.requested_model(name);
    }
    if !compact
        && let Some(state) = stateful
            .as_ref()
            .filter(|state| state.background && state.store)
            .cloned()
    {
        // Admission may wait for a slot; a shutdown during that wait must not
        // create a row, but already-registered background work is the drain's
        // concern, not this handler's.
        return tokio::select! {
            () = shutdown_wait(app) => Err(shutdown_error()),
            result = start_background(
                app,
                &caller,
                endpoint,
                headers,
                body,
                recording,
                state,
                preparation,
            ) => result,
        };
    }
    // Foreground stored responses need their active row before generate(), not
    // after the upstream answer. This is the single-flight reservation for
    // conversation continuations and also gives DELETE an invalidation point.
    let mut pending_cleanup = if compact {
        None
    } else {
        match stateful.as_ref().filter(|state| state.store) {
            Some(state) => Some(state.reserve(app, &caller, &recording).await?),
            None => None,
        }
    };
    // A stored continuation now has an active-row reservation which fences
    // siblings. Non-persisting continuations do not need a process-wide lock
    // while they generate or stream. Release it before any upstream I/O.
    drop(preparation);
    let stored = pending_cleanup.is_some();
    let work = async {
        match generate(
            app,
            &caller,
            endpoint,
            headers,
            body,
            &mut recording,
            stateful.as_ref(),
            None,
        )
        .await
        {
            Ok((upstream, slot, hide_usage, hide_progress)) => {
                if let Some(slot) = &slot {
                    recording.track_slot(slot);
                }
                if compact {
                    normalize_operation_response(upstream, endpoint.kind)
                        .await
                        .map(|upstream| (upstream, slot, hide_usage, hide_progress, None))
                } else {
                    match stateful {
                        Some(state) if state.store && state.streaming => state
                            .stream(app, &caller, upstream, &recording, &mut pending_cleanup)
                            .await
                            .map(|(upstream, capture)| {
                                (upstream, slot, hide_usage, hide_progress, capture)
                            }),
                        Some(state) if state.store => state
                            .persist(app, &caller, upstream, &mut recording)
                            .await
                            .map(|upstream| (upstream, slot, hide_usage, hide_progress, None)),
                        Some(_) | None => Ok((upstream, slot, hide_usage, hide_progress, None)),
                    }
                }
            }
            Err(error) => Err(error),
        }
    };
    // Only a request that owns a stored row races shutdown: dropping it lets
    // the drain claim the row before the pool closes. Stateless requests
    // finish normally during graceful shutdown.
    let result = if stored {
        tokio::select! {
            () = shutdown_wait(app) => Err(shutdown_error()),
            result = work => result,
        }
    } else {
        work.await
    };
    match result {
        Ok((upstream, slot, hide_usage, hide_progress, capture)) => {
            // Whole responses have reached their terminal save; streaming
            // responses have transferred cleanup to StatefulCapture.
            if let Some(cleanup) = pending_cleanup.as_mut() {
                cleanup.disarm();
            }
            Ok(respond(
                upstream,
                slot,
                hide_usage,
                hide_progress,
                capture,
                recording,
                app.shutdown.subscribe(),
            ))
        }
        Err(error) => {
            if let Some(cleanup) = pending_cleanup.take() {
                cleanup.cleanup().await;
            }
            recording.record.status = error.status().as_u16();
            recording.finish(Some(error.message()));
            Err(error)
        }
    }
}

/// Starts the target name of an OpenRouter account.
const OPENROUTER_PREFIX: &str = "openrouter:";

/// The upstream answer, its slot, and whether to hide gateway-requested usage and progress events.
type Answer = (reqwest::Response, Option<SlotGuard>, bool, bool);

/// A slot acquired before a background row or detached task exists.
struct Admission {
    backend: Backend,
    slot: SlotGuard,
    route: RouteKind,
}

/// Gets embeddings from OpenRouter.
async fn embed(
    app: &App,
    target: &Target<'_>,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: Map<String, Value>,
    recording: &mut Recording,
) -> Result<Answer, SendError> {
    recording.sent_to(&target.name, target.model, RouteKind::OpenRouter);
    let (response, hide_progress) = send(app, target, endpoint, headers, &mut body).await?;
    Ok((response, None, false, hide_progress))
}

/// Finds a target that answers. Also returns the slot, and whether to hide the usage and progress events.
#[allow(clippy::too_many_arguments)]
async fn generate(
    app: &Arc<App>,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: Map<String, Value>,
    recording: &mut Recording,
    stateful: Option<&Stateful>,
    mut admission: Option<Admission>,
) -> Result<Answer, ApiError> {
    if endpoint.kind == EndpointKind::Embeddings
        && let Some(name) = body.get("model").and_then(Value::as_str)
        && let Some(target) = Target::for_embeddings(caller, name)
    {
        let name = name.to_owned();
        return embed(app, &target, endpoint, headers, body, recording)
            .await
            .map_err(|error| error.for_name(&name));
    }
    let requested = requested_model(caller, &body)?;
    // A stored backend pin is a hard route. Route with that backend's configured
    // model because the request which created it may have used model fallback.
    let model = routing_model(caller, requested, stateful)?;
    let hide_usage =
        endpoint.api == Api::OpenAi && recording.record.stream && ask_for_usage(&mut body);
    if endpoint.kind == EndpointKind::ChatCompletions {
        tool_names::fill_in(&mut body);
    }
    let max_attempts = caller.snapshot.config().routing.max_attempts as usize;
    if let Some(state) = stateful {
        state.drop_replayed_reasoning(&mut body, is_encrypted);
    }
    let attached = Box::pin(attachments::resolve(app, caller, endpoint, &mut body)).await?;
    let hosted = hosted(app, caller, &body).await?;
    let stays_here = has_own_data(endpoint, &body, &hosted);
    let runs_tools = runs_tools(caller, endpoint, &body, &hosted);
    let chat = chat_for(app, caller, endpoint, &body, &hosted, runs_tools, &attached);
    let (with_text, chat) = Box::pin(chat).await?;
    let (mut plan, chat) = plan_for(caller, model, endpoint, headers, &body, stateful, chat);
    let request = with_text.as_ref().unwrap_or(&body);
    let mut translation = Box::pin(Translation::of(app, caller, request, chat, attached)).await?;
    let mut failure = None;
    // Whether nothing else may be tried after the failure.
    let mut is_final = false;
    while plan.tried.len() < max_attempts {
        // Background admission already owns the first slot. Later attempts use
        // the plan normally, including model fallback after a send failure.
        let (backend, slot, route) = if let Some(admission) = admission.take() {
            (admission.backend, admission.slot, admission.route)
        } else {
            let Some(choice) = plan.next().await else {
                break;
            };
            (choice.backend.clone(), choice.slot, choice.route)
        };
        let is_translated =
            !backend.serves(endpoint.api) || (runs_tools && backend.serves(Api::OpenAi));
        if !is_translated
            && (stays_here || translation.as_ref().is_some_and(Translation::has_called))
        {
            // It could not know the results, the vector stores or the containers.
            plan.leave_out(&backend);
            continue;
        }
        let attempt = Attempt {
            app,
            caller,
            backend: &backend,
            slot: &slot,
            route,
            headers,
        };
        let (attempted, has_acted) = match translation.as_mut().filter(|_| is_translated) {
            Some(translation) => {
                let request = with_text.as_ref().unwrap_or(&body);
                translation.ask(&attempt, request, recording).await?
            }
            None => (attempt.ask(endpoint, &mut body, recording).await, false),
        };
        // Another backend would start again, and call the tools once more.
        is_final = has_acted;
        match attempted {
            Ok((response, hide_progress)) => {
                return Ok((response, Some(slot), hide_usage, hide_progress));
            }
            Err(error) => {
                report_dead(app, caller, slot.pool(), &error).await;
                // The client has waited long enough, and another try could take as long again.
                is_final |= matches!(error, SendError::TimedOut);
                failure = Some(error);
                if is_final {
                    break;
                }
                plan.tried.push(backend.id.clone());
            }
        }
    }
    if !is_final
        && !stays_here
        && !translation.as_ref().is_some_and(Translation::has_called)
        && let Some(target) = Target::openrouter(caller, endpoint)
    {
        // Reasoning of a local engine means nothing to the provider's model.
        if let Some(state) = stateful {
            state.drop_replayed_reasoning(&mut body, |_| true);
        }
        recording.sent_to(&target.name, target.model, RouteKind::OpenRouter);
        return match send(app, &target, endpoint, headers, &mut body).await {
            Ok((response, hide_progress)) => Ok((response, None, hide_usage, hide_progress)),
            Err(error) => Err(error.for_client(model)),
        };
    }
    Err(match failure {
        Some(error) => error.for_client(model),
        None if plan.is_only_full() => ApiError::Busy,
        None => plan.unsupported().unwrap_or_else(|| unavailable(model)),
    })
}

/// Notes that a backend is dead if it could not be reached.
pub(super) async fn report_dead(app: &App, caller: &Caller, pool: &Pool, error: &SendError) {
    if let SendError::Connect(reason) = error
        && caller.snapshot.config().health.mark_dead_on_connect_error
    {
        health::report(app, pool, &Err(reason.clone())).await;
    }
}

/// A request for backends that have no Responses API or not the tools.
struct Translation {
    chat: Map<String, Value>,
    servers: Arc<Servers>,
    /// Where code runs, if the request has the tool.
    session: Option<Arc<Session>>,
    /// Only if it has to do with MCP servers. The request itself stays as it is, for the other
    /// backends.
    preparation: Option<Preparation>,
}

impl Translation {
    /// The one of a request that can be translated.
    async fn of(
        app: &Arc<App>,
        caller: &Caller,
        body: &Map<String, Value>,
        chat: Option<Map<String, Value>>,
        attached: Attached,
    ) -> Result<Option<Self>, ApiError> {
        match chat {
            Some(chat) => {
                let session = Session::new(app, caller, body, attached).await?;
                Self::new(caller, body, chat, session).await.map(Some)
            }
            None => Ok(None),
        }
    }

    /// Lists the tools of MCP servers, unless the history has them.
    async fn new(
        caller: &Caller,
        body: &Map<String, Value>,
        chat: Map<String, Value>,
        session: Option<Session>,
    ) -> Result<Self, ApiError> {
        let servers = Servers::find(caller, body).map_err(ApiError::BadRequest)?;
        let mut translation = Self {
            chat,
            servers: Arc::new(servers),
            session: session.map(Arc::new),
            preparation: responses_chat::needs_mcp(body).then(|| Preparation::new(body)),
        };
        let Some(preparation) = &mut translation.preparation else {
            return Ok(translation);
        };
        let labels = preparation.unlisted();
        let lists = labels.iter().map(|label| translation.servers.tools(label));
        for (label, tools) in labels.iter().zip(join_all(lists).await) {
            let tools = tools.map_err(|error| {
                ApiError::Unavailable(format!(
                    "the tools of the MCP server {label:?} could not be listed: {error}"
                ))
            })?;
            preparation.list(label, &tools);
        }
        if !labels.is_empty() {
            translation.translate()?;
        }
        Ok(translation)
    }

    /// Whether tools of MCP servers were called or code ran. This must not happen again.
    fn has_called(&self) -> bool {
        self.calls() > 0
    }

    fn calls(&self) -> usize {
        self.servers.called() + self.session.as_ref().map_or(0, |session| session.ran())
    }

    /// Calls the tools that the user has approved, unless that was done for another backend.
    async fn run_approved(&mut self) -> Result<(), ApiError> {
        let Some(preparation) = &mut self.preparation else {
            return Ok(());
        };
        let before = preparation.items.len();
        let servers = &self.servers;
        preparation
            .run_approved(async |call| {
                servers
                    .call(&call.server, &call.tool, &call.arguments)
                    .await
            })
            .await
            .map_err(|error| ApiError::BadRequest(error.to_string()))?;
        if preparation.items.len() > before {
            self.translate()?;
        }
        Ok(())
    }

    fn translate(&mut self) -> Result<(), ApiError> {
        if let Some(preparation) = &self.preparation {
            self.chat = responses_chat::to_chat(&preparation.request, &Hosted::ALL)
                .map_err(|error| ApiError::BadRequest(error.to_string()))?;
        }
        Ok(())
    }

    /// Asks a backend, and turns its answer into one to the request. Also tells whether tools of MCP
    /// servers were called or code ran after its first answer.
    ///
    /// # Errors
    ///
    /// If the history is wrong. Then no backend can help.
    async fn ask(
        &mut self,
        attempt: &Attempt<'_>,
        body: &Map<String, Value>,
        recording: &mut Recording,
    ) -> Result<(Asked, bool), ApiError> {
        Box::pin(self.run_approved()).await?;
        let asked = attempt.ask(CHAT, &mut self.chat, recording).await;
        let response = match asked {
            Ok((response, _)) => response,
            Err(error) => return Ok((Err(error), false)),
        };
        let (request, items) = self
            .preparation
            .as_ref()
            .map_or((body, Vec::new()), |p| (&p.request, p.items.clone()));
        let before = self.calls();
        let answer = responses_chat::from_chat(
            response,
            request,
            items,
            attempt.tools(Arc::clone(&self.servers), self.session.clone()),
        );
        let answer = Box::pin(answer).await;
        // Progress and usage chunks do not get through the translation.
        let answer = answer.map(|response| (response, false));
        Ok((answer, self.calls() > before))
    }
}

/// What a backend answered, and whether to hide the progress events.
type Asked = Result<(reqwest::Response, bool), SendError>;

/// A backend that gave a slot.
struct Attempt<'a> {
    app: &'a Arc<App>,
    caller: &'a Caller,
    backend: &'a Backend,
    slot: &'a SlotGuard,
    route: RouteKind,
    headers: &'a HeaderMap,
}

impl Attempt<'_> {
    fn tools(&self, servers: Arc<Servers>, session: Option<Arc<Session>>) -> Tools {
        Tools {
            app: Arc::clone(self.app),
            caller: self.caller.clone(),
            backend: self.backend.clone(),
            headers: self.headers.clone(),
            servers,
            session,
        }
    }

    /// Asks the backend.
    ///
    /// `send` returns on headers alone, and the client gets those headers as soon as `respond` returns —
    /// before any body chunk is read. When the gateway (not the client) asked for progress, a progress
    /// chunk during prefill would therefore commit a 200 before the first answer, and a backend dying
    /// mid-prefill would cut the stream instead of failing over. Hold the answer here, before headers
    /// reach the client, until the first answer-bearing chunk. Progress chunks are still measured while
    /// held, so the slot's prompt tokens stay visible; the first visible chunk is not delayed, because
    /// progress chunks would have been hidden anyway. When the client asked for progress, it streams
    /// live and this hold is skipped.
    async fn ask(
        &self,
        endpoint: Endpoint,
        question: &mut Map<String, Value>,
        recording: &mut Recording,
    ) -> Asked {
        let target = Target::local(self.backend, endpoint);
        recording.sent_to(&target.name, target.model, self.route);
        let (response, hide_progress) =
            send(self.app, &target, endpoint, self.headers, question).await?;
        if !hide_progress || !response.status().is_success() || !is_sse(response.headers()) {
            return Ok((response, hide_progress));
        }
        recording.track_slot(self.slot);
        let response = peek_before_first_answer(response, recording).await?;
        Ok((response, hide_progress))
    }
}

/// Runs the tools of a response, and goes on with it after that.
struct Tools {
    app: Arc<App>,
    caller: Caller,
    /// The one that has the slot.
    backend: Backend,
    headers: HeaderMap,
    servers: Arc<Servers>,
    session: Option<Arc<Session>>,
}

impl Tools {
    fn config(&self) -> &WebSearch {
        &self.caller.snapshot.config().web_search
    }
}

impl responses_chat::Gateway for Tools {
    async fn ask(&self, mut chat: Map<String, Value>) -> Result<reqwest::Response, SendError> {
        let target = Target::local(&self.backend, CHAT);
        let sent = send(&self.app, &target, CHAT, &self.headers, &mut chat).await;
        sent.map(|(response, _)| response)
    }

    async fn search(&self, query: &str, domains: &[String]) -> Option<Vec<Value>> {
        web_search::search(&self.app.http, self.config(), query, domains).await
    }

    fn max_searches(&self) -> usize {
        self.config().max_searches as usize
    }

    async fn search_files(&self, query: &str, options: &FileSearch) -> Option<Vec<Value>> {
        vector_stores::search_for_model(&self.app, &self.caller, query, options).await
    }

    fn max_file_searches(&self) -> usize {
        self.caller.snapshot.config().file_search.max_searches as usize
    }

    fn container(&self) -> String {
        let session = self.session.as_ref();
        session.map_or_else(String::new, |session| session.container())
    }

    fn made(&self) -> Vec<Made> {
        let session = self.session.as_ref();
        session.map_or_else(Vec::new, |session| session.made())
    }

    async fn run(&self, code: &str) -> Executed {
        match &self.session {
            Some(session) => session.run(code).await,
            None => Executed {
                container: String::new(),
                output: Err("there is no sandbox".to_owned()),
            },
        }
    }

    fn max_runs(&self) -> usize {
        self.caller.snapshot.config().code_interpreter.max_calls as usize
    }

    async fn draw(&self, order: Order) -> Result<Drawn, String> {
        pictures::draw(&self.app, &self.caller, order).await
    }

    async fn call(&self, call: &McpCall) -> Result<String, mcp_client::Error> {
        let servers = &self.servers;
        servers
            .call(&call.server, &call.tool, &call.arguments)
            .await
    }
}

/// Which tools the gateway can run for the caller, or why not.
async fn hosted(app: &App, caller: &Caller, body: &Map<String, Value>) -> Result<Hosted, ApiError> {
    let search = if caller.snapshot.config().web_search.url.is_none() {
        Err(responses_chat::NO_SEARCH_ENGINE.to_owned())
    } else if !caller.key.may_search_web() {
        Err(responses_chat::NO_SEARCH_ALLOWED.to_owned())
    } else {
        Ok(())
    };
    let image = if responses_chat::needs_images(body) {
        pictures::may_draw(caller, responses_chat::image_model(body))
    } else {
        Ok(())
    };
    let mcp = Servers::find(caller, body).map(|_| ());
    let tools = responses_chat::file_search_tools(body);
    let files = vector_stores::check(app, caller, &tools).await?;
    let code = containers::check(app, caller, body).await?;
    Ok(Hosted {
        search,
        image,
        mcp,
        files,
        code,
    })
}

/// Whether a request is to work with vector stores or containers of the gateway, which `OpenRouter`
/// does not have.
fn has_own_data(endpoint: Endpoint, body: &Map<String, Value>, hosted: &Hosted) -> bool {
    let searches = hosted.files.is_ok() && !responses_chat::file_search_tools(body).is_empty();
    let runs = hosted.code.is_ok() && containers::has_own_data(body);
    endpoint.kind == EndpointKind::Responses && (searches || runs)
}

/// Whether the gateway takes care of tools that engines do not know in a request or its history. Then even backends with a
/// Responses API of their own get a translated one.
fn runs_tools(
    caller: &Caller,
    endpoint: Endpoint,
    body: &Map<String, Value>,
    hosted: &Hosted,
) -> bool {
    let searches =
        caller.snapshot.config().web_search.url.is_some() && responses_chat::needs_search(body);
    let draws = hosted.image.is_ok() && responses_chat::needs_images(body);
    let calls = !caller.snapshot.config().mcp_servers.is_empty()
        && hosted.mcp.is_ok()
        && responses_chat::needs_mcp(body);
    let clicks = responses_chat::needs_computer(body);
    let reads = hosted.files.is_ok() && responses_chat::needs_file_search(body);
    let runs = hosted.code.is_ok() && responses_chat::needs_code(body);
    endpoint.kind == EndpointKind::Responses
        && (searches || draws || calls || clicks || reads || runs)
}

/// What to ask the backends that have no Responses API, or why they cannot be asked. Also the request
/// that belongs to it, if it is not the same because of files in it.
async fn chat_for(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    body: &Map<String, Value>,
    hosted: &Hosted,
    runs_tools: bool,
    attached: &Attached,
) -> Result<(Option<Map<String, Value>>, Option<Chat>), ApiError> {
    if endpoint.kind != EndpointKind::Responses {
        return Ok((None, None));
    }
    let mut backends = caller.snapshot.config().backends.iter();
    let is_needed =
        runs_tools || backends.any(|backend| backend.enabled && backend.emulates_responses());
    let with_text = if is_needed {
        attachments::with_text(app, body, attached).await
    } else {
        Ok(None)
    };
    let (with_text, chat) = match with_text {
        Ok(with_text) => {
            let chat = responses_chat::to_chat(with_text.as_ref().unwrap_or(body), hosted);
            (with_text, chat.map_err(|error| error.to_string()))
        }
        Err(error) => (None, Err(error.message())),
    };
    check_own(has_own_data(endpoint, body, hosted), &chat)?;
    Ok((with_text, Some(chat)))
}

/// A translated request, or why there is none.
type Chat = Result<Map<String, Value>, String>;

/// A request that works with vector stores or containers of the gateway has to be translated,
/// whatever the backends can do.
fn check_own(stays_here: bool, chat: &Chat) -> Result<(), ApiError> {
    match chat {
        Err(why) if stays_here => Err(ApiError::BadRequest(why.clone())),
        _ => Ok(()),
    }
}

/// Where a request for text may go, and what to ask the backends that have no Responses API.
fn plan_for<'a>(
    caller: &'a Caller,
    model: &'a Model,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: &Map<String, Value>,
    stateful: Option<&Stateful>,
    chat: Option<Chat>,
) -> (Plan<'a>, Option<Map<String, Value>>) {
    let (session, needs) = if endpoint.kind == EndpointKind::Embeddings {
        // No engine gets faster by seeing a text again.
        (None, modality::of_embeddings(body))
    } else {
        (session_id(headers, body), modality::of_text(body))
    };
    let mut plan = Plan::new(
        &caller.snapshot,
        &caller.key,
        model,
        endpoint.api,
        endpoint.kind,
        session,
    )
    .requiring(needs);
    if let Some(backend) = stateful.and_then(|state| state.backend_id.as_deref()) {
        plan = plan.with_pinned_backend(backend.to_owned());
        if Target::openrouter(caller, endpoint).is_some() {
            plan = plan.waiting_like_a_session();
        }
    }
    match chat {
        None => (plan, None),
        Some(Ok(chat)) => (plan, Some(chat)),
        Some(Err(why)) => (plan.without_emulation(why), None),
    }
}

/// The client's id of the conversation.
fn session_id<'a>(headers: &'a HeaderMap, body: &'a Map<String, Value>) -> Option<&'a str> {
    SESSION_HEADERS
        .iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .chain(body.get("prompt_cache_key").and_then(Value::as_str))
        .find(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID)
}

/// Uses the configured model of a stored backend when a continuation is pinned.
/// The original requested model remains the client-facing and persisted model.
fn routing_model<'a>(
    caller: &'a Caller,
    requested: &'a Model,
    stateful: Option<&Stateful>,
) -> Result<&'a Model, ApiError> {
    let Some(backend_id) = stateful.and_then(|state| state.backend_id.as_deref()) else {
        return Ok(requested);
    };
    let backend = caller
        .snapshot
        .config()
        .backends
        .iter()
        .find(|backend| backend.id == backend_id)
        .ok_or_else(|| {
            ApiError::ResponseConflict("the stored response backend is not configured".to_owned())
        })?;
    let model = caller.snapshot.model_named(&backend.model).ok_or_else(|| {
        ApiError::ResponseConflict("the stored response backend has no configured model".to_owned())
    })?;
    if !caller.key.allows(&model.name) {
        return Err(ApiError::ModelNotFound(model.name.clone()));
    }
    Ok(model)
}

/// Makes a stream end with its token counts. Returns whether that was our wish and not the client's.
fn ask_for_usage(body: &mut Map<String, Value>) -> bool {
    let options = body
        .entry("stream_options")
        .or_insert_with(|| Value::Object(Map::new()));
    if options.is_null() {
        *options = Value::Object(Map::new());
    }
    // Anything else is the client's mistake, which the engine will report.
    let Some(options) = options.as_object_mut() else {
        return false;
    };
    options.insert("include_usage".to_owned(), true.into()) != Some(Value::Bool(true))
}

/// Whether the backends in question answer Responses requests, but none by itself.
fn has_only_emulation(caller: &Caller, model: &Model, pinned: Option<&str>) -> bool {
    let backends = caller.snapshot.config().backends.iter();
    let able: Vec<_> = backends
        .filter(|backend| backend.enabled && backend.model == model.name)
        .filter(|backend| pinned.is_none_or(|id| backend.id == id))
        .filter(|backend| backend.serves(Api::Responses) || backend.emulates_responses())
        .collect();
    !able.is_empty() && !able.iter().any(|backend| backend.serves(Api::Responses))
}

/// Counts tokens on a backend of the requested model. This needs no slot, and no other model could
/// stand in, because it may count differently.
async fn count(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: Map<String, Value>,
    stateful: Option<&Stateful>,
) -> Result<Response, ApiError> {
    let requested = requested_model(caller, &body)?;
    let model = routing_model(caller, requested, stateful)?;
    if let Some(state) = stateful {
        state.drop_replayed_reasoning(&mut body, is_encrypted);
    }
    let pinned = stateful.and_then(|state| state.backend_id.as_deref());
    if endpoint.api == Api::Responses && has_only_emulation(caller, model, pinned) {
        return Err(ApiError::no_responses_operation(&model.name));
    }
    Box::pin(attachments::resolve(app, caller, endpoint, &mut body)).await?;
    let mut result = Err(unavailable(model));
    let candidates = router::candidates(
        &caller.snapshot,
        &model.name,
        endpoint.api,
        endpoint.kind,
        &[],
    );
    for (backend, _) in candidates
        .into_iter()
        .filter(|(backend, _)| pinned.is_none_or(|backend_id| backend.id == backend_id))
    {
        let target = Target::local(backend, endpoint);
        match send(app, &target, endpoint, headers, &mut body).await {
            Ok((upstream, _)) => {
                let upstream = if endpoint.kind == EndpointKind::ResponsesInputTokens {
                    normalize_operation_response(upstream, endpoint.kind).await?
                } else {
                    upstream
                };
                let mut response = head(&upstream, &backend.id, RouteKind::Primary);
                *response.body_mut() = Body::from_stream(upstream.bytes_stream());
                return Ok(response);
            }
            Err(error) => result = Err(error.for_client(model)),
        }
    }
    result
}

/// A compaction operation must contain the compaction item itself, not an
/// ordinary Responses output which happens to have a usage object. The result
/// may also retain valid messages and tool-call items around that item.
fn validate_compaction_items(answer: &Value) -> Result<(), ApiError> {
    let items = responses::output_items(answer).map_err(|_| invalid_upstream())?;
    if !items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
    {
        return Err(invalid_upstream());
    }
    // Reuse the existing item validation rather than accepting merely correctly
    // named objects with missing or malformed required fields.
    for item in items {
        responses::output_item_to_response_input(item).map_err(|_| invalid_upstream())?;
    }
    Ok(())
}

/// Buffers and validates the whole-body Responses operations. Error responses are
/// relayed as they arrived, including an upstream's unsupported-operation 404.
async fn normalize_operation_response(
    upstream: reqwest::Response,
    kind: EndpointKind,
) -> Result<reqwest::Response, ApiError> {
    if !upstream.status().is_success()
        || !matches!(
            kind,
            EndpointKind::ResponsesInputTokens | EndpointKind::ResponsesCompact
        )
    {
        return Ok(upstream);
    }
    if is_sse(upstream.headers()) {
        return Err(invalid_upstream());
    }
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    let bytes = to_bytes(
        Body::from_stream(upstream.bytes_stream()),
        MAX_RESPONSE_OPERATION,
    )
    .await
    .map_err(|error| {
        tracing::warn!("could not read upstream Responses operation within its limit: {error}");
        invalid_upstream()
    })?;
    let mut answer: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_upstream())?;
    let object = answer.as_object().ok_or_else(invalid_upstream)?;
    match kind {
        EndpointKind::ResponsesInputTokens => {
            if object.get("input_tokens").and_then(Value::as_u64).is_none() {
                return Err(invalid_upstream());
            }
        }
        EndpointKind::ResponsesCompact => {
            validate_compaction_items(&answer)?;
            let usage = object
                .get("usage")
                .and_then(Value::as_object)
                .ok_or_else(invalid_upstream)?;
            for field in ["input_tokens", "output_tokens", "total_tokens"] {
                if usage.get(field).and_then(Value::as_u64).is_none() {
                    return Err(invalid_upstream());
                }
            }
        }
        _ => unreachable!("only Responses operations are normalized"),
    }
    let object = answer.as_object_mut().ok_or_else(invalid_upstream)?;
    object.insert(
        "object".to_owned(),
        if kind == EndpointKind::ResponsesInputTokens {
            "response.input_tokens"
        } else {
            "response.compaction"
        }
        .into(),
    );
    let body = serde_json::to_vec(&answer).map_err(|_| invalid_upstream())?;
    headers.remove(header::CONTENT_ENCODING);
    headers.remove(header::ETAG);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Ok(length) = HeaderValue::from_str(&body.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, length);
    }
    let mut response = Response::new(());
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response.map(|()| body).into())
}

/// The state needed to turn one upstream Responses response into a stored response.
#[derive(Clone)]
struct Stateful {
    id: String,
    streaming: bool,
    background: bool,
    store: bool,
    responses_days: u32,
    created_at: i64,
    parent_response_id: Option<String>,
    conversation_id: Option<String>,
    conversation_version: Option<i64>,
    conversation_generation: Option<String>,
    backend_id: Option<String>,
    requested_model: String,
    original_request: Value,
    upstream_input: Vec<Value>,
    /// Only the new input, not the reconstructed history, for conversation items.
    new_input: Vec<Value>,
    /// IDs already present in the conversation, used to allocate collisions.
    conversation_item_ids: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupAttempt {
    Cleaned,
    Retry,
    Unsafe,
}

/// Owns cleanup for a response row from before insertion through terminal
/// persistence. The guard is deliberately armed before the first database await.
/// Its registry entry survives drop/retry handoffs until the row is terminal or
/// the insertion is known not to have created an owned row.
struct PendingCleanup {
    db: Db,
    responses: Arc<ResponseRegistry>,
    owner: ResponseOwner,
    state: Stateful,
    row: NewResponse,
    armed: bool,
}

impl PendingCleanup {
    /// Registers a reservation before insertion. `None` means shutdown has
    /// closed admissions, so no insert should be started.
    fn new(app: &App, state: Stateful, row: NewResponse) -> Option<Self> {
        let snapshot = state.snapshot("failed", row.response.as_ref());
        let owner = app
            .responses
            .register_response(row.clone(), snapshot, state.responses_days)?;
        Some(Self {
            db: app.db.clone(),
            responses: app.responses.clone(),
            owner,
            state,
            row,
            armed: true,
        })
    }

    fn mark_insertion(&self, status: InsertionStatus) {
        self.responses.mark_insertion(self.owner, status);
    }

    fn disarm(&mut self) {
        if self.armed {
            self.armed = false;
            self.responses.clear_cleanup_schedule(self.owner);
            self.responses.unregister_response(self.owner);
        }
    }

    /// Stops this guard without forgetting the row. Shutdown can still claim it
    /// if an attachment change made normal cleanup unsafe.
    fn retain_owner(&mut self) {
        self.armed = false;
        self.responses.clear_cleanup_schedule(self.owner);
    }

    async fn cleanup_once(&mut self, snapshot: Value) -> CleanupAttempt {
        if !self.armed {
            return CleanupAttempt::Cleaned;
        }
        self.responses.update_snapshot(self.owner, snapshot.clone());
        let attempt =
            finalize_failed(&self.db, &self.row, snapshot, self.state.responses_days).await;
        match attempt {
            CleanupAttempt::Cleaned => self.disarm(),
            CleanupAttempt::Retry => {}
            CleanupAttempt::Unsafe => {
                // Changing attachments is not a transient database failure. Do
                // not overwrite a row which may now belong to another turn.
                self.retain_owner();
                tracing::warn!(
                    response_id = self.row.id,
                    "refusing to clean up a Responses row with changed attachments"
                );
            }
        }
        attempt
    }

    /// Hands a transient failure to a registered task which owns the same
    /// registry entry. If shutdown has started, leave the guard armed for the
    /// drain instead of detaching untracked work.
    fn retry(&mut self) -> bool {
        if !self.armed {
            return true;
        }
        if self.responses.is_closing() {
            return true;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        // Spawning from `Drop` while tokio is shutting a task down can drop
        // the new task synchronously, whose guard would retry and spawn
        // again, recursing until the stack overflows. Claim the handoff
        // once per owner; the spawned task releases the claim when it
        // actually starts, so an abort during real work can hand off again.
        if !self.responses.try_schedule_cleanup(self.owner) {
            self.armed = false;
            return true;
        }
        let task_id = self.responses.allocate_task();
        let responses = self.responses.clone();
        let finish = responses.task_finish(task_id);
        let mut cleanup = Self {
            db: self.db.clone(),
            responses: self.responses.clone(),
            owner: self.owner,
            state: self.state.clone(),
            row: self.row.clone(),
            armed: true,
        };
        // Transfer ownership without unregistering the row. The new task owns
        // the only armed guard from this point onward.
        self.armed = false;
        let (start_sender, start_receiver) = oneshot::channel();
        let task = runtime.spawn(async move {
            let _finish = finish;
            // Registration happens before this signal. If the sender was
            // dropped, still run cleanup rather than abandoning the row.
            let _ = start_receiver.await;
            responses.clear_cleanup_schedule(cleanup.owner);
            cleanup.retry_loop().await;
        });
        if task.is_finished() {
            // The future was dropped synchronously during spawn (tokio
            // shutting a task down while its runtime task list is closed),
            // so it will never clear the claim itself. Do not register a
            // dead handle; the owner stays registered for the drain.
            self.responses.clear_cleanup_schedule(self.owner);
        } else if !self.responses.register_cleanup(task_id, self.owner, task) {
            // A rejected registration means the task was aborted before its
            // start signal. The guard's Drop leaves the owner registered
            // for the drain; release the claim so that path stays visible.
            self.responses.clear_cleanup_schedule(self.owner);
        }
        let _ = start_sender.send(());
        true
    }

    async fn retry_loop(&mut self) {
        let mut delay = Duration::from_millis(50);
        loop {
            let snapshot = self.state.snapshot("failed", self.row.response.as_ref());
            match self.cleanup_once(snapshot).await {
                CleanupAttempt::Cleaned | CleanupAttempt::Unsafe => return,
                CleanupAttempt::Retry => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            }
        }
    }

    async fn cleanup_with_retry(&mut self, snapshot: Value) {
        // The retry loop rebuilds snapshots from the row. Retain the specific
        // failure (including its error object) rather than losing it here.
        self.row.response = Some(snapshot.clone());
        if self.cleanup_once(snapshot).await == CleanupAttempt::Retry {
            if self.state.background {
                // Keep the registered background JoinHandle alive until the row
                // reaches a terminal state. If that task is aborted, Drop hands
                // the same owner to a registered cleanup task (unless draining).
                self.retry_loop().await;
            } else if !self.retry() {
                tracing::warn!(
                    response_id = self.row.id,
                    "could not schedule Responses cleanup retry"
                );
            }
        }
    }

    /// Runs normal error cleanup to completion. A transient failure is handed
    /// to an owned retry loop; setup cancellation can still use Drop's retry.
    async fn cleanup(mut self) {
        let snapshot = self.state.snapshot("failed", self.row.response.as_ref());
        self.cleanup_with_retry(snapshot).await;
    }
}

/// A terminal snapshot waiting for SSE encoding and its atomic save.
struct PendingTerminal {
    response: Value,
    output: Vec<Value>,
    status: String,
    event: Value,
}

struct StatefulCapture {
    state: Stateful,
    cleanup: PendingCleanup,
    snapshot: Option<Value>,
    output: BTreeMap<usize, Value>,
    done_output: HashSet<usize>,
    pending_terminal: Option<PendingTerminal>,
    invalid: bool,
    finished: bool,
}

impl StatefulCapture {
    fn rewrite_event_ids(&self, event: &mut Value) -> bool {
        let Some(object) = event.as_object_mut() else {
            return false;
        };
        let response_id_changed = if object.contains_key("response_id") {
            object.insert("response_id".to_owned(), self.state.id.clone().into());
            true
        } else {
            false
        };
        let conversation_id_changed =
            if object.contains_key("conversation_id") || object.contains_key("conversation") {
                if let Some(conversation_id) = self.state.conversation_id.as_deref() {
                    if object.contains_key("conversation_id") {
                        object.insert("conversation_id".to_owned(), conversation_id.into());
                    }
                    if let Some(conversation) = object.get_mut("conversation") {
                        match conversation {
                            Value::Object(conversation) => {
                                conversation.insert("id".to_owned(), conversation_id.into());
                            }
                            Value::String(_) => *conversation = conversation_id.into(),
                            Value::Null => *conversation = json!({"id": conversation_id}),
                            _ => {}
                        }
                    }
                } else {
                    object.remove("conversation_id");
                    object.remove("conversation");
                }
                true
            } else {
                false
            };
        let previous_id_changed = if object.contains_key("previous_response_id") {
            if let Some(parent_id) = self.state.parent_response_id.as_deref() {
                object.insert("previous_response_id".to_owned(), parent_id.into());
            } else {
                object.remove("previous_response_id");
            }
            true
        } else {
            false
        };
        let state_changed = if object.contains_key("store") || object.contains_key("background") {
            if object.contains_key("store") {
                object.insert("store".to_owned(), self.state.store.into());
            }
            if object.contains_key("background") {
                object.insert("background".to_owned(), self.state.background.into());
            }
            true
        } else {
            false
        };
        response_id_changed || conversation_id_changed || previous_id_changed || state_changed
    }

    fn event_with_response(&self, event: &Value, response: Value) -> Value {
        let mut event = event.clone();
        if let Some(object) = event.as_object_mut() {
            object.insert("response".to_owned(), response);
        }
        self.rewrite_event_ids(&mut event);
        event
    }

    fn merge_snapshot(&self, terminal: Value) -> Value {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return terminal;
        };
        let mut merged = snapshot.clone();
        if let (Some(base), Some(terminal)) = (merged.as_object_mut(), terminal.as_object()) {
            for (key, value) in terminal {
                base.insert(key.clone(), value.clone());
            }
        }
        merged
    }

    fn terminal_output(&self, response: &mut Value) -> Result<(), responses::Error> {
        let completed = response.get("status").and_then(Value::as_str) == Some("completed");
        let captured = self
            .output
            .iter()
            .filter(|(index, _)| !completed || self.done_output.contains(index))
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>();
        let captured = (!captured.is_empty()).then(|| Value::Array(captured));
        match response.get("output") {
            None => {
                response["output"] = captured.ok_or(responses::Error::MissingOutput)?;
            }
            Some(Value::Array(items)) => {
                let empty = items.is_empty();
                if empty && !self.output.is_empty() {
                    if let Some(output) = captured {
                        response["output"] = output;
                    } else if completed {
                        return Err(responses::Error::MissingOutput);
                    }
                }
            }
            Some(_) => return Err(responses::Error::MissingOutput),
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn inspect(&mut self, event: Value) -> Option<Value> {
        if self.finished || self.invalid || !event.is_object() {
            if !event.is_object() {
                self.invalid = true;
            }
            return None;
        }
        let kind = event.get("type").and_then(Value::as_str);
        if kind.is_none() {
            self.invalid = true;
            return None;
        }
        if matches!(
            kind,
            Some("response.output_item.added" | "response.output_item.done")
        ) {
            let index = event
                .get("output_index")
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok());
            let item = event.get("item").filter(|item| item.is_object());
            let (Some(index), Some(item)) = (index, item) else {
                self.invalid = true;
                return None;
            };
            self.output.insert(index, item.clone());
            if kind == Some("response.output_item.done") {
                self.done_output.insert(index);
            }
        }

        if let Some(terminal) = terminal_event(&event) {
            let response = if responses::TerminalEvent::of(&event).is_some() {
                responses::terminal_response(&event).ok().flatten()
            } else {
                event.get("response").filter(|value| value.is_object())
            };
            let Some(response) = response else {
                self.invalid = true;
                return None;
            };
            let response = response.clone();
            let reported_status = response.get("status").cloned();
            let response = self.merge_snapshot(response);
            let Ok(mut response) = self.state.normalize_response(&response) else {
                self.invalid = true;
                return None;
            };
            let expected = terminal_status(terminal);
            match reported_status {
                None | Some(Value::Null) => response["status"] = expected.into(),
                Some(Value::String(status)) if status == expected => {}
                Some(_) => {
                    self.invalid = true;
                    return None;
                }
            }
            response["status"] = expected.into();
            if expected != "completed" && response.get("output").is_none() {
                response["output"] = json!([]);
            }
            if expected == "failed" {
                if response.get("error").is_none() {
                    if let Some(error) = response.get("last_error").cloned() {
                        response["error"] = error;
                    } else if kind == Some("response.error") {
                        response["error"] = json!({
                            "code": "server_error",
                            "message": "the backend returned a response error"
                        });
                    }
                }
                if let Some(object) = response.as_object_mut() {
                    object.remove("last_error");
                }
            }
            if self.terminal_output(&mut response).is_err() {
                self.invalid = true;
                return None;
            }
            let event = if kind == Some("response.error") {
                let mut event = event;
                event["type"] = "response.failed".into();
                event
            } else {
                event
            };
            let Ok((output, status)) = response_parts(&response) else {
                self.invalid = true;
                return None;
            };
            response["status"] = status.clone().into();
            let rewritten = self.event_with_response(&event, response.clone());
            // Do not commit a terminal snapshot until the rewritten event has
            // also been encoded. A bad SSE event name must be able to produce a
            // failure event instead of leaving a completed row with no terminal
            // event for the client.
            self.pending_terminal = Some(PendingTerminal {
                response,
                output,
                status,
                event: rewritten.clone(),
            });
            Some(rewritten)
        } else if matches!(kind, Some("response.created" | "response.in_progress"))
            || event.get("response").is_some()
        {
            let Some(response) = event.get("response").filter(|value| value.is_object()) else {
                self.invalid = true;
                return None;
            };
            let response = response.clone();
            if matches!(kind, Some("response.created" | "response.in_progress")) {
                self.snapshot = Some(response.clone());
            }
            let Ok(response) = self.state.normalize_response(&response) else {
                self.invalid = true;
                return None;
            };
            Some(self.event_with_response(&event, response))
        } else {
            // Even an event which needs no identifier rewrite is returned for
            // canonical encoding. Passing the original bytes through would
            // allow a misleading upstream `event:` field to survive.
            let mut rewritten = event;
            self.rewrite_event_ids(&mut rewritten);
            Some(rewritten)
        }
    }

    fn failure_snapshot(&self, message: &str) -> Value {
        let mut response = self.state.snapshot("failed", self.snapshot.as_ref());
        response["status"] = "failed".into();
        response["error"] = json!({
            "code": "server_error",
            "message": message
        });
        if let Some(object) = response.as_object_mut() {
            object.remove("last_error");
        }
        response
    }

    async fn mark_failed(&mut self, snapshot: Value) {
        self.cleanup.cleanup_with_retry(snapshot).await;
    }

    /// Commits a terminal snapshot after its event has been encoded. If the
    /// save loses a race or fails, replace it with an active-only failure update
    /// and emit the corresponding failure event.
    async fn commit_terminal(&mut self, pending: PendingTerminal, encoded: Vec<u8>) -> Bytes {
        let PendingTerminal {
            response,
            output,
            status,
            event: rewritten,
        } = pending;
        match self
            .state
            .save_response_with_cleanup(
                &self.cleanup.db,
                &self.cleanup.row,
                &response,
                &output,
                &status,
            )
            .await
        {
            Ok(()) => {
                self.cleanup.disarm();
                self.finished = true;
                Bytes::from(encoded)
            }
            Err(error) => {
                tracing::warn!("could not persist streamed Responses response: {error:?}");
                let mut failed_response = self.state.snapshot("failed", Some(&response));
                failed_response["status"] = "failed".into();
                failed_response["error"] = json!({
                    "code": "server_error",
                    "message": "the response could not be stored"
                });
                if let Some(object) = failed_response.as_object_mut() {
                    object.remove("last_error");
                }
                let mut failed = rewritten;
                failed["type"] = "response.failed".into();
                failed["response"] = failed_response.clone();
                self.mark_failed(failed_response).await;
                self.finished = true;
                Bytes::from(encode_stateful_event(&failed))
            }
        }
    }

    /// Emits one gateway terminal event and finalizes the pending row. Once
    /// this has happened, no later upstream event is allowed through.
    async fn fail(&mut self, message: &str) -> Bytes {
        if self.finished {
            return Bytes::new();
        }
        self.pending_terminal = None;
        let response = self.failure_snapshot(message);
        let event = self.event_with_response(&json!({"type": "response.failed"}), response.clone());
        self.mark_failed(response).await;
        self.finished = true;
        Bytes::from(encode_stateful_event(&event))
    }

    /// Finalizes storage when the client connection fails before a terminal
    /// event can be emitted. The connection itself is already closing.
    async fn abort(&mut self) {
        if self.finished {
            return;
        }
        self.pending_terminal = None;
        let response = self.failure_snapshot("the upstream response was interrupted");
        self.mark_failed(response).await;
        self.finished = true;
    }

    async fn transform_raw(&mut self, raw: Vec<u8>) -> Bytes {
        if self.finished {
            return Bytes::new();
        }
        if self.invalid || has_bare_cr(&raw) {
            self.invalid = true;
            return self
                .fail("the backend returned a malformed Responses event")
                .await;
        }
        let payload = data(&raw);
        if payload.as_deref().is_some_and(str::is_empty)
            || (payload.is_none() && metadata_only_event(&raw))
        {
            // Metadata-only and empty-data frames are valid SSE keep-alives,
            // not JSON Responses events. Preserve them without manufacturing
            // a terminal failure; a missing terminal is still handled at EOF.
            return Bytes::from(raw);
        }
        let Some(payload) = payload else {
            self.invalid = true;
            return self
                .fail("the backend returned a malformed Responses event")
                .await;
        };
        let Ok(event) = serde_json::from_str::<Value>(&payload) else {
            self.invalid = true;
            return self
                .fail("the backend returned a malformed Responses event")
                .await;
        };
        let rewritten = self.inspect(event);
        if self.invalid {
            return self
                .fail("the backend returned a malformed Responses event")
                .await;
        }
        match rewritten {
            Some(event) => {
                let Some(encoded) = reencode_stateful_event(&raw, &event) else {
                    // In particular, do not let a terminal snapshot reach the
                    // database before this encoding check has succeeded.
                    self.pending_terminal = None;
                    self.invalid = true;
                    return self
                        .fail("the backend returned a malformed Responses event")
                        .await;
                };
                if let Some(pending) = self.pending_terminal.take() {
                    return self.commit_terminal(pending, encoded).await;
                }
                Bytes::from(encoded)
            }
            None if self.finished => Bytes::new(),
            None => {
                // There is no safe pass-through path for a stateful event.
                self.invalid = true;
                self.fail("the backend returned a malformed Responses event")
                    .await
            }
        }
    }

    /// Parses an unterminated final event before deciding whether EOF was a
    /// valid terminal ending. A missing terminal always becomes a failure.
    async fn eof(&mut self, rest: Vec<u8>) -> Bytes {
        let mut out = if rest.is_empty() {
            Vec::new()
        } else {
            self.transform_raw(rest).await.to_vec()
        };
        // A successful terminal commit also finishes the capture. The final
        // event still needs its dispatch boundary; do not condition this on
        // `!finished`.
        if !out.is_empty() {
            terminate_final_event(&mut out);
        }
        if !self.finished {
            out.extend_from_slice(
                &self
                    .fail("the upstream response ended without a terminal event")
                    .await,
            );
        }
        out.into()
    }
}

impl Drop for StatefulCapture {
    fn drop(&mut self) {
        if !self.cleanup.armed {
            return;
        }
        // Preserve the more specific disconnect snapshot when the stream is
        // dropped without an upstream error. The cleanup field remains the
        // owner of any retry which could not be scheduled here.
        self.cleanup.row.response =
            Some(self.failure_snapshot("the client disconnected before completion"));
        if !self.cleanup.retry() {
            tracing::warn!("could not schedule cleanup for an interrupted Responses stream");
        }
    }
}

/// Marks an active row failed without deleting it. Distinguishes transient
/// database failures from rows whose attachments changed underneath the task.
async fn finalize_failed_for(
    db: &Db,
    api_key_id: &str,
    id: &str,
    expected_parent_response_id: Option<&str>,
    expected_conversation_id: Option<&str>,
    responses_days: u32,
    snapshot: Value,
) -> CleanupAttempt {
    let updated = match db
        .update_active_response_for(
            api_key_id,
            id,
            expected_parent_response_id,
            expected_conversation_id,
            "failed",
            Some(snapshot.clone()),
            responses_days,
        )
        .await
    {
        Ok(updated) => updated,
        Err(error) => {
            tracing::warn!("could not mark streamed Responses response failed: {error:?}");
            return CleanupAttempt::Retry;
        }
    };
    if updated {
        return CleanupAttempt::Cleaned;
    }

    // Deleting a conversation deliberately detaches active responses. A failed
    // terminal save can therefore leave an active row with NULL attachments.
    // Re-read it, permit only fields cleared by unlink triggers, and fence the
    // fallback update with the attachments observed in the same row. Active-only status
    // predicates prevent a terminal/cancelled row from being overwritten.
    let current = match db.load_response(api_key_id, id).await {
        Ok(Some(current)) => current,
        Ok(None) => return CleanupAttempt::Cleaned,
        Err(error) => {
            tracing::warn!("could not re-read Responses cleanup row: {error:?}");
            return CleanupAttempt::Retry;
        }
    };
    if !matches!(
        current.status.as_str(),
        "pending" | "queued" | "in_progress"
    ) {
        return CleanupAttempt::Cleaned;
    }
    let parent_matches = current.parent_response_id.as_deref() == expected_parent_response_id
        || (current.parent_response_id.is_none() && expected_parent_response_id.is_some());
    let conversation_matches = current.conversation_id.as_deref() == expected_conversation_id
        || (current.conversation_id.is_none() && expected_conversation_id.is_some());
    if !parent_matches || !conversation_matches {
        return CleanupAttempt::Unsafe;
    }
    match db
        .update_active_response_for(
            api_key_id,
            id,
            current.parent_response_id.as_deref(),
            current.conversation_id.as_deref(),
            "failed",
            Some(snapshot),
            responses_days,
        )
        .await
    {
        Ok(true) => CleanupAttempt::Cleaned,
        Ok(false) => CleanupAttempt::Retry,
        Err(error) => {
            tracing::warn!("could not mark detached Responses response failed: {error:?}");
            CleanupAttempt::Retry
        }
    }
}

async fn finalize_failed(
    db: &Db,
    pending: &NewResponse,
    snapshot: Value,
    responses_days: u32,
) -> CleanupAttempt {
    finalize_failed_for(
        db,
        &pending.api_key_id,
        &pending.id,
        pending.parent_response_id.as_deref(),
        pending.conversation_id.as_deref(),
        responses_days,
        snapshot,
    )
    .await
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if !self.retry() {
            tracing::warn!("could not schedule cleanup for an interrupted Responses request");
        }
    }
}

fn terminal_event(event: &Value) -> Option<responses::TerminalEvent> {
    responses::TerminalEvent::of(event).or_else(|| {
        (event.get("type").and_then(Value::as_str) == Some("response.error"))
            .then_some(responses::TerminalEvent::Failed)
    })
}

const fn terminal_status(event: responses::TerminalEvent) -> &'static str {
    match event {
        responses::TerminalEvent::Completed => "completed",
        responses::TerminalEvent::Failed => "failed",
        responses::TerminalEvent::Incomplete => "incomplete",
        responses::TerminalEvent::Cancelled => "cancelled",
    }
}

fn safe_event_kind(kind: &str) -> bool {
    !kind.is_empty() && !kind.contains(['\r', '\n'])
}

/// SSE permits CRLF and LF, but a bare CR is a line boundary to browser
/// parsers. The splitter deliberately recognizes only LF-based boundaries, so
/// accepting one here could hide an injected field from this gateway.
fn has_bare_cr(raw: &[u8]) -> bool {
    raw.iter()
        .enumerate()
        .any(|(index, byte)| *byte == b'\r' && raw.get(index + 1) != Some(&b'\n'))
}

/// Whether a frame has no data field and contains only valid SSE comments or
/// metadata fields. Unknown fields are valid SSE and are retained unchanged.
fn metadata_only_event(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    text.lines().all(|line| {
        if line.is_empty() || line.starts_with(':') {
            return true;
        }
        let (field, _) = line
            .split_once(':')
            .map_or((line, ""), |(field, value)| (field, value));
        field != "data" && !field.is_empty() && !field.chars().any(char::is_whitespace)
    })
}

/// Adds exactly the blank line needed to dispatch a final SSE event. Preserve
/// the input's LF or CRLF convention instead of adding an extra empty event.
fn terminate_final_event(out: &mut Vec<u8>) {
    if out.is_empty()
        || out.ends_with(b"\n\n")
        || out.ends_with(b"\r\n\r\n")
        || out.ends_with(b"\n\r\n")
        || out.ends_with(b"\r\n\n")
    {
        return;
    }
    if out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    } else if out.ends_with(b"\n") {
        out.push(b'\n');
    } else {
        out.extend_from_slice(b"\n\n");
    }
}

/// Encodes an event constructed by the gateway. Upstream events use the
/// metadata-preserving encoder below instead.
fn encode_stateful_event(event: &Value) -> Vec<u8> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| safe_event_kind(kind))
        .unwrap_or("message");
    format!("event: {kind}\ndata: {event}\n\n").into_bytes()
}

fn sse_line_parts(line: &str) -> (&str, &str) {
    line.strip_suffix("\r\n").map_or_else(
        || {
            line.strip_suffix('\n')
                .map_or((line, ""), |body| (body, "\n"))
        },
        |body| (body, "\r\n"),
    )
}

/// Re-encodes an upstream event without discarding SSE metadata. The JSON type
/// is authoritative for every event name, including non-terminal events; an
/// upstream `event:` field can never relabel a different JSON payload. Comments,
/// IDs, retry fields, and other fields retain their original bytes and order.
fn reencode_stateful_event(raw: &[u8], event: &Value) -> Option<Vec<u8>> {
    let kind = event.get("type").and_then(Value::as_str)?;
    if !safe_event_kind(kind) || has_bare_cr(raw) {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let replacement_name = kind;
    let serialized = event.to_string();
    let mut output = String::with_capacity(raw.len() + serialized.len() + 32);
    let mut data_written = false;
    let mut event_written = false;
    for line in lines {
        let (body, ending) = sse_line_parts(line);
        if body == "data" || body.starts_with("data:") {
            if !data_written {
                if !event_written {
                    output.push_str("event: ");
                    output.push_str(replacement_name);
                    output.push_str(if ending.is_empty() { "\n" } else { ending });
                    event_written = true;
                }
                output.push_str("data: ");
                output.push_str(&serialized);
                output.push_str(ending);
                data_written = true;
            }
            continue;
        }
        if body.starts_with("event:") {
            if !event_written {
                output.push_str("event: ");
                output.push_str(replacement_name);
                output.push_str(ending);
                event_written = true;
            }
            // Duplicate event fields are not valid metadata to preserve.
            continue;
        }
        output.push_str(line);
    }
    if !data_written {
        return None;
    }
    Some(output.into_bytes())
}

struct StatefulEventState<S> {
    upstream: S,
    splitter: Splitter,
    capture: StatefulCapture,
    pending: VecDeque<Vec<u8>>,
    ended: bool,
    shutdown: watch::Receiver<bool>,
}

impl<S, E> StatefulEventState<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    async fn next_output(&mut self) -> Option<Result<Bytes, std::io::Error>> {
        loop {
            if self.capture.finished {
                self.ended = true;
                self.pending.clear();
                return None;
            }
            if let Some(raw) = self.pending.pop_front() {
                let out = self.capture.transform_raw(raw).await;
                if self.capture.finished {
                    self.ended = true;
                    self.pending.clear();
                    return (!out.is_empty()).then_some(Ok(out));
                }
                return Some(Ok(out));
            }
            if self.ended {
                return None;
            }
            let next = tokio::select! {
                _ = self.shutdown.wait_for(|stop| *stop) => {
                    // Shutdown claims the row before aborting local owners. End
                    // this body so graceful HTTP shutdown can finish; dropping
                    // the capture leaves its registered owner for the drain.
                    self.capture.finished = true;
                    self.ended = true;
                    self.pending.clear();
                    return None;
                }
                next = self.upstream.next() => next,
            };
            match next {
                Some(Ok(chunk)) => self.pending.extend(self.splitter.push(&chunk)),
                Some(Err(error)) => {
                    self.ended = true;
                    self.capture.abort().await;
                    let reason = format!("{:#}", anyhow::Error::from(error));
                    return Some(Err(std::io::Error::other(reason)));
                }
                None => {
                    self.ended = true;
                    let rest = self.splitter.finish();
                    let out = self.capture.eof(rest).await;
                    return (!out.is_empty()).then_some(Ok(out));
                }
            }
        }
    }
}

fn stateful_events<S, E>(
    upstream: S,
    capture: StatefulCapture,
    shutdown: watch::Receiver<bool>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    stream::unfold(
        StatefulEventState {
            upstream,
            splitter: Splitter::default(),
            capture,
            pending: VecDeque::new(),
            ended: false,
            shutdown,
        },
        |mut state| async move { state.next_output().await.map(|output| (output, state)) },
    )
    .boxed()
}

struct ConversationHistory {
    input: Vec<Value>,
    item_ids: HashSet<String>,
    latest: Option<ResponseState>,
    version: i64,
    generation: String,
}

/// Validates and prepares a Responses request, or normalizes a stateless one.
#[allow(clippy::too_many_lines)]
async fn prepare_responses(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    body: &mut Map<String, Value>,
) -> Result<Option<Stateful>, ApiError> {
    if endpoint.api != Api::Responses {
        return Ok(None);
    }
    let operation = matches!(
        endpoint.kind,
        EndpointKind::ResponsesInputTokens | EndpointKind::ResponsesCompact
    );
    if body.get("prompt").is_some_and(|value| !value.is_null()) {
        return Err(ApiError::SavedPromptsDeprecated);
    }
    // A null prompt has no upstream meaning and some stateless engines reject it.
    body.remove("prompt");
    let store_explicit = body.get("store").is_some_and(|value| !value.is_null());
    let mut state =
        responses::validate_stateful_fields(body).map_err(|error| request_error(&error))?;
    // Before gateway stateful emulation was opt-in, an omitted store was a
    // stateless pass-through. Keep that compatibility for initial requests;
    // explicit storage, background work, and continuations still opt in.
    if !store_explicit && !state.is_continuation() && !state.background {
        state.store = false;
    }
    if operation {
        // These operations are stateless even though Responses creation defaults
        // to store=true. Continuations still reconstruct their stored history.
        state.store = false;
    }
    if !state.store && !state.is_continuation() {
        *body = responses::upstream_body(body, None).map_err(|error| request_error(&error))?;
        if operation {
            operation_upstream_body(body);
        }
        return Ok(None);
    }
    let streaming = body.get("stream") == Some(&Value::Bool(true));
    let mut original_request = Value::Object(body.clone());
    responses_chat::without_credentials(&mut original_request);
    let input = body
        .get("input")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    // Normalize and validate only the new items here. Stored conversation
    // history is appended directly below rather than converted a second time.
    let new_input =
        responses::continuation_input(&[], &[], &input).map_err(|error| request_error(&error))?;
    // A continuation, including store:false and token/compaction operations,
    // must use one database snapshot for its parent, history, revision, and
    // latest usable response. A delete/recreate cannot split that state into
    // different conversation generations.
    let continuation_snapshot = if state.is_continuation() {
        Some(
            app.db
                .load_continuation_snapshot(
                    &caller.key.id,
                    state.previous_response_id.as_deref(),
                    state.conversation_id.as_deref(),
                )
                .await
                .map_err(|error| state_db(&error))?,
        )
    } else {
        None
    };
    let mut parent_response_id = None;
    let mut conversation_id = state.conversation_id.clone();
    let mut conversation_version = None;
    let mut conversation_generation = None;
    let mut backend_id = None;
    let mut stored_model = None;
    let mut parent_only_input = None;
    let mut conversation_item_ids = HashSet::new();

    if let Some(id) = state.previous_response_id.clone() {
        let parent = continuation_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.parent.clone())
            .ok_or(ApiError::ResponseNotFound)?;
        let _ = completed_response(&parent)?;
        let pin = backend_pin(caller, &parent)?;
        let prior_input = stored_input(&parent)?;
        parent_only_input = Some(
            responses::continuation_input_from_response(
                prior_input,
                completed_response(&parent)?,
                &input,
            )
            .map_err(|_| {
                ApiError::ResponseConflict(
                    "the stored response cannot be used as a continuation".to_owned(),
                )
            })?,
        );
        parent_response_id = Some(id);
        conversation_id.clone_from(&parent.conversation_id);
        backend_id = pin;
        stored_model = Some(parent.requested_model.clone());
    }

    let effective_input = if conversation_id.is_some() {
        let snapshot = continuation_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.conversation.as_ref())
            .ok_or(ApiError::ResponseNotFound)?;
        let history = ConversationHistory {
            input: snapshot
                .items
                .iter()
                .map(|item| item.item.clone())
                .collect(),
            item_ids: snapshot
                .items
                .iter()
                .map(|item| item.item_id.clone())
                .collect(),
            latest: snapshot.latest.clone(),
            version: snapshot.conversation.version,
            generation: snapshot.conversation.generation.clone(),
        };
        conversation_version = Some(history.version);
        conversation_generation = Some(history.generation);
        conversation_item_ids.extend(history.item_ids.iter().cloned());
        if let Some(latest) = history.latest {
            let _ = completed_response(&latest)?;
            let pin = backend_pin(caller, &latest)?;
            if parent_response_id
                .as_deref()
                .is_some_and(|parent_id| parent_id != latest.id)
            {
                return Err(ApiError::ResponseConflict(
                    "the conversation has advanced beyond the requested parent".to_owned(),
                ));
            }
            parent_response_id = Some(latest.id.clone());
            backend_id = pin;
            stored_model = Some(latest.requested_model);
            append_replayable_input(&history.input, &new_input)?
        } else if parent_response_id.is_some() {
            if !history.input.is_empty() {
                return Err(ApiError::ResponseConflict(
                    "the requested parent is not in the conversation history".to_owned(),
                ));
            }
            parent_only_input.ok_or_else(|| {
                ApiError::ResponseConflict(
                    "the stored response has no continuation input".to_owned(),
                )
            })?
        } else {
            append_replayable_input(&history.input, &new_input)?
        }
    } else if let Some(input) = parent_only_input {
        input
    } else {
        new_input.clone()
    };

    if state.store && conversation_id.is_some() {
        let mut new_ids = HashSet::new();
        for item in &new_input {
            if let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                && (conversation_item_ids.contains(id) || !new_ids.insert(id.to_owned()))
            {
                return Err(ApiError::BadRequest(
                    "conversation item IDs must be unique".to_owned(),
                ));
            }
        }
    }

    if let Some(model) = stored_model {
        match body.get("model") {
            None | Some(Value::Null) => {
                body.insert("model".to_owned(), model.into());
            }
            Some(Value::String(requested)) if requested == &model => {}
            Some(Value::String(_)) => {
                return Err(ApiError::ResponseConflict(
                    "the requested model does not match the stored response".to_owned(),
                ));
            }
            Some(_) => {
                return Err(ApiError::BadRequest(
                    "\"model\" must be a string".to_owned(),
                ));
            }
        }
    }
    let requested_model_name = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::BadRequest("\"model\" is missing".to_owned()))?
        .to_owned();
    requested_model(caller, body)?;

    *body = responses::upstream_body(body, Some(&effective_input))
        .map_err(|error| request_error(&error))?;
    if operation {
        operation_upstream_body(body);
    } else if !streaming {
        // Whole-response emulation needs a complete JSON response, even if the
        // client omitted `stream`. A requested stream remains an SSE request.
        body.insert("stream".to_owned(), Value::Bool(false));
    }
    Ok(Some(Stateful {
        id: new_id("resp_"),
        streaming,
        background: state.background,
        store: state.store,
        responses_days: app.live.snapshot().config().retention.responses,
        created_at: now_ms() / 1000,
        parent_response_id,
        conversation_id,
        conversation_version,
        conversation_generation,
        backend_id,
        requested_model: requested_model_name,
        original_request,
        upstream_input: effective_input,
        new_input,
        conversation_item_ids,
    }))
}

fn operation_upstream_body(body: &mut Map<String, Value>) {
    for field in ["store", "background", "stream", "stream_options"] {
        body.remove(field);
    }
}

fn request_error(error: &responses::Error) -> ApiError {
    ApiError::BadRequest(error.to_string())
}

fn state_db(error: &anyhow::Error) -> ApiError {
    if is_constraint_error(error) {
        return ApiError::ResponseConflict(
            "the stored state violates a relationship or uniqueness constraint".to_owned(),
        );
    }
    tracing::warn!("stored Responses state error: {error:#}");
    ApiError::Unavailable("the stored Responses state is temporarily unavailable".to_owned())
}

fn invalid_upstream() -> ApiError {
    ApiError::Unavailable("the backend returned an invalid Responses response".to_owned())
}

fn completed_response(response: &ResponseState) -> Result<&Value, ApiError> {
    if response.status != "completed" || response.response.is_none() {
        return Err(ApiError::ResponseConflict(
            "the stored response is not complete".to_owned(),
        ));
    }
    response
        .response
        .as_ref()
        .ok_or_else(|| ApiError::ResponseConflict("the stored response has no body".to_owned()))
}

fn stored_input(response: &ResponseState) -> Result<&[Value], ApiError> {
    response
        .upstream_input
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| {
            ApiError::ResponseConflict("the stored response has invalid input state".to_owned())
        })
}

fn has_nonfinal_compaction_trigger<'a>(items: impl IntoIterator<Item = &'a Value>) -> bool {
    let items = items.into_iter().collect::<Vec<_>>();
    items
        .iter()
        .position(|item| item.get("type").and_then(Value::as_str) == Some("compaction_trigger"))
        .is_some_and(|index| index + 1 != items.len())
}

/// Appends new input to conversation items without converting them again.
/// Conversation items are stored in their replayable input representation; the
/// output-to-input conversion belongs only to the response-output persistence
/// path. Keep the compaction-trigger invariant that the conversion helper
/// normally enforces.
fn append_replayable_input(history: &[Value], new_input: &[Value]) -> Result<Vec<Value>, ApiError> {
    let mut effective = Vec::with_capacity(history.len() + new_input.len());
    effective.extend_from_slice(history);
    effective.extend_from_slice(new_input);
    if has_nonfinal_compaction_trigger(effective.iter()) {
        return Err(ApiError::BadRequest(
            "compaction_trigger must be the final input item".to_owned(),
        ));
    }
    responses::validate_replay_input(&effective).map_err(|error| {
        if matches!(&error, responses::Error::UnsupportedItemReference) {
            request_error(&error)
        } else {
            ApiError::ResponseConflict(
                "the stored conversation contains items that cannot be replayed".to_owned(),
            )
        }
    })?;
    Ok(effective)
}

/// The backend a continuation of this response has to use. An answer of OpenRouter binds it to
/// none, so that the next turn is local again when there is room.
///
/// Fails closed when a reusable backend ID no longer identifies the same upstream.
fn backend_pin(caller: &Caller, response: &ResponseState) -> Result<Option<String>, ApiError> {
    let conflict = || {
        ApiError::ResponseConflict(
            "the stored response backend pin no longer matches the configuration".to_owned(),
        )
    };
    let id = response.backend_id.as_deref().ok_or_else(conflict)?;
    if id.starts_with(OPENROUTER_PREFIX) {
        return Ok(None);
    }
    let base_url = response.backend_base_url.as_deref().ok_or_else(conflict)?;
    let upstream_model = response.upstream_model.as_deref().ok_or_else(conflict)?;
    let backend = caller
        .snapshot
        .config()
        .backends
        .iter()
        .find(|backend| backend.id == id)
        .ok_or_else(conflict)?;
    let actual_model = backend.upstream_model.as_deref().unwrap_or(&backend.model);
    if backend.base_url != base_url || actual_model != upstream_model {
        return Err(conflict());
    }
    Ok(Some(id.to_owned()))
}

/// Reasoning the provider only gave in encrypted form, which a local engine cannot read.
fn is_encrypted(item: &Value) -> bool {
    item.get("encrypted_content")
        .and_then(Value::as_str)
        .is_some_and(|content| !content.is_empty())
}

fn configured_backend_base_url(caller: &Caller, backend_id: Option<&str>) -> Option<String> {
    let id = backend_id?;
    let config = caller.snapshot.config();
    if id.starts_with(OPENROUTER_PREFIX) {
        return Some(config.openrouter.base_url.clone());
    }
    config
        .backends
        .iter()
        .find(|backend| backend.id == id)
        .map(|backend| backend.base_url.clone())
}

/// Makes an identifier that is namespaced by its resource type.
pub(super) fn new_id(prefix: &str) -> String {
    let random: String = rand::rng()
        .sample_iter(Alphanumeric)
        .take(22)
        .map(char::from)
        .collect();
    format!("{prefix}{random}")
}

impl Stateful {
    /// Leaves out reasoning items of the stored history which `unwanted` picks. The client's new
    /// items stay as they are.
    fn drop_replayed_reasoning(
        &self,
        body: &mut Map<String, Value>,
        unwanted: impl Fn(&Value) -> bool,
    ) {
        let Some(Value::Array(input)) = body.get_mut("input") else {
            return;
        };
        let mut history = input.len().saturating_sub(self.new_input.len());
        let mut index = 0;
        while index < history {
            let item = &input[index];
            if item.get("type").and_then(Value::as_str) == Some("reasoning") && unwanted(item) {
                input.remove(index);
                history -= 1;
            } else {
                index += 1;
            }
        }
    }

    /// Applies the gateway's identity and state fields to an upstream response.
    /// In particular, an upstream selector must never leak into a different
    /// gateway response or conversation.
    fn normalize_response(&self, response: &Value) -> Result<Value, responses::Error> {
        let mut response =
            responses::rewrite_response(response, &self.id, self.conversation_id.as_deref())?;
        // Backends repeat the tools of the request.
        responses_chat::without_credentials(&mut response);
        let object = response
            .as_object_mut()
            .ok_or(responses::Error::InvalidResponse)?;
        object.insert("store".to_owned(), self.store.into());
        object.insert("background".to_owned(), self.background.into());
        if let Some(parent_id) = self.parent_response_id.as_deref() {
            object.insert("previous_response_id".to_owned(), parent_id.into());
        } else {
            object.remove("previous_response_id");
        }
        if let Some(conversation_id) = self.conversation_id.as_deref() {
            match object.get_mut("conversation") {
                Some(Value::Object(conversation)) => {
                    conversation.insert("id".to_owned(), conversation_id.into());
                }
                Some(conversation @ Value::String(_)) => *conversation = conversation_id.into(),
                _ => {
                    object.insert("conversation".to_owned(), json!({"id": conversation_id}));
                }
            }
            if object.contains_key("conversation_id") {
                object.insert("conversation_id".to_owned(), conversation_id.into());
            }
        } else {
            object.remove("conversation");
            object.remove("conversation_id");
        }
        Ok(response)
    }

    /// Rewrites and stores a successful whole response before it is returned.
    async fn persist(
        &self,
        app: &App,
        caller: &Caller,
        upstream: reqwest::Response,
        recording: &mut Recording,
    ) -> Result<reqwest::Response, ApiError> {
        if !upstream.status().is_success() {
            let mut row = self.row(caller, recording);
            "in_progress".clone_into(&mut row.status);
            self.update_pending(app, &row).await?;
            self.fail_response(app, &caller.key.id).await?;
            return Ok(upstream);
        }
        if is_sse(upstream.headers()) {
            return Err(invalid_upstream());
        }
        let status = upstream.status();
        let mut headers = upstream.headers().clone();
        // `reqwest::Response::bytes` has no limit. In particular, a chunked
        // upstream can otherwise make the gateway buffer an unbounded body.
        let bytes = to_bytes(
            Body::from_stream(upstream.bytes_stream()),
            MAX_STATEFUL_WHOLE,
        )
        .await
        .map_err(|error| {
            tracing::warn!("could not read upstream Responses response within its limit: {error}");
            invalid_upstream()
        })?;
        let answer: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_upstream())?;
        if self.background {
            // Background responses have no client body relay to meter them.
            // Record the same whole-response usage and engine timings without
            // changing the snapshot returned to the client.
            recording.whole(&answer);
        }
        let mut rewritten = self
            .normalize_response(&answer)
            .map_err(|_| invalid_upstream())?;
        let (output, response_status) = response_parts(&rewritten)?;
        if rewritten.get("output").is_none() && response_status != "completed" {
            rewritten["output"] = json!([]);
        }
        rewritten["status"] = response_status.clone().into();
        let pending_status = if self.background {
            "in_progress"
        } else {
            "pending"
        };
        let mut pending = self.row(caller, recording);
        pending_status.clone_into(&mut pending.status);
        self.update_pending(app, &pending).await?;
        self.save_response_with_cleanup(&app.db, &pending, &rewritten, &output, &response_status)
            .await?;

        let body = serde_json::to_vec(&rewritten).map_err(|_| invalid_upstream())?;
        // The rewritten representation no longer has the upstream validator or
        // encoding. In particular, do not relay a stale ETag for the new body.
        headers.remove(header::CONTENT_ENCODING);
        headers.remove(header::ETAG);
        if let Ok(length) = HeaderValue::from_str(&body.len().to_string()) {
            headers.insert(header::CONTENT_LENGTH, length);
        }
        let mut response = Response::new(());
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(response.map(|()| body).into())
    }

    /// Starts a stateful SSE response and connects its terminal event to storage.
    async fn stream(
        &self,
        app: &App,
        caller: &Caller,
        upstream: reqwest::Response,
        recording: &Recording,
        cleanup: &mut Option<PendingCleanup>,
    ) -> Result<(reqwest::Response, Option<StatefulCapture>), ApiError> {
        if !upstream.status().is_success() {
            let mut row = self.row(caller, recording);
            "in_progress".clone_into(&mut row.status);
            self.update_pending(app, &row).await?;
            self.fail_response(app, &caller.key.id).await?;
            return Ok((upstream, None));
        }
        if !is_sse(upstream.headers()) {
            return Err(invalid_upstream());
        }

        // The row exists before the body is returned to the client. In particular,
        // a continuation cannot mistake an interrupted stream for a completed one.
        let mut pending = self.row(caller, recording);
        "in_progress".clone_into(&mut pending.status);
        // The reservation guard remains the sole cleanup owner across this
        // await. Only after a successful update do we transfer that same guard
        // to the capture; on error it remains in `cleanup` for the caller.
        self.update_pending(app, &pending).await?;
        let capture = StatefulCapture {
            state: self.clone(),
            cleanup: cleanup
                .take()
                .expect("stored streaming response has a reservation"),
            snapshot: None,
            output: BTreeMap::new(),
            done_output: HashSet::new(),
            pending_terminal: None,
            invalid: false,
            finished: false,
        };
        Ok((upstream, Some(capture)))
    }

    fn snapshot(&self, status: &str, base: Option<&Value>) -> Value {
        let mut snapshot = responses::response_snapshot(
            &self.id,
            status,
            &self.requested_model,
            self.created_at,
            &self.original_request,
            base,
        );
        if let Some(conversation_id) = self.conversation_id.as_deref() {
            if let Some(conversation) = snapshot
                .get_mut("conversation")
                .and_then(Value::as_object_mut)
            {
                conversation.insert("id".to_owned(), conversation_id.into());
            } else {
                snapshot["conversation"] = json!({"id": conversation_id});
            }
        }
        if let Some(parent_id) = self.parent_response_id.as_deref() {
            snapshot["previous_response_id"] = parent_id.into();
        }
        self.normalize_response(&snapshot).unwrap_or(snapshot)
    }

    async fn fail_response(&self, app: &App, api_key_id: &str) -> Result<(), ApiError> {
        self.fail_response_with_error(app, api_key_id, None).await
    }

    async fn fail_response_with_error(
        &self,
        app: &App,
        api_key_id: &str,
        error: Option<Value>,
    ) -> Result<(), ApiError> {
        let mut snapshot = self.snapshot("failed", None);
        if let Some(error) = error {
            snapshot["error"] = error;
            if let Some(object) = snapshot.as_object_mut() {
                object.remove("last_error");
            }
        }
        let cleaned = finalize_failed_for(
            &app.db,
            api_key_id,
            &self.id,
            self.parent_response_id.as_deref(),
            self.conversation_id.as_deref(),
            self.responses_days,
            snapshot,
        )
        .await;
        if cleaned != CleanupAttempt::Cleaned {
            return Err(ApiError::ResponseConflict(
                "the response is no longer active or attached".to_owned(),
            ));
        }
        Ok(())
    }

    fn row(&self, caller: &Caller, recording: &Recording) -> NewResponse {
        let mut row = NewResponse::new(
            caller.key.id.clone(),
            self.id.clone(),
            self.requested_model.clone(),
            self.original_request.clone(),
            Value::Array(self.upstream_input.clone()),
        );
        row.parent_response_id.clone_from(&self.parent_response_id);
        row.conversation_id.clone_from(&self.conversation_id);
        row.backend_id.clone_from(&recording.record.target);
        row.backend_base_url =
            configured_backend_base_url(caller, recording.record.target.as_deref());
        row.upstream_model
            .clone_from(&recording.record.served_model);
        row
    }

    /// Reserves durable state before any upstream request is started. A second
    /// conversation continuation sees this active row and is rejected before it
    /// can execute its own upstream request.
    async fn reserve(
        &self,
        app: &App,
        caller: &Caller,
        recording: &Recording,
    ) -> Result<PendingCleanup, ApiError> {
        let mut row = self.row(caller, recording);
        if self.streaming {
            "in_progress".clone_into(&mut row.status);
        }
        let Some(mut cleanup) = PendingCleanup::new(app, self.clone(), row.clone()) else {
            return Err(shutdown_error());
        };
        let owner = cleanup.owner;
        let db = app.db.clone();
        let state = self.clone();
        let task_id = app.responses.allocate_task();
        let responses = app.responses.clone();
        let finish = responses.task_finish(task_id);
        let (start_sender, start_receiver) = oneshot::channel();
        let (result_sender, result_receiver) = oneshot::channel();
        // The insertion task owns the guard until it is explicitly transferred
        // to the handler. Dropping the handler only drops the result receiver;
        // the task still waits for the database outcome and cleans up a row it
        // inserted if no receiver remains.
        let task = tokio::spawn(async move {
            let _finish = finish;
            let _ = start_receiver.await;
            match db
                .insert_response_reserved(
                    &row,
                    state.conversation_version,
                    state.conversation_generation.as_deref(),
                )
                .await
            {
                Ok(true) => {
                    cleanup.mark_insertion(InsertionStatus::Inserted);
                    let result = Ok(cleanup);
                    if let Err(result) = result_sender.send(result)
                        && let Ok(cleanup) = result
                    {
                        cleanup.cleanup().await;
                    }
                }
                Ok(false) => {
                    // No row was inserted by this request. Never finalize a
                    // pre-existing row which happens to have the same ID.
                    cleanup.mark_insertion(InsertionStatus::Rejected);
                    cleanup.disarm();
                    let _ = result_sender.send(Err(ApiError::ResponseConflict(
                        "the conversation changed or another response is active".to_owned(),
                    )));
                }
                Err(error) => {
                    // An insert error does not prove ownership. In particular,
                    // a unique collision may belong to another request.
                    cleanup.mark_insertion(InsertionStatus::Failed);
                    cleanup.disarm();
                    let _ = result_sender.send(Err(state_db(&error)));
                }
            }
        });
        if !app.responses.register_insertion(task_id, owner, task) {
            return Err(shutdown_error());
        }
        let _ = start_sender.send(());
        result_receiver.await.unwrap_or_else(|_| {
            Err(ApiError::Unavailable(
                "the response reservation task ended without a result".to_owned(),
            ))
        })
    }

    /// Updates the row reserved before generation with its selected backend.
    /// Active-only updates also make deletion/cancellation invalidate the work.
    async fn update_pending(&self, app: &App, row: &NewResponse) -> Result<(), ApiError> {
        let updated = app
            .db
            .update_pending_response_for(row)
            .await
            .map_err(|error| state_db(&error))?;
        if !updated {
            return Err(ApiError::ResponseConflict(if self.background {
                "the background response is no longer active".to_owned()
            } else {
                "the response is no longer active".to_owned()
            }));
        }
        Ok(())
    }

    /// Saves a terminal batch. Cleanup belongs to the reservation or capture
    /// guard, which uses active-only predicates and therefore cannot delete a
    /// terminal or cancelled row after a stale failure.
    async fn save_response_with_cleanup(
        &self,
        db: &Db,
        row: &NewResponse,
        rewritten: &Value,
        output: &[Value],
        response_status: &str,
    ) -> Result<(), ApiError> {
        let mut row = row.clone();
        response_status.clone_into(&mut row.status);
        row.response = Some(rewritten.clone());
        // Conversion is also the item validator for a completed response. It
        // is deliberately not run for an unsuccessful terminal snapshot: a
        // partial or otherwise non-replayable item is raw terminal data, not
        // history which may be replayed into a later completed response.
        let converted_output = if response_status == "completed" {
            match responses::output_to_response_input_items(output) {
                Ok(converted) => Some(converted),
                Err(error) if non_replayable_output_error(&error) => None,
                Err(_) => return Err(invalid_upstream()),
            }
        } else {
            None
        };
        let response_items: Vec<Value> =
            self.upstream_input.iter().chain(output).cloned().collect();
        // The stored input and output form one replay sequence. In particular,
        // a trigger in the new input cannot be followed by generated output.
        // Unsuccessful snapshots are retained verbatim and do not participate
        // in this history invariant.
        if response_status == "completed" && has_nonfinal_compaction_trigger(response_items.iter())
        {
            return Err(invalid_upstream());
        }
        let saved = async {
            let mut conversation_items = Vec::new();
            if let Some(conversation_id) = self.conversation_id.as_deref() {
                // Unsuccessful responses remain retrievable by ID, but their
                // input/output must not become history for an older completed
                // continuation tip.
                if response_status == "completed" {
                    // Unknown output is retained verbatim for retrieval, but a
                    // later continuation will reject it during replay validation.
                    let converted = converted_output.as_deref().unwrap_or(output);
                    if has_nonfinal_compaction_trigger(self.new_input.iter().chain(converted)) {
                        return Err(invalid_upstream());
                    }
                    let mut ids = self.conversation_item_ids.clone();
                    for item in self.new_input.iter().chain(converted) {
                        let mut item = item.clone();
                        let original_id = item.get("id").cloned();
                        let mut item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .map_or_else(|| new_id("item_"), str::to_owned);
                        while !ids.insert(item_id.clone()) {
                            item_id = new_id("item_");
                        }
                        // The database item ID is storage metadata, not a reason to
                        // add a field to replayable input. Preserve an existing ID,
                        // and replace only an invalid or colliding one.
                        if original_id.is_some()
                            && original_id.as_ref().and_then(Value::as_str)
                                != Some(item_id.as_str())
                            && let Some(object) = item.as_object_mut()
                        {
                            object.insert("id".to_owned(), item_id.clone().into());
                        }
                        let mut item_row = NewConversationItem::new_append(
                            row.api_key_id.clone(),
                            conversation_id,
                            item_id,
                            item,
                        );
                        item_row.response_id = Some(self.id.clone());
                        conversation_items.push(item_row);
                    }
                }
            }
            db.save_response_batch(
                &row,
                &response_items,
                &conversation_items,
                self.conversation_version,
                self.conversation_generation.as_deref(),
                true,
                self.responses_days,
            )
            .await
            .map_err(|error| state_db(&error))
        }
        .await;

        match saved {
            Ok(true) => Ok(()),
            Ok(false) => Err(ApiError::ResponseConflict(
                "the stored response or conversation changed before completion".to_owned(),
            )),
            Err(error) => Err(error),
        }
    }
}

/// Acquires the first backend slot before a background row or task is created.
/// The guard is then transferred to the task, so saturation cannot create an
/// unbounded set of queued rows and detached futures.
async fn admit_background(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: &Map<String, Value>,
    state: &Stateful,
) -> Result<Option<Admission>, ApiError> {
    let requested = requested_model(caller, body)?;
    let model = routing_model(caller, requested, Some(state))?;
    let hosted = hosted(app, caller, body).await?;
    // Only the kinds of content matter here, and reading files could take a while.
    let body = &attachments::stand_ins(body);
    let chat = responses_chat::to_chat(body, &hosted).map_err(|error| error.to_string());
    let stays_here = has_own_data(endpoint, body, &hosted);
    check_own(stays_here, &chat)?;
    let (plan, _) = plan_for(
        caller,
        model,
        endpoint,
        headers,
        body,
        Some(state),
        Some(chat),
    );
    let fallback = !stays_here && Target::openrouter(caller, endpoint).is_some();
    let Some(choice) = plan.next().await else {
        // Without a slot the task goes to OpenRouter, unless one is free by then.
        if fallback {
            return Ok(None);
        }
        return Err(if plan.is_only_full() {
            ApiError::Busy
        } else {
            plan.unsupported().unwrap_or_else(|| unavailable(model))
        });
    };
    Ok(Some(Admission {
        backend: choice.backend.clone(),
        slot: choice.slot,
        route: choice.route,
    }))
}

/// Records where a queued row is going to be sent.
fn route_row(
    row: &mut NewResponse,
    caller: &Caller,
    endpoint: Endpoint,
    admission: Option<&Admission>,
) {
    if let Some(Admission { backend, .. }) = admission {
        row.backend_id = Some(backend.id.clone());
        row.backend_base_url = Some(backend.base_url.clone());
        row.upstream_model = Some(
            backend
                .upstream_model
                .clone()
                .unwrap_or_else(|| backend.model.clone()),
        );
    } else if let Some(target) = Target::openrouter(caller, endpoint) {
        row.backend_base_url = configured_backend_base_url(caller, Some(&target.name));
        row.upstream_model = Some(target.model.to_owned());
        row.backend_id = Some(target.name);
    }
}

fn finish_background_start_error(mut recording: Recording, error: &ApiError) {
    recording.record.status = error.status().as_u16();
    recording.finish(Some(error.message()));
}

#[allow(clippy::too_many_arguments)]
async fn start_background(
    app: &Arc<App>,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Map<String, Value>,
    recording: Recording,
    state: Stateful,
    preparation: Option<PreparationGuard>,
) -> Result<Response, ApiError> {
    // Admission can wait for a backend slot. Do not hold the process-wide
    // preparation lock while waiting; the database reservation below remains
    // the conversation fence.
    drop(preparation);
    // Admission precedes both durable state and task creation. If no slot is
    // available, the caller gets Busy and there is nothing to clean up.
    let admission = match admit_background(app, caller, endpoint, headers, &body, &state).await {
        Ok(admission) => admission,
        Err(error) => {
            finish_background_start_error(recording, &error);
            return Err(error);
        }
    };
    let snapshot = state.snapshot("queued", None);
    let mut row = state.row(caller, &recording);
    // The recording is populated when the task actually sends. Seed the queued
    // row with the admitted backend so it is useful even before that first send.
    route_row(&mut row, caller, endpoint, admission.as_ref());
    row.status = "queued".into();
    row.response = Some(snapshot.clone());
    let Some(mut cleanup) = PendingCleanup::new(app, state.clone(), row.clone()) else {
        let error = shutdown_error();
        finish_background_start_error(recording, &error);
        return Err(error);
    };
    let owner = cleanup.owner;
    let response_id = state.id.clone();
    let task_id = app.responses.allocate_task();
    let responses = app.responses.clone();
    let finish = responses.task_finish(task_id);
    let (start_sender, start_receiver) = oneshot::channel();
    let (result_sender, result_receiver) = oneshot::channel();
    let task_app = Arc::clone(app);
    let task_caller = caller.clone();
    let task_headers = headers.clone();
    let db = app.db.clone();
    // Register the background handle before starting insertion. The task keeps
    // running if the creation handler is dropped: a successful insertion then
    // becomes ordinary owned background work rather than an orphaned row.
    let task = tokio::spawn(async move {
        let _finish = finish;
        let _ = start_receiver.await;
        match db
            .insert_response_reserved(
                &row,
                state.conversation_version,
                state.conversation_generation.as_deref(),
            )
            .await
        {
            Ok(true) => {
                cleanup.mark_insertion(InsertionStatus::Inserted);
                // A dropped creation receiver does not cancel admitted work.
                let _ = result_sender.send(Ok(()));
                BackgroundRun {
                    app: task_app,
                    caller: task_caller,
                    endpoint,
                    headers: task_headers,
                    body,
                    recording,
                    state,
                    admission,
                    cleanup,
                }
                .run()
                .await;
            }
            Ok(false) => {
                cleanup.mark_insertion(InsertionStatus::Rejected);
                cleanup.disarm();
                let error = ApiError::ResponseConflict(
                    "the conversation changed or another response is active".to_owned(),
                );
                let _ = result_sender.send(Err(error.clone()));
                finish_background_start_error(recording, &error);
            }
            Err(error) => {
                // Do not finalize a pre-existing row after an unconfirmed
                // insert; it may be another request's collision.
                cleanup.mark_insertion(InsertionStatus::Failed);
                cleanup.disarm();
                let error = state_db(&error);
                let _ = result_sender.send(Err(error.clone()));
                finish_background_start_error(recording, &error);
            }
        }
    });
    if !app.register_background(&caller.key.id, &response_id, owner, task_id, task) {
        return Err(shutdown_error());
    }
    let _ = start_sender.send(());
    match result_receiver.await {
        Ok(Ok(())) => Ok(Json(snapshot).into_response()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(ApiError::Unavailable(
            "the background reservation task ended without a result".to_owned(),
        )),
    }
}

struct BackgroundRun {
    app: Arc<App>,
    caller: Caller,
    endpoint: Endpoint,
    headers: HeaderMap,
    body: Map<String, Value>,
    recording: Recording,
    state: Stateful,
    admission: Option<Admission>,
    cleanup: PendingCleanup,
}

impl BackgroundRun {
    async fn run(self) {
        let Self {
            app,
            caller,
            endpoint,
            headers,
            body,
            mut recording,
            state,
            admission,
            mut cleanup,
        } = self;
        let result = generate(
            &app,
            &caller,
            endpoint,
            &headers,
            body,
            &mut recording,
            Some(&state),
            admission,
        )
        .await;
        match result {
            Ok((upstream, slot, _, _)) => {
                if let Some(slot) = &slot {
                    recording.track_slot(slot);
                }
                let persisted = state.persist(&app, &caller, upstream, &mut recording).await;
                // The slot covers generation and the terminal database write,
                // but not a potentially long cleanup retry.
                drop(slot);
                match persisted {
                    Ok(response) => {
                        // The terminal batch is confirmed. No later failure cleanup
                        // may turn this row back into an active response.
                        cleanup.disarm();
                        recording.record.status = response.status().as_u16();
                        recording.finish(None);
                    }
                    Err(error) => {
                        recording.record.status = error.status().as_u16();
                        let message = error.message();
                        let mut snapshot = state.snapshot("failed", None);
                        snapshot["error"] = json!({
                            "code": "server_error",
                            "message": "the response could not be stored"
                        });
                        if let Some(object) = snapshot.as_object_mut() {
                            object.remove("last_error");
                        }
                        cleanup.cleanup_with_retry(snapshot).await;
                        recording.finish(Some(message));
                    }
                }
            }
            Err(error) => {
                recording.record.status = error.status().as_u16();
                let message = error.message();
                cleanup
                    .cleanup_with_retry(state.snapshot("failed", None))
                    .await;
                recording.finish(Some(message));
            }
        }
    }
}

fn non_replayable_output_error(error: &responses::Error) -> bool {
    matches!(
        error,
        responses::Error::InvalidOutputItem { reason, .. }
            if reason.contains("unsupported output item type")
                || reason.contains("variant is not present in the selected replay input union")
    )
}

fn response_parts(response: &Value) -> Result<(Vec<Value>, String), ApiError> {
    if !response.is_object() {
        return Err(invalid_upstream());
    }
    let status = match response.get("status") {
        None | Some(Value::Null) => "completed".to_owned(),
        Some(Value::String(status))
            if matches!(
                status.as_str(),
                "completed" | "failed" | "incomplete" | "cancelled"
            ) =>
        {
            status.clone()
        }
        Some(_) => return Err(invalid_upstream()),
    };
    // SSE terminal normalization already supplies this default. Apply the same
    // rule to whole responses, while completed responses still require output.
    let output = if response.get("output").is_none() && status != "completed" {
        Vec::new()
    } else {
        responses::output_items(response)
            .map_err(|_| invalid_upstream())?
            .to_vec()
    };
    Ok((output, status))
}

pub(super) fn unavailable(model: &Model) -> ApiError {
    unavailable_name(&model.name)
}

fn unavailable_name(name: &str) -> ApiError {
    ApiError::Unavailable(format!("no backend for {name} is available"))
}

/// The model the request names, if it exists and the key may use it.
fn requested_model<'a>(
    caller: &'a Caller,
    body: &Map<String, Value>,
) -> Result<&'a Model, ApiError> {
    model_named(caller, body.get("model").and_then(Value::as_str))
}

/// The model a request names, if the key may use it.
pub(super) fn model_named<'a>(
    caller: &'a Caller,
    name: Option<&str>,
) -> Result<&'a Model, ApiError> {
    let name = name.ok_or_else(|| ApiError::BadRequest("\"model\" is missing".to_owned()))?;
    caller
        .snapshot
        .model(name)
        .filter(|model| caller.key.allows(&model.name))
        .ok_or_else(|| ApiError::ModelNotFound(name.to_owned()))
}

/// Why an attempt failed before anything reached the client.
#[derive(Debug, thiserror::Error)]
pub(super) enum SendError {
    #[error("cannot connect: {0}")]
    Connect(String),
    #[error("no answer in time")]
    TimedOut,
    #[error("connection lost: {0}")]
    Lost(String),
    #[error("answered {0}")]
    Status(reqwest::StatusCode),
}

impl SendError {
    /// Says nothing about the backend, since not every client should know the machines.
    pub(super) fn for_client(&self, model: &Model) -> ApiError {
        self.for_name(&model.name)
    }

    /// Like [`Self::for_client`], for a model that is not in the config.
    fn for_name(&self, name: &str) -> ApiError {
        match self {
            Self::TimedOut => {
                ApiError::Unavailable(format!("the backend for {name} did not answer in time"))
            }
            _ => unavailable_name(name),
        }
    }
}

/// Where a request is sent.
pub(super) struct Target<'a> {
    /// The backend's id, or `openrouter:` and the account.
    pub(super) name: String,
    pub(super) url: String,
    pub(super) api_key: Option<&'a Secret>,
    /// The name of the model there.
    pub(super) model: &'a str,
    /// The local engine, if any. OpenRouter has none, so engine-specific options stay local.
    engine: Option<Engine>,
}

impl<'a> Target<'a> {
    pub(super) fn local(backend: &'a Backend, endpoint: Endpoint) -> Self {
        Self {
            name: backend.id.clone(),
            url: format!(
                "{}{}",
                backend.base_url.trim_end_matches('/'),
                endpoint.path
            ),
            api_key: backend.api_key.as_ref(),
            model: backend.upstream_model.as_ref().unwrap_or(&backend.model),
            engine: Some(backend.engine),
        }
    }

    /// The account and model for this API key, if it may use OpenRouter at all.
    ///
    /// OpenRouter accepts these wire formats, so requests need no translation.
    fn openrouter(caller: &'a Caller, endpoint: Endpoint) -> Option<Self> {
        // Its model would make vectors that cannot be compared with those of the local one. Models
        // without a local one get theirs from `for_embeddings`.
        if endpoint.api == Api::Embeddings {
            return None;
        }
        // It offers no token counting or compaction for Responses.
        if endpoint.api == Api::Responses && endpoint.kind != EndpointKind::Responses {
            return None;
        }
        let account = Self::account(caller)?;
        let model = caller.key.openrouter_model();
        let model = model.unwrap_or(&account.default_model);
        Some(Self::at_account(caller, account, endpoint.path, model))
    }

    /// `OpenRouter`, if no backend makes embeddings for the model of this name.
    ///
    /// A backend that is disabled or down counts too. Otherwise, one name would stand for vectors of
    /// two models, depending on the time of the request.
    fn for_embeddings(caller: &'a Caller, name: &str) -> Option<Self> {
        let config = caller.snapshot.config();
        let known = config
            .models
            .iter()
            .find(|model| model.name == name || model.aliases.iter().any(|alias| alias == name));
        let is_open = known.map_or_else(
            || caller.key.allows_all(),
            |model| {
                let mut backends = config.backends.iter().filter(|b| b.model == model.name);
                model.enabled
                    && caller.key.allows(&model.name)
                    && !backends.any(|backend| backend.serves(Api::Embeddings))
            },
        );
        if !is_open {
            return None;
        }
        Self::openrouter_embeddings(caller, config.openrouter.embedding_model.as_ref()?)
    }

    /// A model for embeddings at `OpenRouter`, if this API key may use `OpenRouter` at all.
    pub(super) fn openrouter_embeddings(caller: &'a Caller, model: &'a str) -> Option<Self> {
        let account = Self::account(caller)?;
        Some(Self::at_account(caller, account, "/v1/embeddings", model))
    }

    /// The `OpenRouter` account for this API key, if it may use `OpenRouter` at all.
    fn account(caller: &'a Caller) -> Option<&'a OpenRouterAccount> {
        let (config, key) = (caller.snapshot.config(), &caller.key);
        if !config.routing.openrouter_fallback || !key.may_use_openrouter() {
            return None;
        }
        let openrouter = &config.openrouter;
        let id = key
            .openrouter_account()
            .or(openrouter.default_account.as_ref())?;
        openrouter.accounts.iter().find(|a| a.id == *id)
    }

    fn at_account(
        caller: &Caller,
        account: &'a OpenRouterAccount,
        path: &str,
        model: &'a str,
    ) -> Self {
        let base_url = &caller.snapshot.config().openrouter.base_url;
        // The configured URL already ends with the version.
        let path = path.trim_start_matches("/v1");
        Self {
            name: format!("{OPENROUTER_PREFIX}{}", account.id),
            url: format!("{}{path}", base_url.trim_end_matches('/')),
            api_key: account.api_key.as_ref(),
            model,
            engine: None,
        }
    }
}

/// Returns the response and whether progress chunks must be hidden: the gateway
/// asked for them, the client did not.
pub(super) async fn send(
    app: &App,
    target: &Target<'_>,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: &mut Map<String, Value>,
) -> Result<(reqwest::Response, bool), SendError> {
    body.insert("model".to_owned(), target.model.into());
    // Ask only the engines known to answer with `prompt_progress`, and only on the
    // formats that carry it: streamed OpenAI chat and completions. Anthropic
    // reports its prompt in `message_start`, Responses engines do not emit
    // progress frames, and `generic`/OpenRouter may reject an unknown field.
    // Restoring the client's value keeps the option off other attempts.
    let progress = ask_for_progress(target, endpoint, body);
    let result = match Effort::of(body) {
        Some(effort) => {
            let result = send_with_effort(app, target, headers, body, &effort).await;
            // Another target may accept what this one did not.
            effort.restore(body);
            result
        }
        None => try_send(app, target, headers, body).await,
    };
    let hide_progress = progress
        .as_ref()
        .is_some_and(|progress| progress.original != Some(Value::Bool(true)));
    if let Some(Progress { original }) = progress {
        match original {
            Some(value) => {
                body.insert("return_progress".to_owned(), value);
            }
            None => {
                body.remove("return_progress");
            }
        }
    }
    if let Err(error) = &result {
        tracing::warn!(to = target.name, "request failed: {error}");
    }
    result.map(|response| (response, hide_progress))
}

/// The client's `return_progress` value before the gateway set it.
struct Progress {
    original: Option<Value>,
}

/// Sets `return_progress` for a supported attempt. Returns the client's value,
/// or `None` when the attempt must not be asked.
fn ask_for_progress(
    target: &Target<'_>,
    endpoint: Endpoint,
    body: &mut Map<String, Value>,
) -> Option<Progress> {
    if !matches!(
        endpoint.kind,
        EndpointKind::ChatCompletions | EndpointKind::Completions
    ) || body.get("stream") != Some(&Value::Bool(true))
        || !matches!(
            target.engine,
            Some(Engine::Radiance | Engine::Basalt | Engine::Strata | Engine::LlamaCpp)
        )
    {
        return None;
    }
    Some(Progress {
        original: body.insert("return_progress".to_owned(), Value::Bool(true)),
    })
}

/// How much pre-generation output may be buffered while waiting for the
/// first answer-bearing chunk. Past this the answer is committed anyway,
/// so a stream of progress chunks cannot buffer without bound.
const MAX_PEEK_BUFFER: usize = 1 << 20;

/// Reads a successful SSE answer until its first answer-bearing chunk,
/// keeping every chunk read so far in front of the rest of the stream.
///
/// A stream error before that point is a pre-commit failure and is
/// returned as a [`SendError`], so `generate` can try the next backend.
/// Pre-generation chunks are fed to the recording as they arrive, which
/// reports their prompt tokens to the slot while the stream is still
/// held; the relay feeds the buffered chunks again when it replays them,
/// which is harmless for progress (the slot report is de-duplicated).
/// The committing chunk is left for the relay, so it is measured once.
async fn peek_before_first_answer(
    response: reqwest::Response,
    recording: &mut Recording,
) -> Result<reqwest::Response, SendError> {
    let status = response.status();
    let headers = response.headers().clone();
    let mut upstream = response.bytes_stream();
    let mut splitter = Splitter::default();
    let mut prefix: Vec<Bytes> = Vec::new();
    let mut buffered = 0usize;
    loop {
        match upstream.next().await {
            Some(Ok(chunk)) => {
                buffered += chunk.len();
                prefix.push(chunk.clone());
                let mut commit = false;
                for event in splitter.push(&chunk) {
                    match data(&event).and_then(|d| serde_json::from_str::<Value>(&d).ok()) {
                        Some(value) if relay::is_pre_generation_event(&value) => {
                            recording.event(&value);
                        }
                        Some(_) => commit = true,
                        // Non-JSON data such as `[DONE]` commits; a
                        // metadata-only frame does not.
                        None => {
                            if data(&event).is_some() {
                                commit = true;
                            }
                        }
                    }
                    if commit {
                        break;
                    }
                }
                if commit || buffered > MAX_PEEK_BUFFER {
                    break;
                }
            }
            Some(Err(error)) => return Err(send_error(error)),
            // EOF before any answer: commit what arrived rather than
            // retrying a stream that already ended.
            None => break,
        }
    }
    let chained = stream::iter(prefix.into_iter().map(Ok::<Bytes, reqwest::Error>)).chain(upstream);
    let mut rebuilt: axum::http::Response<reqwest::Body> =
        axum::http::Response::new(reqwest::Body::wrap_stream(chained));
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    Ok(rebuilt.into())
}

/// Tries other efforts when the model rejects the requested one. If it accepts none, the client
/// gets the error for the one it requested.
async fn send_with_effort(
    app: &App,
    target: &Target<'_>,
    headers: &HeaderMap,
    body: &mut Map<String, Value>,
    effort: &Effort,
) -> Result<reqwest::Response, SendError> {
    let id = (target.url.as_str(), target.model);
    let mut refused = Vec::new();
    let mut answer = None;
    for step in app.refusals.order(id, effort, Instant::now()) {
        effort.apply(body, step);
        let response = try_send(app, target, headers, body).await?;
        let (mut response, is_rejected) = check_effort(response, step).await?;
        if !is_rejected {
            // Another error does not show that the model accepts this step.
            if response.status().is_success() {
                app.refusals
                    .learn(id, effort, &refused, step, Instant::now());
            }
            if step != effort.requested() {
                let level = HeaderValue::from_static(step.name());
                response.headers_mut().insert(EFFORT_HEADER, level);
            }
            return Ok(response);
        }
        refused.push(step);
        if step == effort.requested() {
            answer = Some(response);
        }
    }
    answer.ok_or_else(|| SendError::Lost("no effort was tried".to_owned()))
}

/// Whether the answer rejects the effort. Returns the answer too, since looking at it consumes it.
async fn check_effort(
    response: reqwest::Response,
    step: Step,
) -> Result<(reqwest::Response, bool), SendError> {
    if !effort::may_be_rejection(response.status()) {
        return Ok((response, false));
    }
    let mut copy = Response::new(());
    *copy.status_mut() = response.status();
    *copy.headers_mut() = response.headers().clone();
    let body = response.bytes().await.map_err(send_error)?;
    let is_rejected = effort::is_rejection(&body, step);
    Ok((copy.map(|()| body).into(), is_rejected))
}

async fn try_send(
    app: &App,
    target: &Target<'_>,
    headers: &HeaderMap,
    body: &Map<String, Value>,
) -> Result<reqwest::Response, SendError> {
    send_request(app.http.post(&target.url).json(body), target, headers).await
}

/// Sends a prepared request with the headers and the key every request to a target gets.
pub(super) async fn send_request(
    mut request: reqwest::RequestBuilder,
    target: &Target<'_>,
    headers: &HeaderMap,
) -> Result<reqwest::Response, SendError> {
    for name in &FORWARDED_HEADERS {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    if let Some(key) = target.api_key {
        request = request.bearer_auth(key.expose());
    }
    let response = request.send().await.map_err(send_error)?;
    // The answers of an engine that is starting or stopping, and of a proxy in front of a dead one.
    // With 401, it refuses the key in the config. A client would take that for its own key.
    if matches!(response.status().as_u16(), 401 | 502 | 503) {
        return Err(SendError::Status(response.status()));
    }
    Ok(response)
}

pub(super) fn send_error(error: reqwest::Error) -> SendError {
    // With its causes, which say what actually went wrong.
    let reason = |error| format!("{:#}", anyhow::Error::from(error));
    if error.is_connect() {
        SendError::Connect(reason(error.without_url()))
    } else if error.is_timeout() {
        SendError::TimedOut
    } else {
        SendError::Lost(reason(error.without_url()))
    }
}

/// Passes the answer on. The slot is held until the body has been sent or the client is gone.
fn respond(
    upstream: reqwest::Response,
    slot: Option<SlotGuard>,
    hide_usage: bool,
    hide_progress: bool,
    capture: Option<StatefulCapture>,
    mut recording: Recording,
    shutdown: watch::Receiver<bool>,
) -> Response {
    let record = &mut recording.record;
    record.status = upstream.status().as_u16();
    let route = record.route.unwrap_or(RouteKind::Primary);
    let mut response = head(
        &upstream,
        record.target.as_deref().unwrap_or_default(),
        route,
    );
    *response.body_mut() = if let Some(capture) = capture {
        let events = stateful_events(upstream.bytes_stream(), capture, shutdown);
        relay::body(
            events,
            Format::Events {
                splitter: Splitter::default(),
                hide_usage: false,
                hide_progress: false,
            },
            recording,
            slot,
        )
    } else {
        let format = if is_sse(upstream.headers()) {
            Format::Events {
                splitter: Splitter::default(),
                hide_usage,
                hide_progress,
            }
        } else {
            Format::whole()
        };
        relay::body(upstream.bytes_stream(), format, recording, slot)
    };
    response
}

/// Status and headers of the answer, with an empty body.
pub(super) fn head(upstream: &reqwest::Response, target: &str, route: RouteKind) -> Response {
    let mut headers = upstream.headers().clone();
    for name in &HOP_HEADERS {
        headers.remove(name);
    }
    if is_sse(&headers) {
        // Events can be left out, so an announced length may be wrong.
        headers.remove(header::CONTENT_LENGTH);
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        // nginx would otherwise collect the stream before passing it on.
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    if let Ok(target) = HeaderValue::from_str(target) {
        headers.insert(TARGET_HEADER, target);
    }
    headers.insert(ROUTE_HEADER, HeaderValue::from_static(route.as_str()));
    let mut response = Response::default();
    *response.status_mut() = upstream.status();
    *response.headers_mut() = headers;
    response
}

pub(super) fn is_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewConversation;

    fn storage_state(
        id: &str,
        conversation_id: Option<&str>,
        version: Option<i64>,
        generation: Option<String>,
    ) -> Stateful {
        let input = json!({"role": "user", "content": format!("{id} input")});
        let original_request = json!({"input": input});
        let upstream_input = vec![original_request["input"].clone()];
        let new_input = vec![original_request["input"].clone()];
        Stateful {
            id: id.to_owned(),
            streaming: false,
            background: false,
            store: true,
            responses_days: 30,
            created_at: 0,
            parent_response_id: None,
            conversation_id: conversation_id.map(str::to_owned),
            conversation_version: version,
            conversation_generation: generation,
            backend_id: None,
            requested_model: "model-a".to_owned(),
            original_request,
            upstream_input,
            new_input,
            conversation_item_ids: HashSet::new(),
        }
    }

    fn active_row(state: &Stateful) -> NewResponse {
        let mut row = NewResponse::new(
            "laptop",
            state.id.clone(),
            state.requested_model.clone(),
            state.original_request.clone(),
            Value::Array(state.upstream_input.clone()),
        );
        row.conversation_id.clone_from(&state.conversation_id);
        row.status = "in_progress".to_owned();
        row
    }

    #[test]
    fn reencoding_preserves_metadata_and_rejects_unsafe_types() {
        let raw = b": comment\nid: abc\nretry: 100\nevent: response.created\ndata: {\"type\":\"response.created\",\"response\":{}}\n\n";
        let event = serde_json::json!({
            "type": "response.created",
            "response": {"id": "gateway"}
        });
        let encoded = reencode_stateful_event(raw, &event).unwrap();
        let text = String::from_utf8(encoded).unwrap();
        assert!(
            text.starts_with(": comment\nid: abc\nretry: 100\nevent: response.created\ndata: ")
        );
        assert!(text.contains("\"id\":\"gateway\""));

        let malicious = serde_json::json!({"type": "bad\n event: injected"});
        assert!(reencode_stateful_event(raw, &malicious).is_none());
    }

    #[test]
    fn nonterminal_event_names_are_canonical_and_bare_cr_is_rejected() {
        let raw = b"event: response.completed\nid: keep\ndata: {\"type\":\"response.created\"}\n\n";
        let event = serde_json::json!({"type": "response.created"});
        let encoded = reencode_stateful_event(raw, &event).unwrap();
        let text = String::from_utf8(encoded).unwrap();
        assert!(text.starts_with("event: response.created\nid: keep\ndata: "));
        assert!(!text.contains("event: response.completed"));

        let injected = b"event: response.created\revent: response.completed\ndata: {}\n\n";
        assert!(reencode_stateful_event(injected, &event).is_none());
    }

    #[test]
    fn terminal_reencoding_changes_the_event_name() {
        let raw = b"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";
        let event = serde_json::json!({
            "type": "response.failed",
            "response": {"status": "failed"}
        });
        let encoded = reencode_stateful_event(raw, &event).unwrap();
        let text = String::from_utf8(encoded).unwrap();
        assert!(text.starts_with("event: response.failed\ndata: "));
        assert!(!text.contains("event: response.completed"));
    }

    #[test]
    fn response_parts_defaults_missing_status_and_rejects_invalid_shapes() {
        for response in [
            json!({"output": [], "status": 7}),
            json!({"output": [], "status": "in_progress"}),
            json!([]),
            json!({"status": "completed"}),
        ] {
            assert!(response_parts(&response).is_err(), "{response}");
        }
        for response in [json!({"output": []}), json!({"output": [], "status": null})] {
            let (output, status) = response_parts(&response).unwrap();
            assert_eq!(output, Vec::<Value>::new());
            assert_eq!(status, "completed");
        }
        let (output, status) = response_parts(&json!({
            "output": [{"type": "message"}],
            "status": "completed"
        }))
        .unwrap();
        assert_eq!(output, vec![json!({"type": "message"})]);
        assert_eq!(status, "completed");
        for status in ["failed", "cancelled", "incomplete"] {
            let (output, parsed) = response_parts(&json!({"status": status})).unwrap();
            assert_eq!(output, Vec::<Value>::new());
            assert_eq!(parsed, status);
        }
    }

    #[tokio::test]
    async fn completed_standalone_save_validates_output_items() {
        for (index, output) in [json!([{"type": "message"}]), json!([42])]
            .into_iter()
            .enumerate()
        {
            let (db, _dir) = crate::db::testing::temp_db().await;
            let state = storage_state(&format!("resp_malformed_{index}"), None, None, None);
            let row = active_row(&state);
            db.insert_response(&row).await.unwrap();
            let items = output.as_array().unwrap().clone();
            let response = json!({
                "id": state.id,
                "status": "completed",
                "output": output
            });
            assert!(
                state
                    .save_response_with_cleanup(&db, &row, &response, &items, "completed")
                    .await
                    .is_err()
            );
            assert_eq!(
                db.load_response("laptop", &state.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "in_progress"
            );
        }
    }

    #[tokio::test]
    async fn completed_standalone_keeps_unknown_output_for_retrieval() {
        let (db, _dir) = crate::db::testing::temp_db().await;
        let state = storage_state("resp_unknown_output", None, None, None);
        let row = active_row(&state);
        db.insert_response(&row).await.unwrap();
        let output = json!([{"type": "future_item", "value": 1}]);
        let response = json!({
            "id": state.id,
            "status": "completed",
            "output": output
        });
        state
            .save_response_with_cleanup(
                &db,
                &row,
                &response,
                output.as_array().unwrap(),
                "completed",
            )
            .await
            .unwrap();
        let stored = db
            .load_response("laptop", &state.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "completed");
        assert_eq!(stored.response.as_ref().unwrap()["output"], output);
        assert!(
            crate::proxy::responses::validate_replay_input(
                stored.response.as_ref().unwrap()["output"]
                    .as_array()
                    .unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn final_event_boundaries_are_exact() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"data: x", b"data: x\n\n"),
            (b"data: x\n", b"data: x\n\n"),
            (b"data: x\r\n", b"data: x\r\n\r\n"),
            (b"data: x\n\n", b"data: x\n\n"),
            (b"data: x\r\n\r\n", b"data: x\r\n\r\n"),
            (b"data: x\n\r\n", b"data: x\n\r\n"),
            (b"data: x\r\n\n", b"data: x\r\n\n"),
            (b"", b""),
        ];
        for &(input, expected) in cases {
            let mut output = input.to_vec();
            terminate_final_event(&mut output);
            assert_eq!(output, expected, "input: {input:?}");
        }
    }

    #[tokio::test]
    async fn unsuccessful_terminal_rows_do_not_append_conversation_history() {
        for status in ["failed", "cancelled", "incomplete"] {
            let (db, _dir) = crate::db::testing::temp_db().await;
            let conversation_id = format!("conv_{status}");
            db.insert_conversation(&NewConversation::new("laptop", conversation_id.clone()))
                .await
                .unwrap();
            let conversation = db
                .load_conversation("laptop", &conversation_id)
                .await
                .unwrap()
                .unwrap();

            let completed = storage_state(
                "resp_completed",
                Some(&conversation_id),
                Some(conversation.version),
                Some(conversation.generation.clone()),
            );
            let completed_row = active_row(&completed);
            db.insert_response(&completed_row).await.unwrap();
            let completed_output = json!({
                "id": "out_completed",
                "type": "compaction",
                "encrypted_content": "done"
            });
            let completed_response = json!({
                "id": completed.id,
                "status": "completed",
                "output": [completed_output.clone()]
            });
            completed
                .save_response_with_cleanup(
                    &db,
                    &completed_row,
                    &completed_response,
                    std::slice::from_ref(&completed_output),
                    "completed",
                )
                .await
                .unwrap();

            let conversation = db
                .load_conversation("laptop", &conversation_id)
                .await
                .unwrap()
                .unwrap();
            let unsuccessful_id = format!("resp_{status}");
            let unsuccessful = storage_state(
                &unsuccessful_id,
                Some(&conversation_id),
                Some(conversation.version),
                Some(conversation.generation.clone()),
            );
            let unsuccessful_row = active_row(&unsuccessful);
            db.insert_response(&unsuccessful_row).await.unwrap();
            let unsuccessful_output = json!({
                "id": format!("out_{status}"),
                "type": "compaction",
                "encrypted_content": "not history"
            });
            let unsuccessful_response = json!({
                "id": unsuccessful.id,
                "status": status,
                "output": [unsuccessful_output.clone()]
            });
            unsuccessful
                .save_response_with_cleanup(
                    &db,
                    &unsuccessful_row,
                    &unsuccessful_response,
                    std::slice::from_ref(&unsuccessful_output),
                    status,
                )
                .await
                .unwrap();

            let items = db
                .list_conversation_items("laptop", &conversation_id)
                .await
                .unwrap();
            assert_eq!(items.len(), 2, "status: {status}; items: {items:?}");
            assert_eq!(items[0].item, completed.new_input[0]);
            assert_eq!(items[1].item["id"], "out_completed");
            let latest = db
                .load_latest_response("laptop", &conversation_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(latest.id, completed.id);
            let stored = db
                .load_response("laptop", &unsuccessful_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.status, status);
            assert_eq!(stored.response.unwrap()["status"], status);
        }
    }

    #[tokio::test]
    async fn reservation_error_preserves_a_preexisting_active_row() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        let state = storage_state("resp_reservation_collision", None, None, None);
        let existing = active_row(&state);
        server.app.db.insert_response(&existing).await.unwrap();
        let caller = server.app.caller(crate::testing::KEY).unwrap();
        let recording = Recording::new(&server.app.metrics, &caller.key.id, Api::Responses);

        assert!(
            state
                .reserve(&server.app, &caller, &recording)
                .await
                .is_err()
        );
        let current = server
            .app
            .db
            .load_response("laptop", &state.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.status, "in_progress");
    }

    #[tokio::test]
    async fn cancelling_reservation_waits_for_insert_and_cleans_committed_row() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        let state = storage_state("resp_cancel_reservation", None, None, None);
        let id = state.id.clone();
        // Hold the SQLite writer so the insertion cannot finish before the
        // outer reservation future is cancelled.
        let tx = server.app.db.begin_write().await.unwrap();
        let app = server.app.clone();
        let task = tokio::spawn(async move {
            let caller = app.caller(crate::testing::KEY).unwrap();
            let recording = Recording::new(&app.metrics, &caller.key.id, Api::Responses);
            let _ = state.reserve(&app, &caller, &recording).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        let _ = task.await;
        tx.commit().await.unwrap();

        for _ in 0..500 {
            if let Some(row) = server.app.db.load_response("laptop", &id).await.unwrap()
                && row.status == "failed"
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("cancelled reservation left an active or missing row");
    }
}
