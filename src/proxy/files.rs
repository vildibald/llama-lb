//! `/v1/files`: files that clients upload to use them in Responses.

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{forward::new_id, internal, list_json, media::MediaBody};
use crate::{
    config::{Api, Scope},
    db::{File, FilePage, Quota, now_ms},
    error::ApiError,
    files::sha256,
    state::{App, Caller},
};

const MIB: usize = 1 << 20;
/// For the other fields of a form.
pub(super) const FORM_BYTES: usize = MIB;
const MAX_NAME: usize = 255;
const PURPOSES: [&str; 6] = [
    "assistants",
    "batch",
    "fine-tune",
    "vision",
    "user_data",
    "evals",
];
/// Clients ask for a certain page size only if they want less than everything.
const MAX_PAGE: u32 = 10_000;

/// The caller, if they may work with files.
pub(super) fn caller(app: &Arc<App>, headers: &HeaderMap) -> Result<Caller, ApiError> {
    let caller = app.authenticate(headers, &[Scope::Responses])?;
    check_permission(&caller)?;
    Ok(caller)
}

pub(super) fn check_permission(caller: &Caller) -> Result<(), ApiError> {
    if caller.key.may_use_files() {
        return Ok(());
    }
    Err(ApiError::Forbidden(
        "this API key may not use uploaded files".to_owned(),
    ))
}

pub(super) fn respond(result: Result<impl IntoResponse, ApiError>) -> Response {
    match result {
        Ok(response) => response.into_response(),
        Err(error) => error.response(Api::Responses),
    }
}

fn file_json(file: &File) -> Value {
    json!({
        "id": file.id,
        "object": "file",
        "bytes": file.bytes,
        "created_at": file.created_at / 1000,
        "expires_at": file.expires_at.map(|time| time / 1000),
        "filename": file.name,
        "purpose": file.purpose,
        "status": "processed",
        "status_details": null,
    })
}

pub async fn upload(app: State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    respond(save(&app, &headers, body).await)
}

async fn save(app: &Arc<App>, headers: &HeaderMap, body: Body) -> Result<Json<Value>, ApiError> {
    let caller = caller(app, headers)?;
    let limits = &caller.snapshot.config().files;
    let max_bytes = limits.max_file_mb as usize * MIB;
    let form = MediaBody::read_up_to(max_bytes + FORM_BYTES, headers, body).await?;
    let (name, data) = form.file("file").ok_or_else(|| {
        ApiError::BadRequest("the body must be a form with the file in \"file\"".to_owned())
    })?;
    if data.len() > max_bytes {
        return Err(ApiError::BodyTooLarge);
    }
    let purpose = form.text("purpose").unwrap_or_default();
    if !PURPOSES.contains(&purpose) {
        return Err(ApiError::BadRequest(format!(
            "\"purpose\" must be one of {}",
            PURPOSES.join(", ")
        )));
    }
    let created_at = now_ms();
    let file = File {
        id: new_id("file-"),
        api_key_id: caller.key.id.clone(),
        name: clean_name(name),
        purpose: purpose.to_owned(),
        bytes: i64::try_from(data.len()).unwrap_or(i64::MAX),
        sha256: sha256(data),
        created_at,
        expires_at: lifetime(&form)?.map(|secs| created_at + secs * 1000),
    };
    let is_saved = app.db.add_file(&file, data, &quotas(&caller)).await;
    if !is_saved.map_err(|error| internal(&error))? {
        return Err(ApiError::BadRequest(
            "there is not enough space left for this file; delete others first".to_owned(),
        ));
    }
    Ok(Json(file_json(&file)))
}

/// What the files of the caller may take.
pub(super) fn quotas(caller: &Caller) -> Vec<Quota<'_>> {
    let storage = caller.key.storage(&caller.snapshot.config().files);
    let bytes = |mb: u32| i64::from(mb) << 20;
    let key = storage.key;
    let key = key.map(|limit| Quota::Key(&caller.key.id, bytes(limit)));
    let user = storage.user;
    let user = user.map(|(id, limit)| Quota::User(id, bytes(limit)));
    [key, user].into_iter().flatten().collect()
}

/// The seconds after which the client wants a file to be deleted.
fn lifetime(form: &MediaBody) -> Result<Option<i64>, ApiError> {
    let anchor = form.text("expires_after[anchor]");
    let seconds = form.text("expires_after[seconds]");
    if anchor.is_none() && seconds.is_none() {
        return Ok(None);
    }
    if anchor != Some("created_at") {
        return Err(ApiError::BadRequest(
            "\"expires_after[anchor]\" must be \"created_at\"".to_owned(),
        ));
    }
    let seconds = seconds.and_then(|seconds| seconds.parse().ok());
    seconds
        .filter(|seconds| (3600..=2_592_000).contains(seconds))
        .map(Some)
        .ok_or_else(|| {
            ApiError::BadRequest(
                "\"expires_after[seconds]\" must be an integer from 3600 to 2592000".to_owned(),
            )
        })
}

/// The last part of a path, without anything that could confuse a model or a terminal.
pub(super) fn clean_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let end = name.floor_char_boundary(MAX_NAME);
    match name[..end].trim() {
        "" => "file".to_owned(),
        name => name.to_owned(),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    after: Option<String>,
    limit: Option<String>,
    order: Option<String>,
    purpose: Option<String>,
}

pub async fn list(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    respond(page(&app, &headers, &query).await)
}

async fn page(
    app: &Arc<App>,
    headers: &HeaderMap,
    query: &ListQuery,
) -> Result<Json<Value>, ApiError> {
    let caller = caller(app, headers)?;
    let key = &caller.key.id;
    let limit = query.limit.as_deref().map_or(Ok(MAX_PAGE), str::parse);
    let limit = limit
        .ok()
        .filter(|limit| (1..=MAX_PAGE).contains(limit))
        .ok_or_else(|| {
            ApiError::BadRequest(format!("\"limit\" must be an integer from 1 to {MAX_PAGE}"))
        })?;
    let oldest_first = match query.order.as_deref() {
        None | Some("desc") => false,
        Some("asc") => true,
        Some(_) => {
            return Err(ApiError::BadRequest(
                "\"order\" must be \"asc\" or \"desc\"".to_owned(),
            ));
        }
    };
    if let Some(after) = &query.after
        && find(app, &caller, after).await?.is_none()
    {
        return Err(ApiError::BadRequest(
            "the pagination cursor was not found".to_owned(),
        ));
    }
    let page = FilePage {
        after: query.after.as_deref(),
        // One more than asked for tells whether there are more.
        limit: limit + 1,
        oldest_first,
        purpose: query.purpose.as_deref(),
    };
    let files = app.db.files(key, page).await;
    let mut files = files.map_err(|error| internal(&error))?;
    let limit = limit as usize;
    let has_more = files.len() > limit;
    files.truncate(limit);
    let ids: Vec<_> = files.iter().map(|file| file.id.clone()).collect();
    let data: Vec<_> = files.iter().map(file_json).collect();
    Ok(Json(list_json(&data, &ids, has_more)))
}

pub(super) async fn find(app: &App, caller: &Caller, id: &str) -> Result<Option<File>, ApiError> {
    let file = app.db.file(&caller.key.id, id).await;
    file.map_err(|error| internal(&error))
}

pub(super) async fn content(app: &App, file: &File) -> Result<Option<Vec<u8>>, ApiError> {
    let data = app.db.file_content(file).await;
    data.map_err(|error| internal(&error))
}

pub async fn get(app: State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let get = async {
        let caller = caller(&app, &headers)?;
        let file = find(&app, &caller, &id).await?;
        let file = file.ok_or(ApiError::FileNotFound(id))?;
        Ok(Json(file_json(&file)))
    };
    respond(get.await)
}

pub async fn delete(app: State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let delete = async {
        let caller = caller(&app, &headers)?;
        let was_there = app.db.delete_file(&caller.key.id, &id).await;
        if !was_there.map_err(|error| internal(&error))? {
            return Err(ApiError::FileNotFound(id));
        }
        Ok(Json(json!({"id": id, "object": "file", "deleted": true})))
    };
    respond(delete.await)
}

pub async fn download(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let download = async {
        let caller = caller(&app, &headers)?;
        let gone = || ApiError::FileNotFound(id.clone());
        let file = find(&app, &caller, &id).await?.ok_or_else(gone)?;
        let data = content(&app, &file).await?.ok_or_else(gone)?;
        Ok((download_headers(&file.name), data))
    };
    respond(download.await)
}

/// Never as what it is: the admin UI has the same origin, so a page could work with it there.
pub(super) fn download_headers(name: &str) -> [(HeaderName, HeaderValue); 4] {
    [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        ),
        (header::CONTENT_DISPOSITION, attachment(name)),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("private")),
    ]
}

fn attachment(name: &str) -> HeaderValue {
    use std::fmt::Write;

    let mut value = "attachment; filename*=UTF-8''".to_owned();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            value.push(byte.into());
        } else {
            let _ = write!(value, "%{byte:02X}");
        }
    }
    HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned_and_encoded() {
        for (name, clean) in [
            ("a b.pdf", "a b.pdf"),
            ("C:\\x\\Zmluva č. 1.docx", "Zmluva č. 1.docx"),
            ("../../etc/passwd", "passwd"),
            ("a\r\nb\u{1b}[31m.txt", "ab[31m.txt"),
            ("dir/", "file"),
            ("", "file"),
        ] {
            assert_eq!(clean_name(name), clean);
        }
        assert_eq!(clean_name(&"č".repeat(200)).len(), 254);
        let value = attachment("č \"1\".pdf");
        assert_eq!(value, "attachment; filename*=UTF-8''%C4%8D%20%221%22.pdf");
    }
}
