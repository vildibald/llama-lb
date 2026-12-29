//! Making pictures and videos from the inside, for tools of models.

use axum::{
    body::{Bytes, to_bytes},
    http::HeaderMap,
    response::Response,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value};

use super::{
    forward::model_named,
    mcp,
    media::{self, MediaBody, Part},
    responses_chat::{Drawn, Order},
};
use crate::{
    config::{Api, Backend, Modality, Model, Scope},
    error::ApiError,
    router::Claim,
    state::{App, Caller},
};

/// Pictures in an answer are base64.
const MAX_ANSWER: usize = 512 << 20;

/// The media models a caller may use, with what they make.
pub fn models(caller: &Caller) -> impl Iterator<Item = (&Model, Vec<Api>)> {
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
pub fn choose(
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

pub fn common(body: &mut Map<String, Value>, model: String, size: Option<String>) {
    body.insert("model".to_owned(), model.into());
    if let Some(size) = size {
        body.insert("size".to_owned(), size.into());
    }
    // A tool has one answer.
    body.shift_remove("stream");
}

/// The content type of a format.
pub fn output_format(name: Option<&str>) -> Result<&'static str, ApiError> {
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
pub async fn read(response: Response) -> Result<Value, ApiError> {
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

/// A form with text fields and files.
pub fn form(fields: Map<String, Value>, files: Vec<Part>) -> MediaBody {
    let text = |(name, value): (String, Value)| match value {
        Value::String(text) => Part::text(name, text),
        other => Part::text(name, other.to_string()),
    };
    MediaBody::Form(fields.into_iter().map(text).chain(files).collect())
}

/// Whether a caller may let a text model make pictures with the named image model, or else why not.
pub fn may_draw(caller: &Caller, model: Option<&str>) -> Result<(), String> {
    if !caller.key.has_scope(&[Scope::Images]) {
        return Err("`image_generation` needs an API key with the scope `images`".to_owned());
    }
    if let Some(name) = model {
        let found = model_named(caller, Some(name));
        return found.map(|_| ()).map_err(|error| error.message());
    }
    let able = |capability| choose(caller, None, Api::Images, capability);
    // A model that only edits is of use too.
    let found = able("image_generation").or_else(|_| able("image_edit"));
    found.map(|_| ()).map_err(|error| error.message())
}

/// Makes or edits the picture that a text model has asked for.
pub async fn draw(app: &App, caller: &Caller, order: Order) -> Result<Drawn, String> {
    if Claim::from(&caller.key).limit() == Some(1) {
        return Err(
            "the API key may only use one slot, which the text model already takes".to_owned(),
        );
    }
    request(app, caller, order)
        .await
        .map_err(|error| error.message())
}

async fn request(app: &App, caller: &Caller, order: Order) -> Result<Drawn, ApiError> {
    let is_edit = !order.pictures.is_empty();
    let (path, capability) = if is_edit {
        ("/v1/images/edits", "image_edit")
    } else {
        ("/v1/images/generations", "image_generation")
    };
    let model = choose(caller, order.model, Api::Images, capability)?;
    let mut fields = order.fields;
    fields.insert("prompt".to_owned(), order.prompt.into());
    fields.insert("n".to_owned(), 1.into());
    common(&mut fields, model, None);
    let body = if is_edit {
        let field = if order.pictures.len() == 1 {
            "image"
        } else {
            "image[]"
        };
        let pictures = order.pictures.into_iter().map(|picture| (field, picture));
        let named = pictures.chain(order.mask.map(|mask| ("mask", mask)));
        let files = named.map(|(field, data)| file(field, data));
        form(fields, files.collect::<Result<_, _>>()?)
    } else {
        MediaBody::Json(fields)
    };
    let endpoint = media::image_endpoint(path, true);
    let response = media::send(app, caller, endpoint, &HeaderMap::new(), body).await?;
    let mut answer = read(response).await?;
    let Value::String(data) = answer["data"][0]["b64_json"].take() else {
        return Err(ApiError::Unavailable(
            "the backend sent no picture".to_owned(),
        ));
    };
    // The first bytes tell the format.
    let start = data.get(..16).and_then(|start| STANDARD.decode(start).ok());
    let format = start.and_then(|start| mcp::content_type(&start));
    Ok(Drawn {
        data,
        format: format.map(|format| format.trim_start_matches("image/")),
    })
}

fn file(field: &str, data: Bytes) -> Result<Part, ApiError> {
    let content_type = mcp::content_type(&data).ok_or_else(|| {
        ApiError::BadRequest("only PNG, JPEG and WebP pictures can be edited".to_owned())
    })?;
    let extension = content_type.trim_start_matches("image/");
    Ok(Part::file(
        field.to_owned(),
        format!("{field}.{extension}").replace("[]", ""),
        content_type.to_owned(),
        data,
    ))
}
