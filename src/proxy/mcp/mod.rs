//! An MCP server, with which agents such as Claude Code can make pictures and videos. The tools do
//! the same as the HTTP routes, so slots, permissions and the log apply to them.

mod files;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{
        CallToolResult, ContentBlock, Implementation, ProgressNotificationParam,
        ServerCapabilities, ServerConfig,
    },
    schemars::{self, JsonSchema},
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, interval};

pub use files::{Picture, Pictures, content_type};

use files::Purpose;

use super::{
    forward::shutdown_error,
    media::{self, MediaBody, Part},
    videos,
};
use crate::{
    config::{Api, Backend, Modality, Model, Scope},
    db::now_ms,
    error::ApiError,
    jobs,
    state::{App, Caller},
};

/// Pictures in an answer are base64.
const MAX_ANSWER: usize = 512 << 20;
const MAX_PICTURES: u32 = 4;
/// Clients give up on a tool after a minute by default.
const MAX_WAIT_SECS: u32 = 50;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
const VIDEO_INTERVAL: Duration = Duration::from_millis(500);

const INSTRUCTIONS: &str = "Makes and edits pictures and videos with the models of this server. \
    Pictures have ids, which other tools accept; ids and links are valid for an hour. To use a \
    local file, call create_upload first.";

pub fn routes() -> Router<Arc<App>> {
    Router::new().route("/mcp", post(serve)).route(
        "/mcp/files/{token}",
        get(files::download).put(files::upload),
    )
}

async fn serve(State(app): State<Arc<App>>, request: Request) -> Response {
    if *app.shutdown.borrow() {
        return shutdown_error().response(Api::OpenAi);
    }
    if let Err(error) = app.authenticate(request.headers(), &[Scope::Mcp]) {
        return error.response(Api::OpenAi);
    }
    // Checks of the host protect servers without a password from other websites.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .disable_allowed_hosts();
    let sessions = Arc::new(NeverSessionManager::default());
    let service = StreamableHttpService::new(
        move || {
            Ok(Tools {
                app: Arc::clone(&app),
            })
        },
        sessions,
        config,
    );
    service.handle(request).await.map(Body::new).into_response()
}

#[derive(Clone)]
struct Tools {
    app: Arc<App>,
}

/// More fields for the engine.
type Extra = Map<String, Value>;

#[derive(Debug, Deserialize, JsonSchema)]
struct GenerateImage {
    /// What the picture shows.
    prompt: String,
    /// A name from `list_media_models`. Default: the first one that can do it.
    model: Option<String>,
    /// Width and height, such as 1024x1024.
    size: Option<String>,
    /// How many pictures, 1 to 4. Default: 1, or 5 if the model only makes videos of several frames.
    n: Option<u32>,
    /// png, jpeg or webp. Default: jpeg.
    output_format: Option<String>,
    /// More fields of the engine's image API, such as seed, `negative_prompt`,
    /// `num_inference_steps` or loras.
    #[serde(default)]
    extra: Extra,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditImage {
    /// Ids of the pictures to edit or to use as references.
    images: Vec<String>,
    /// What to change. Upscalers need none.
    prompt: Option<String>,
    /// Id of a mask that marks the area to repaint in the first picture.
    mask: Option<String>,
    /// A name from `list_media_models`. Default: the first one that can do it.
    model: Option<String>,
    /// Width and height, such as 1024x1024.
    size: Option<String>,
    /// How many pictures, 1 to 4.
    n: Option<u32>,
    /// png, jpeg or webp. Default: jpeg.
    output_format: Option<String>,
    /// More fields of the engine's image API, such as seed or scale.
    #[serde(default)]
    extra: Extra,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GenerateVideo {
    /// What happens in the video.
    prompt: String,
    /// A name from `list_media_models`. Default: the first one that can do it.
    model: Option<String>,
    /// Width and height, such as 1344x768.
    size: Option<String>,
    /// Length in seconds.
    seconds: Option<f64>,
    /// Id of a picture to start with.
    first_frame: Option<String>,
    /// Id of a picture to end with.
    last_frame: Option<String>,
    /// More fields of the engine's video API, such as seed or `num_inference_steps`.
    #[serde(default)]
    extra: Extra,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetVideo {
    /// The id from `generate_video`.
    id: String,
    /// How long to wait for the end, 0 to 50 seconds. Default: 50.
    wait_seconds: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CancelVideo {
    /// The id from `generate_video`.
    id: String,
}

type Context = RequestContext<RoleServer>;
type Answer = Result<CallToolResult, ErrorData>;

#[tool_router]
impl Tools {
    #[tool(
        description = "Lists the image and video models with their limits, such as sizes, steps and numbers of reference pictures.",
        annotations(read_only_hint = true)
    )]
    async fn list_media_models(&self, context: Context) -> Answer {
        let models = async {
            let caller = self.caller(&context)?;
            let models: Vec<_> = models(&caller)
                .map(|(model, apis)| {
                    json!({
                        "name": model.name,
                        "makes": apis,
                        "capabilities": media::capabilities(&caller.snapshot, model),
                    })
                })
                .collect();
            Ok(vec![text(&json!({"models": models}))])
        };
        answer(models.await)
    }

    #[tool(
        description = "Makes pictures from a text. Returns them with an id and a download link each."
    )]
    async fn generate_image(
        &self,
        Parameters(input): Parameters<GenerateImage>,
        context: Context,
    ) -> Answer {
        let work = async {
            let caller = self.caller(&context)?;
            let model = choose(&caller, input.model, Api::Images, "image_generation")?;
            let format = output_format(input.output_format.as_deref())?;
            let mut body = input.extra;
            body.insert("prompt".to_owned(), input.prompt.into());
            common(&mut body, model, input.size);
            pictures(&mut body, input.n, format)?;
            let body = MediaBody::Json(body);
            self.images("/v1/images/generations", caller, body, format, &context)
                .await
        };
        answer(self.with_progress(&context, work).await)
    }

    #[tool(
        description = "Changes pictures, combines them, repaints a masked area, or upscales. Takes ids of pictures and returns new pictures with an id and a download link each."
    )]
    async fn edit_image(
        &self,
        Parameters(input): Parameters<EditImage>,
        context: Context,
    ) -> Answer {
        let work = async {
            let caller = self.caller(&context)?;
            if input.images.is_empty() {
                return Err(ApiError::BadRequest("images must not be empty".to_owned()));
            }
            let model = choose(&caller, input.model, Api::Images, "image_edit")?;
            let format = output_format(input.output_format.as_deref())?;
            let mut body = input.extra;
            if let Some(prompt) = input.prompt {
                body.insert("prompt".to_owned(), prompt.into());
            }
            common(&mut body, model, input.size);
            pictures(&mut body, input.n, format)?;
            let field = if input.images.len() == 1 {
                "image"
            } else {
                "image[]"
            };
            let mut named: Vec<_> = input.images.iter().map(|id| (field, id)).collect();
            named.extend(input.mask.iter().map(|id| ("mask", id)));
            let body = self.form(&caller, body, &named)?;
            self.images("/v1/images/edits", caller, body, format, &context)
                .await
        };
        answer(self.with_progress(&context, work).await)
    }

    #[tool(
        description = "Prepares the upload of a local PNG, JPEG or WebP file. Returns the id the picture will have, and the command that uploads it. Works once."
    )]
    async fn create_upload(&self, context: Context) -> Answer {
        let upload = || {
            let caller = self.caller(&context)?;
            let id = files::new_id();
            let url = self.link(&context, Purpose::Upload, &id, &caller.key.id)?;
            Ok(vec![text(&json!({
                "image_id": id,
                "upload_url": url,
                "command": format!("curl --fail-with-body -T FILE '{url}'"),
            }))])
        };
        answer(upload())
    }

    #[tool(
        description = "Starts a video, which takes minutes. Returns its id at once; then call get_video until it is completed."
    )]
    async fn generate_video(
        &self,
        Parameters(input): Parameters<GenerateVideo>,
        context: Context,
    ) -> Answer {
        let work = async {
            let caller = self.caller(&context)?;
            let model = choose(&caller, input.model, Api::Videos, "video_generation")?;
            let mut body = input.extra;
            body.insert("prompt".to_owned(), input.prompt.into());
            common(&mut body, model, input.size);
            if let Some(seconds) = input.seconds {
                // Engines may want whole numbers without a fraction.
                let seconds = if seconds.fract() == 0.0 && (0.0..1e6).contains(&seconds) {
                    serde_json::from_str(&format!("{seconds:.0}")).unwrap_or_default()
                } else {
                    json!(seconds)
                };
                body.insert("seconds".to_owned(), seconds);
            }
            let frames = [
                ("first_frame", &input.first_frame),
                ("last_frame", &input.last_frame),
            ];
            let frames: Vec<_> = frames
                .into_iter()
                .filter_map(|(name, id)| Some((name, id.as_ref()?)))
                .collect();
            let body = if frames.is_empty() {
                MediaBody::Json(body)
            } else {
                self.form(&caller, body, &frames)?
            };
            let response = videos::submit(&self.app, caller, HeaderMap::new(), body).await?;
            let state = read(response).await?;
            Ok(vec![text(&json!({
                "id": state["id"],
                "status": state["status"],
                "next": "call get_video with this id",
            }))])
        };
        answer(self.with_progress(&context, work).await)
    }

    #[tool(
        description = "Waits for a video and returns its state, with a download link when it is completed. Call it again while the status is queued or in_progress.",
        annotations(read_only_hint = true)
    )]
    async fn get_video(&self, Parameters(input): Parameters<GetVideo>, context: Context) -> Answer {
        let work = async {
            let caller = self.caller(&context)?;
            let wait = input
                .wait_seconds
                .unwrap_or(MAX_WAIT_SECS)
                .min(MAX_WAIT_SECS);
            let end = Instant::now() + Duration::from_secs(wait.into());
            let mut shutdown = self.app.shutdown.subscribe();
            let state = loop {
                let job = videos::job_of(&self.app, &caller.key.id, &input.id).await?;
                let state = videos::state(&self.app, job);
                if jobs::has_ended(&state) || Instant::now() >= end {
                    break state;
                }
                tokio::select! {
                    () = tokio::time::sleep(VIDEO_INTERVAL) => {}
                    _ = shutdown.wait_for(|stop| *stop) => break state,
                }
            };
            let mut answer = json!({"id": input.id, "status": state["status"]});
            for field in ["progress", "phase", "error"] {
                if !state[field].is_null() {
                    answer[field] = state[field].clone();
                }
            }
            if state["status"] == "completed" {
                answer["url"] = self
                    .link(&context, Purpose::Video, &input.id, &caller.key.id)?
                    .into();
            }
            Ok(vec![text(&answer)])
        };
        answer(self.with_progress(&context, work).await)
    }

    #[tool(
        description = "Cancels a video that is not completed, or deletes a completed one.",
        annotations(destructive_hint = true)
    )]
    async fn cancel_video(
        &self,
        Parameters(input): Parameters<CancelVideo>,
        context: Context,
    ) -> Answer {
        let work = async {
            let caller = self.caller(&context)?;
            let job = videos::job_of(&self.app, &caller.key.id, &input.id).await?;
            let state = read(videos::remove(&self.app, &job).await?).await?;
            Ok(vec![text(&state)])
        };
        answer(work.await)
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the macro writes such functions"
)]
#[tool_handler]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("llama-lb", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

impl Tools {
    fn caller(&self, context: &Context) -> Result<Caller, ApiError> {
        let parts = context.extensions.get::<Parts>();
        let headers = &parts.ok_or(ApiError::Unauthorized)?.headers;
        self.app.authenticate(headers, &[Scope::Mcp])
    }

    /// Tells the client now and then that a tool is still at work, and stops the work when the
    /// client leaves.
    async fn with_progress<T>(
        &self,
        context: &Context,
        work: impl Future<Output = Result<T, ApiError>> + Send,
    ) -> Result<T, ApiError> {
        let token = context.meta.get_progress_token();
        let started = Instant::now();
        let mut ticks = interval(PROGRESS_INTERVAL);
        ticks.tick().await;
        tokio::pin!(work);
        loop {
            tokio::select! {
                result = &mut work => return result,
                () = context.ct.cancelled() => {
                    return Err(ApiError::BadRequest("the client disconnected".to_owned()));
                }
                _ = ticks.tick() => {
                    if let Some(token) = &token {
                        let seconds = started.elapsed().as_secs_f64().round();
                        let progress = ProgressNotificationParam::new(token.clone(), seconds)
                            .with_message(format!("working for {seconds} seconds"));
                        let _ = context.peer.notify_progress(progress).await;
                    }
                }
            }
        }
    }

    /// A form with the given pictures, by field.
    fn form(
        &self,
        caller: &Caller,
        fields: Map<String, Value>,
        pictures: &[(&'static str, &String)],
    ) -> Result<MediaBody, ApiError> {
        let text = |(name, value): (String, Value)| match value {
            Value::String(text) => Part::text(name, text),
            other => Part::text(name, other.to_string()),
        };
        let mut parts: Vec<_> = fields.into_iter().map(text).collect();
        for (field, id) in pictures {
            let picture = self.app.pictures.get(id, &caller.key.id, now_ms());
            let picture = picture.ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "there is no picture {id:?}; pictures are kept for an hour"
                ))
            })?;
            let extension = picture.content_type.trim_start_matches("image/");
            parts.push(Part::file(
                (*field).to_owned(),
                format!("{id}.{extension}"),
                picture.content_type.to_owned(),
                picture.data,
            ));
        }
        Ok(MediaBody::Form(parts))
    }

    /// Sends an image request, and keeps the pictures it is answered with.
    async fn images(
        &self,
        path: &'static str,
        caller: Caller,
        body: MediaBody,
        format: &'static str,
        context: &Context,
    ) -> Result<Vec<ContentBlock>, ApiError> {
        let endpoint = media::image_endpoint(path, true);
        let response = media::send(&self.app, &caller, endpoint, &HeaderMap::new(), body).await?;
        let answer = read(response).await?;
        let mut blocks = Vec::new();
        for item in answer["data"].as_array().into_iter().flatten() {
            let Some(encoded) = item["b64_json"].as_str() else {
                // Some engines keep pictures themselves.
                blocks.push(text(&json!({"url": item["url"]})));
                continue;
            };
            let data = STANDARD.decode(encoded).map_err(|_| {
                ApiError::Unavailable("the backend sent a damaged picture".to_owned())
            })?;
            let content_type = files::content_type(&data).unwrap_or(format);
            let id = files::new_id();
            let picture = Picture {
                content_type,
                data: Bytes::from(data),
            };
            self.app
                .pictures
                .add(&id, &caller.key.id, picture, now_ms());
            let url = self.link(context, Purpose::Picture, &id, &caller.key.id)?;
            blocks.push(ContentBlock::image(encoded, content_type));
            blocks.push(text(&json!({"image_id": id, "url": url})));
        }
        if blocks.is_empty() {
            return Err(ApiError::Unavailable(
                "the backend sent no picture".to_owned(),
            ));
        }
        Ok(blocks)
    }

    fn link(
        &self,
        context: &Context,
        purpose: Purpose,
        id: &str,
        api_key_id: &str,
    ) -> Result<String, ApiError> {
        let snapshot = self.app.live.snapshot();
        let server = &snapshot.config().server;
        let base = server.public_url.clone().unwrap_or_else(|| {
            let parts = context.extensions.get::<Parts>();
            let base = parts.map(address).unwrap_or_default();
            format!("{base}{}", server.public_base_path)
        });
        let token = files::token(&self.app.live.keys, purpose, id, api_key_id, now_ms()).map_err(
            |error| {
                tracing::error!("{error:#}");
                ApiError::Unavailable("the link could not be made".to_owned())
            },
        )?;
        Ok(format!("{}/mcp/files/{token}", base.trim_end_matches('/')))
    }
}

/// Where the client has reached this server. Only the client itself gets to see it.
fn address(parts: &Parts) -> String {
    let header = |name| parts.headers.get(name)?.to_str().ok();
    let host = header(header::HOST.as_str())
        .or_else(|| {
            parts
                .uri
                .authority()
                .map(axum::http::uri::Authority::as_str)
        })
        .unwrap_or("localhost");
    let is_https = header("x-forwarded-proto").is_some_and(|p| p.eq_ignore_ascii_case("https"));
    format!("{}://{host}", if is_https { "https" } else { "http" })
}

/// The media models a caller may use, with what they make.
fn models(caller: &Caller) -> impl Iterator<Item = (&Model, Vec<Api>)> {
    let config = caller.snapshot.config();
    config
        .models
        .iter()
        .filter(|model| model.enabled && caller.key.allows(&model.name))
        .filter_map(|model| {
            let has = |api: &Api| {
                let mut backends = config.backends.iter();
                let made = match api {
                    Api::Videos => Modality::Video,
                    _ => Modality::Image,
                };
                backends.any(|b| {
                    b.enabled
                        && b.model == model.name
                        && b.serves(*api)
                        && config.outputs(b).contains(&made)
                })
            };
            let apis: Vec<_> = [Api::Images, Api::Videos].into_iter().filter(has).collect();
            (!apis.is_empty()).then_some((model, apis))
        })
}

/// The named model, or the first one with a capability. Engines without a description count as
/// capable.
fn choose(
    caller: &Caller,
    name: Option<String>,
    api: Api,
    capability: &str,
) -> Result<String, ApiError> {
    if let Some(name) = name {
        return Ok(name);
    }
    let backends = &caller.snapshot.config().backends;
    let makes_stills = |model: &Model| {
        let mut own = backends
            .iter()
            .filter(|b| b.enabled && b.model == model.name);
        own.all(Backend::makes_stills)
    };
    let can = |model: &Model, capability: &str| {
        media::capabilities(&caller.snapshot, model).is_none_or(|c| c[capability] == true)
    };
    let able = || models(caller).filter(|(_, apis)| apis.contains(&api));
    able()
        .find(|(model, _)| !(api == Api::Images && makes_stills(model)) && can(model, capability))
        .or_else(|| {
            // Frames of a video are better than no picture.
            let mut able = able().filter(|_| capability == "image_generation");
            able.find(|(model, _)| {
                media::capabilities(&caller.snapshot, model).is_none_or(|c| {
                    // WanGP says it itself.
                    c.get("image_from_video").map_or_else(
                        || makes_stills(model) && c["video_generation"] == true,
                        |can| can == true,
                    )
                })
            })
        })
        .map(|(model, _)| model.name.clone())
        .ok_or_else(|| {
            ApiError::BadRequest("no model for this is available to this API key".to_owned())
        })
}

fn common(body: &mut Map<String, Value>, model: String, size: Option<String>) {
    body.insert("model".to_owned(), model.into());
    if let Some(size) = size {
        body.insert("size".to_owned(), size.into());
    }
    // A tool has one answer.
    body.shift_remove("stream");
}

fn pictures(
    body: &mut Map<String, Value>,
    n: Option<u32>,
    format: &'static str,
) -> Result<(), ApiError> {
    // Without it, the model decides.
    if let Some(n) = n {
        if !(1..=MAX_PICTURES).contains(&n) {
            return Err(ApiError::BadRequest(format!(
                "n must be between 1 and {MAX_PICTURES}"
            )));
        }
        body.insert("n".to_owned(), n.into());
    }
    let format = format.trim_start_matches("image/");
    body.insert("output_format".to_owned(), format.into());
    Ok(())
}

/// The content type of a format.
fn output_format(name: Option<&str>) -> Result<&'static str, ApiError> {
    match name {
        // Much smaller than a PNG, which matters because the model reads the picture.
        None | Some("jpeg" | "jpg") => Ok("image/jpeg"),
        Some("png") => Ok("image/png"),
        Some("webp") => Ok("image/webp"),
        Some(_) => Err(ApiError::BadRequest(
            "output_format must be png, jpeg or webp".to_owned(),
        )),
    }
}

/// The JSON of an answer. That of a failed request becomes an error.
async fn read(response: Response) -> Result<Value, ApiError> {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), MAX_ANSWER)
        .await
        .map_err(|_| ApiError::Unavailable("the answer of the backend was cut off".to_owned()))?;
    let body = serde_json::from_slice::<Value>(&bytes);
    if status.is_success() {
        return body
            .map_err(|_| ApiError::Unavailable("the backend did not answer with JSON".to_owned()));
    }
    let message = body
        .ok()
        .and_then(|body| Some(body["error"]["message"].as_str()?.to_owned()))
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(&bytes);
            text.chars().take(500).collect()
        });
    Err(ApiError::BadRequest(format!(
        "the backend answered {status}: {message}"
    )))
}

fn text(value: &Value) -> ContentBlock {
    ContentBlock::text(value.to_string())
}

/// Models can react to a failed tool, unlike to an error of the protocol.
#[expect(clippy::unnecessary_wraps, reason = "what a tool returns")]
fn answer(result: Result<Vec<ContentBlock>, ApiError>) -> Answer {
    Ok(match result {
        Ok(content) => CallToolResult::success(content),
        Err(error) => CallToolResult::error(vec![ContentBlock::text(error.message())]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::api_key,
        config::{Config, Engine},
        testing::{KEY, Mock, PICTURE, TestServer, Wan2gpMock, eventually},
    };

    const OTHER: &str = "other";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    /// model-a makes pictures and model-b videos.
    async fn server(mock: &Mock, edit: impl FnOnce(&mut Config)) -> TestServer {
        let url = mock.url();
        TestServer::start(|c| {
            for backend in &mut c.backends {
                backend.base_url.clone_from(&url);
                backend.api = vec![Api::Images];
            }
            c.backends[2].api = vec![Api::Videos];
            let mut other = c.api_keys[0].clone();
            other.id = OTHER.into();
            other.key_sha256 = api_key::hash(OTHER);
            c.api_keys.push(other);
            edit(c);
        })
        .await
    }

    async fn rpc(server: &TestServer, key: &str, method: &str, params: Value) -> Value {
        let request = server
            .http
            .post(server.url("/mcp"))
            .header("x-api-key", key)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        let answers = body.lines().filter_map(|line| {
            let data = line.strip_prefix("data:").unwrap_or(line);
            serde_json::from_str::<Value>(data).ok()
        });
        answers
            .into_iter()
            .find(|answer| answer["id"] == 1)
            .unwrap_or_else(|| panic!("no answer in {body}"))
    }

    async fn call(server: &TestServer, key: &str, tool: &str, arguments: Value) -> Value {
        let params = json!({"name": tool, "arguments": arguments});
        let answer = rpc(server, key, "tools/call", params).await;
        assert!(answer["result"].is_object(), "{answer}");
        answer["result"].clone()
    }

    /// The JSON in the last text of an answer.
    fn data(result: &Value) -> Value {
        assert_ne!(result["isError"], true, "{result}");
        let content = result["content"].as_array().unwrap();
        serde_json::from_str(content.last().unwrap()["text"].as_str().unwrap()).unwrap()
    }

    fn failure(result: &Value) -> &str {
        assert_eq!(result["isError"], true, "{result}");
        result["content"][0]["text"].as_str().unwrap()
    }

    async fn upload(server: &TestServer, key: &str) -> String {
        let upload = data(&call(server, key, "create_upload", json!({})).await);
        let url = upload["upload_url"].as_str().unwrap();
        let response = server.http.put(url).body(PNG).send().await.unwrap();
        assert_eq!(response.status(), 201);
        let id = upload["image_id"].as_str().unwrap();
        assert_eq!(response.text().await.unwrap().trim(), id);
        id.to_owned()
    }

    #[tokio::test]
    async fn introduces_itself_and_its_tools() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"},
        });
        let hello = rpc(&server, KEY, "initialize", params).await;
        assert_eq!(hello["result"]["serverInfo"]["name"], "llama-lb");
        let tools = rpc(&server, KEY, "tools/list", json!({})).await;
        let tools = tools["result"]["tools"].as_array().unwrap();
        let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort_unstable();
        let expected = [
            "cancel_video",
            "create_upload",
            "edit_image",
            "generate_image",
            "generate_video",
            "get_video",
            "list_media_models",
        ];
        assert_eq!(names, expected);

        let request = server.http.post(server.url("/mcp")).bearer_auth("wrong");
        assert_eq!(request.send().await.unwrap().status(), 401);
        assert_eq!(server.get("/mcp").await.status(), 405);
    }

    #[tokio::test]
    async fn lists_only_media_models_of_the_key() {
        let mock = Mock::start().await;
        let server = server(&mock, |c| {
            c.backends[1].api = vec![Api::OpenAi];
            c.api_keys[1].models = vec!["model-b".into()];
        })
        .await;
        let mine = data(&call(&server, KEY, "list_media_models", json!({})).await);
        assert_eq!(mine["models"][0]["name"], "model-a");
        assert_eq!(mine["models"][0]["makes"], json!(["images"]));
        assert_eq!(mine["models"][1]["makes"], json!(["videos"]));
        let other = data(&call(&server, OTHER, "list_media_models", json!({})).await);
        assert_eq!(other["models"].as_array().unwrap().len(), 1);
        let refused = call(&server, OTHER, "generate_image", json!({"prompt": "x"})).await;
        assert!(failure(&refused).contains("no model"), "{refused}");
    }

    #[tokio::test]
    async fn the_scope_of_the_server_is_enough_until_the_key_expires() {
        let mock = Mock::start().await;
        let server = server(&mock, |c| {
            c.api_keys[0].scopes = vec![Scope::Mcp];
            c.api_keys[0].expires_at = Some(now_ms() + 2000);
        })
        .await;
        let result = call(&server, KEY, "generate_image", json!({"prompt": "x"})).await;
        let link = data(&result)["url"].as_str().unwrap().to_owned();
        let open = async || server.http.get(&link).send().await.unwrap().status();
        assert_eq!(open().await, 200);
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert_eq!(open().await, 403);
    }

    #[tokio::test]
    async fn a_picture_is_shown_linked_and_can_be_edited() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        let arguments = json!({"prompt": "a lighthouse", "extra": {"seed": 7, "stream": true}});
        let result = call(&server, KEY, "generate_image", arguments).await;
        assert_eq!(result["content"][0]["type"], "image");
        assert_eq!(result["content"][0]["data"], PICTURE);
        assert_eq!(result["content"][0]["mimeType"], "image/jpeg");
        assert_eq!(
            mock.requests()[0].body,
            json!({
                "seed": 7, "prompt": "a lighthouse", "model": "model-a",
                "output_format": "jpeg",
            })
        );
        eventually(|| server.in_flight() == 0).await;

        let picture = data(&result);
        // Without an API key.
        let url = picture["url"].as_str().unwrap();
        let file = server.http.get(url).send().await.unwrap();
        assert_eq!(file.headers()["content-type"], "image/jpeg");
        assert_eq!(STANDARD.encode(file.bytes().await.unwrap()), PICTURE);
        let status = server
            .http
            .put(url)
            .body(PNG)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 403);
        let wrong = server.http.get(format!("{url}x")).send().await.unwrap();
        assert_eq!(wrong.status(), 403);

        let mask = upload(&server, KEY).await;
        let id = picture["image_id"].as_str().unwrap();
        let arguments = json!({"images": [id], "mask": mask, "prompt": "at night"});
        data(&call(&server, KEY, "edit_image", arguments.clone()).await);
        let seen = &mock.requests()[1];
        assert_eq!(seen.path, "/v1/images/edits");
        let parts = seen.body.as_array().unwrap();
        let part = |name: &str| parts.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(part("prompt")["data"], json!(b"at night"));
        assert_eq!(part("image")["type"], "image/jpeg");
        assert_eq!(part("mask")["data"], json!(PNG));
        assert_eq!(part("mask")["type"], "image/png");

        let foreign = call(&server, OTHER, "edit_image", arguments).await;
        assert!(failure(&foreign).contains("there is no picture"));
    }

    #[tokio::test]
    async fn pictures_come_from_a_video_model_only_without_another() {
        let mock = Mock::start().await;
        mock.capabilities(json!({"video_generation": true}));
        let arguments = json!({"prompt": "x", "extra": {"seed": 1}});
        for has_images in [true, false] {
            let server = server(&mock, |c| {
                // The video model comes first.
                c.models.swap(0, 1);
                c.backends[2].engine = Engine::Radiance;
                c.backends[0].enabled = has_images;
                c.backends[1].enabled = false;
            })
            .await;
            let snapshot = server.app.live.snapshot();
            for (backend, pool) in snapshot.backends() {
                crate::health::check(&server.app, backend, pool).await;
            }
            let models = data(&call(&server, KEY, "list_media_models", json!({})).await);
            assert_eq!(models["models"][0]["makes"], json!(["images", "videos"]));
            mock.status(400);
            call(&server, KEY, "generate_image", arguments.clone()).await;
            let path = mock.requests().pop().unwrap().path;
            let expected = if has_images {
                "/v1/images/generations"
            } else {
                "/v1/videos"
            };
            assert_eq!(path, expected);
            mock.status(200);
            if !has_images {
                let id = upload(&server, KEY).await;
                let edit = json!({"prompt": "x", "images": [id]});
                let refused = call(&server, KEY, "edit_image", edit).await;
                assert!(failure(&refused).contains("no model"), "{refused}");
            }
        }
    }

    #[tokio::test]
    async fn an_upload_works_once_and_only_for_pictures() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        let link = data(&call(&server, KEY, "create_upload", json!({})).await);
        let url = link["upload_url"].as_str().unwrap();
        let put = async |body: &'static [u8]| {
            let response = server.http.put(url).body(body).send().await.unwrap();
            response.status()
        };
        assert_eq!(put(b"<html>").await, 400);
        assert_eq!(put(PNG).await, 201);
        assert_eq!(put(PNG).await, 409);
        assert_eq!(server.http.get(url).send().await.unwrap().status(), 403);
    }

    #[tokio::test]
    async fn links_use_the_public_address() {
        let mock = Mock::start().await;
        let server = server(&mock, |c| {
            c.server.public_url = Some("https://ai.example/llm/".into());
        })
        .await;
        let link = data(&call(&server, KEY, "create_upload", json!({})).await);
        let url = link["upload_url"].as_str().unwrap();
        assert!(
            url.starts_with("https://ai.example/llm/mcp/files/"),
            "{url}"
        );
    }

    #[tokio::test]
    async fn a_video_is_started_awaited_and_cancelled() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        let frame = upload(&server, KEY).await;
        let arguments = json!({"prompt": "waves", "seconds": 5, "first_frame": frame});
        let started = data(&call(&server, KEY, "generate_video", arguments).await);
        let parts = mock.requests()[0].body.clone();
        let seconds = parts.as_array().unwrap().iter();
        let seconds = seconds.clone().find(|p| p["name"] == "seconds").unwrap();
        assert_eq!(seconds["data"], json!(b"5"));

        let id = started["id"].clone();
        let now = json!({"id": id, "wait_seconds": 0});
        let state = data(&call(&server, KEY, "get_video", now.clone()).await);
        assert_eq!(state["status"], "in_progress");
        assert_eq!(state["url"], Value::Null);
        let foreign = call(&server, OTHER, "get_video", now).await;
        assert!(failure(&foreign).contains("there is no video"));

        mock.videos("completed");
        let state = data(&call(&server, KEY, "get_video", json!({"id": id})).await);
        assert_eq!(state["status"], "completed");
        let file = server.http.get(state["url"].as_str().unwrap()).send();
        assert_eq!(file.await.unwrap().headers()["content-type"], "video/mp4");

        let second = json!({"prompt": "waves"});
        let second = data(&call(&server, KEY, "generate_video", second).await);
        let id = json!({"id": second["id"]});
        data(&call(&server, KEY, "cancel_video", id).await);
        eventually(|| server.in_flight() == 0).await;
        assert_eq!(mock.video_ids().len(), 1);
    }

    #[tokio::test]
    async fn errors_of_the_backend_reach_the_model() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        mock.status(400);
        for (tool, arguments) in [
            ("generate_image", json!({"prompt": "x"})),
            ("generate_video", json!({"prompt": "x"})),
        ] {
            let result = call(&server, KEY, tool, arguments).await;
            assert!(failure(&result).contains("mock error"), "{result}");
        }
        let many = json!({"prompt": "x", "n": 5});
        let result = call(&server, KEY, "generate_image", many).await;
        assert!(failure(&result).contains("between 1 and 4"));
    }

    #[tokio::test]
    async fn a_client_that_leaves_gives_back_the_slot() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        mock.hold(true);
        let arguments = json!({"prompt": "x"});
        tokio::select! {
            _ = call(&server, KEY, "generate_image", arguments) => panic!("the mock was held"),
            () = eventually(|| mock.requests().len() == 1) => {}
        }
        assert_eq!(server.in_flight(), 1);
        eventually(|| server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn the_tools_work_with_wangp() {
        let wan = Wan2gpMock::start().await;
        wan.automatic(true);
        let mock = Mock::start().await;
        let server = server(&mock, |c| {
            c.backends[0].base_url = wan.url();
            c.backends[0].engine = Engine::Wan2gp;
            c.backends[0].api = vec![Api::Images, Api::Videos];
            c.backends[1].enabled = false;
            c.backends[2].enabled = false;
        })
        .await;
        let id = upload(&server, KEY).await;
        let arguments = json!({"prompt": "x", "images": [id], "extra": {"seed": 7}});
        let result = call(&server, KEY, "edit_image", arguments).await;
        assert!(data(&result)["url"].is_string(), "{result}");
        let arguments = json!({"prompt": "x", "images": [id], "mask": id});
        let refused = call(&server, KEY, "edit_image", arguments).await;
        assert!(failure(&refused).contains("no masks"), "{refused}");

        let arguments = json!({"prompt": "waves", "seconds": 5, "first_frame": id});
        let video = data(&call(&server, KEY, "generate_video", arguments).await);
        let job = wan.jobs().pop().unwrap();
        assert_eq!(video["id"], job.id);
        assert_eq!(job.body["settings"]["video_length"], "5s");
        assert_eq!(wan.input(&job, "image_start", 0), PNG);
        let done = data(&call(&server, KEY, "get_video", json!({"id": job.id})).await);
        assert_eq!(done["status"], "completed");
        let file = server.http.get(done["url"].as_str().unwrap());
        let file = file.send().await.unwrap().text().await.unwrap();
        assert_eq!(file, "0?");
    }
}
