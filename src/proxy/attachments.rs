//! Files in the messages of Responses. Engines only know text and pictures, so files become that.
//! The stored history keeps the files as the client has sent them.

use std::collections::{HashMap, hash_map::Entry};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use super::{
    containers::{self, Attached},
    files,
    forward::Endpoint,
    responses_chat,
};
use crate::{
    config::Api,
    error::ApiError,
    files::{Error, Key, picture_type, sha256},
    state::{App, Caller},
};

/// What the files of one request may add to it, in bytes.
const MAX_ADDED: usize = 128 << 20;
/// How much of the text of a file a model gets if its code can read the whole file, in bytes.
const MAX_SHOWN: usize = 100_000;

/// What a request can do with files.
#[derive(Clone, Copy)]
struct Reader<'a> {
    /// Those that code can read.
    attached: &'a Attached,
    /// Whether files without a text are of use.
    takes_all: bool,
}

/// The parts of messages and of the results of functions.
fn parts_mut(body: &mut Map<String, Value>) -> Vec<&mut Value> {
    let items = body.get_mut("input").and_then(Value::as_array_mut);
    let mut found = Vec::new();
    for item in items.into_iter().flatten().filter_map(Value::as_object_mut) {
        for (name, value) in item.iter_mut() {
            if !matches!(&name[..], "content" | "output") {
                continue;
            }
            // A screenshot is there alone.
            if value.is_object() {
                found.push(value);
            } else if let Value::Array(parts) = value {
                found.extend(parts);
            }
        }
    }
    found
}

/// What a part names an uploaded file for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Use {
    Text,
    Picture,
    Screenshot,
}

/// The id of the uploaded file in a part, and what it is for.
fn uploaded(part: &Value) -> Option<(Use, &str)> {
    let purpose = match part["type"].as_str()? {
        "input_file" => Use::Text,
        "input_image" => Use::Picture,
        "computer_screenshot" => Use::Screenshot,
        _ => return None,
    };
    Some((purpose, part["file_id"].as_str()?))
}

/// Refuses new messages with files that are not there or cannot be read, before anything is stored or
/// started. The texts are kept until [`resolve`] needs them.
pub async fn check(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    body: &mut Map<String, Value>,
) -> Result<(), ApiError> {
    if endpoint.api != Api::Responses {
        return Ok(());
    }
    let reader = Reader {
        attached: &Attached::default(),
        takes_all: containers::is_usable(caller, body),
    };
    for part in parts_mut(body) {
        if let Some((purpose, id)) = uploaded(part) {
            files::check_permission(caller)?;
            if load(app, caller, reader, purpose, id).await?.is_none() {
                return Err(ApiError::BadRequest(format!("there is no file {id:?}")));
            }
        }
    }
    Ok(())
}

/// The request with something else in the place of files, which looks the same to a [`Plan`].
///
/// [`Plan`]: crate::router::Plan
pub fn stand_ins(body: &Map<String, Value>) -> Map<String, Value> {
    let mut body = body.clone();
    for part in parts_mut(&mut body) {
        if let Some((purpose, id)) = uploaded(part) {
            *part = match purpose {
                Use::Picture => json!({"type": "input_image", "image_url": BLACK}),
                _ => gone(purpose, id),
            };
        } else if part["type"] == "input_file" && part["file_data"].is_string() {
            *part = input_text("");
        }
    }
    body
}

fn gone(purpose: Use, id: &str) -> Value {
    match purpose {
        // Nothing else can be there.
        Use::Screenshot => json!({"type": "computer_screenshot", "image_url": BLACK}),
        _ => input_text(&format!("\n\n[The file {id} is no longer available.]\n\n")),
    }
}

/// Puts the contents of uploaded files into a request. If one is gone, the model is told: a
/// conversation has to go on after a file in it was deleted. Returns the files that code can read.
pub async fn resolve(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    body: &mut Map<String, Value>,
) -> Result<Attached, ApiError> {
    if endpoint.api != Api::Responses {
        return Ok(Attached::default());
    }
    let attached = attached(app, caller, body).await?;
    // New ones were checked, and the others may be from the time when code could read them.
    let reader = Reader {
        attached: &attached,
        takes_all: true,
    };
    let mut known = HashMap::new();
    let mut added = 0;
    for part in parts_mut(body) {
        let Some((purpose, id)) = uploaded(part) else {
            continue;
        };
        let content = match known.entry((purpose, id.to_owned())) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let content = load(app, caller, reader, purpose, id).await?;
                entry.insert(content.unwrap_or_else(|| gone(purpose, id)))
            }
        };
        add(&mut added, content)?;
        let mut content = content.clone();
        // Only pictures have it.
        if content["type"] != "input_text" && !part["detail"].is_null() {
            content["detail"] = part["detail"].take();
        }
        *part = content;
    }
    Ok(attached)
}

fn add(added: &mut usize, content: &Value) -> Result<(), ApiError> {
    let text = content["text"]
        .as_str()
        .or_else(|| content["image_url"].as_str());
    *added += text.map_or(0, str::len);
    if *added > MAX_ADDED {
        return Err(ApiError::BadRequest(
            "the files of the request are too large together".to_owned(),
        ));
    }
    Ok(())
}

/// The part that takes the place of an uploaded file, if it is still there.
async fn load(
    app: &App,
    caller: &Caller,
    reader: Reader<'_>,
    purpose: Use,
    id: &str,
) -> Result<Option<Value>, ApiError> {
    if !caller.key.may_use_files() {
        return Ok(None);
    }
    let Some(file) = files::find(app, caller, id).await? else {
        return Ok(None);
    };
    if purpose == Use::Text {
        let key = Key::new(&file.name, file.sha256.clone());
        if let Some(text) = app.files.kept(&key) {
            let path = reader.attached.path_of(&file.name, &file.sha256);
            return Ok(Some(told(&file.name, path.as_deref(), &text)));
        }
    }
    let Some(data) = files::content(app, &file).await? else {
        return Ok(None);
    };
    if purpose == Use::Text {
        return text_of(app, reader, &file.name, data).await.map(Some);
    }
    let content_type = picture_type(&data).ok_or_else(|| {
        ApiError::BadRequest(format!(
            "the file {:?} is no PNG, JPEG, WebP or GIF picture",
            file.name
        ))
    })?;
    let url = format!("data:{content_type};base64,{}", STANDARD.encode(data));
    let kind = if purpose == Use::Picture {
        "input_image"
    } else {
        "computer_screenshot"
    };
    Ok(Some(json!({"type": kind, "image_url": url})))
}

/// A black picture of 64 by 64 pixels.
const BLACK: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAEAAAABAAQAAAACCEkxzAAAAD0lEQVR42mNgGAWjgHwAAAJAAAHgTR1EAAAAAElFTkSuQmCC";

fn input_text(text: &str) -> Value {
    json!({"type": "input_text", "text": text})
}

/// Many chat templates join the parts of a message without anything between them, so the text has
/// to stand apart by itself.
fn told(name: &str, path: Option<&str>, text: &str) -> Value {
    let Some(path) = path else {
        return input_text(&format!("\n\n[File: {name}]\n{text}\n[End of file]\n\n"));
    };
    let text = responses_chat::shortened(text, MAX_SHOWN);
    input_text(&format!(
        "\n\n[File: {name}, for Python: {path}]\n{text}\n[End of file]\n\n"
    ))
}

async fn text_of(
    app: &App,
    reader: Reader<'_>,
    name: &str,
    data: Vec<u8>,
) -> Result<Value, ApiError> {
    let path = reader.attached.path_of(name, &sha256(&data));
    match app.files.read(name, data.into()).await {
        Ok(text) => Ok(told(name, path.as_deref(), &text)),
        Err(Error::Unreadable(why)) if reader.takes_all => {
            let why = format!("(This file cannot be shown as text: {why})");
            Ok(told(name, path.as_deref(), &why))
        }
        Err(Error::Unreadable(why)) => Err(ApiError::BadRequest(format!(
            "the file {name:?} cannot be read: {why}"
        ))),
        Err(Error::Failed(why)) => {
            tracing::error!("{why}");
            Err(ApiError::Unavailable(format!(
                "the file {name:?} could not be read"
            )))
        }
    }
}

/// The files in a request that its code can read, before they become text. What is wrong with others
/// comes out later.
async fn attached(
    app: &App,
    caller: &Caller,
    body: &Map<String, Value>,
) -> Result<Attached, ApiError> {
    if !containers::is_usable(caller, body) {
        return Ok(Attached::default());
    }
    let mut attached = Attached::new(app, caller, body).await?;
    for part in parts(body).filter(|part| part["type"] == "input_file") {
        if let Some(id) = part["file_id"].as_str() {
            if caller.key.may_use_files()
                && let Some(file) = files::find(app, caller, id).await?
            {
                attached.add_uploaded(file);
            }
        } else if let Some(data) = part["file_data"].as_str().and_then(responses_chat::decoded) {
            let name = files::clean_name(part["filename"].as_str().unwrap_or_default());
            attached.add_inline(&name, data);
        }
    }
    Ok(attached)
}

/// The same as [`parts_mut`], but without screenshots.
fn parts(body: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    let items = body.get("input").and_then(Value::as_array);
    let parts = items
        .into_iter()
        .flatten()
        .flat_map(|item| [&item["content"], &item["output"]]);
    parts.filter_map(Value::as_array).flatten()
}

fn has_data(body: &Map<String, Value>) -> bool {
    parts(body).any(|part| part["type"] == "input_file" && part["file_data"].is_string())
}

/// The request with the text of the files that the client has put into it, or nothing if there are
/// none. This is for engines without a Responses API of their own.
pub async fn with_text(
    app: &App,
    body: &Map<String, Value>,
    attached: &Attached,
) -> Result<Option<Map<String, Value>>, ApiError> {
    if !has_data(body) {
        return Ok(None);
    }
    let reader = Reader {
        attached,
        takes_all: responses_chat::needs_code(body),
    };
    let mut body = body.clone();
    let mut added = 0;
    for part in parts_mut(&mut body) {
        if part["type"] != "input_file" {
            continue;
        }
        let Some(data) = part["file_data"].as_str() else {
            continue;
        };
        let name = files::clean_name(part["filename"].as_str().unwrap_or_default());
        let data = responses_chat::decoded(data).ok_or_else(|| {
            ApiError::BadRequest(format!("the \"file_data\" of {name:?} is not valid base64"))
        })?;
        *part = text_of(app, reader, &name, data.into()).await?;
        add(&mut added, part)?;
    }
    Ok(Some(body))
}
