//! Pictures that tools have made or clients have uploaded, and links to them.
//!
//! A model can neither type out a picture nor send an API key with a link, so a link contains
//! everything it is good for, encrypted and with an end.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::{
    config::{Api, Scope, Secret},
    crypto::Keys,
    db::now_ms,
    error::ApiError,
    proxy::{media, videos},
    state::{App, Caller},
};

const LIFETIME_MS: i64 = 60 * 60 * 1000;
/// Of all pictures together. The oldest go first.
const MAX_BYTES: usize = 256 << 20;
/// Encrypted with this name, a link cannot be taken for another secret.
const PURPOSE: &str = "media link";

#[derive(Debug, Clone)]
pub struct Picture {
    pub content_type: &'static str,
    pub data: Bytes,
}

#[derive(Debug)]
struct Entry {
    id: String,
    api_key_id: String,
    expires: i64,
    picture: Picture,
}

/// Pictures in memory, oldest first.
#[derive(Debug, Default)]
pub struct Pictures(Mutex<Vec<Entry>>);

impl Pictures {
    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns false when the id is taken.
    pub fn add(&self, id: &str, api_key_id: &str, picture: Picture, now: i64) -> bool {
        let mut entries = self.lock();
        entries.retain(|entry| entry.expires > now);
        if entries.iter().any(|entry| entry.id == id) {
            return false;
        }
        entries.push(Entry {
            id: id.to_owned(),
            api_key_id: api_key_id.to_owned(),
            expires: now + LIFETIME_MS,
            picture,
        });
        let mut total: usize = entries.iter().map(|e| e.picture.data.len()).sum();
        let mut surplus = 0;
        while total > MAX_BYTES {
            total -= entries[surplus].picture.data.len();
            surplus += 1;
        }
        entries.drain(..surplus);
        drop(entries);
        true
    }

    /// Adds a picture, in place of one of the same API key and id.
    pub fn replace(&self, id: &str, api_key_id: &str, picture: Picture, now: i64) {
        self.lock()
            .retain(|entry| entry.id != id || entry.api_key_id != api_key_id);
        self.add(id, api_key_id, picture, now);
    }

    /// A picture of an API key.
    pub fn get(&self, id: &str, api_key_id: &str, now: i64) -> Option<Picture> {
        self.lock()
            .iter()
            .find(|entry| entry.id == id && entry.api_key_id == api_key_id && entry.expires > now)
            .map(|entry| entry.picture.clone())
    }
}

pub fn new_id() -> String {
    format!("img_{:032x}", rand::random::<u128>())
}

/// What a file is, as far as models take it.
pub fn content_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    Picture,
    Upload,
    Video,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Link {
    purpose: Purpose,
    id: String,
    api_key_id: String,
    expires: i64,
}

/// The last part of a link's address.
pub fn token(
    keys: &Keys,
    purpose: Purpose,
    id: &str,
    api_key_id: &str,
    now: i64,
) -> Result<String> {
    let link = Link {
        purpose,
        id: id.to_owned(),
        api_key_id: api_key_id.to_owned(),
        expires: now + LIFETIME_MS,
    };
    let sealed = keys.encrypt(PURPOSE, &Secret::new(serde_json::to_string(&link)?))?;
    Ok(URL_SAFE_NO_PAD.encode(sealed))
}

fn open(keys: &Keys, token: &str, now: i64) -> Option<Link> {
    let sealed = URL_SAFE_NO_PAD.decode(token).ok()?;
    let link = keys.decrypt(PURPOSE, &sealed).ok()?;
    let link: Link = serde_json::from_str(link.expose()).ok()?;
    (link.expires > now).then_some(link)
}

/// The link and the API key it was made for, which may have been disabled or have expired since.
fn check(app: &App, token: &str) -> Result<(Link, Caller), ApiError> {
    let refused = || ApiError::Forbidden("this link is not valid or has expired".to_owned());
    let now = now_ms();
    let link = open(&app.live.keys, token, now).ok_or_else(refused)?;
    let snapshot = app.live.snapshot();
    let mut keys = snapshot.config().api_keys.iter();
    let key = keys
        .find(|key| key.id == link.api_key_id)
        .filter(|key| key.is_valid(now) && key.has_scope(&[Scope::Mcp]))
        .cloned()
        .ok_or_else(refused)?;
    Ok((link, Caller { snapshot, key }))
}

pub async fn download(State(app): State<Arc<App>>, Path(token): Path<String>) -> Response {
    let result = async {
        let (link, _) = check(&app, &token)?;
        match link.purpose {
            Purpose::Picture => {
                let picture = app.pictures.get(&link.id, &link.api_key_id, now_ms());
                let picture = picture.ok_or_else(|| {
                    ApiError::Forbidden("this picture is not kept any more".to_owned())
                })?;
                let headers = [
                    (header::CONTENT_TYPE, picture.content_type),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::CACHE_CONTROL, "private"),
                ];
                Ok((headers, picture.data).into_response())
            }
            Purpose::Video => {
                let job = videos::job_of(&app, &link.api_key_id, &link.id).await?;
                videos::download(&app, &job, None).await
            }
            Purpose::Upload => Err(ApiError::Forbidden(
                "this link is for sending a file with PUT".to_owned(),
            )),
        }
    };
    result
        .await
        .unwrap_or_else(|error| error.response(Api::Images))
}

pub async fn upload(
    State(app): State<Arc<App>>,
    Path(token): Path<String>,
    body: Body,
) -> Response {
    let result = async {
        let (link, caller) = check(&app, &token)?;
        if link.purpose != Purpose::Upload {
            return Err(ApiError::Forbidden(
                "this link is not for uploads".to_owned(),
            ));
        }
        let data = media::read_bytes(&caller, body).await?;
        let content_type = content_type(&data).ok_or_else(|| {
            ApiError::BadRequest("the file must be a PNG, JPEG or WebP picture".to_owned())
        })?;
        let picture = Picture { content_type, data };
        if !app
            .pictures
            .add(&link.id, &link.api_key_id, picture, now_ms())
        {
            return Err(ApiError::ResponseConflict(
                "this link was already used".to_owned(),
            ));
        }
        Ok((StatusCode::CREATED, format!("{}\n", link.id)).into_response())
    };
    result
        .await
        .unwrap_or_else(|error| error.response(Api::Images))
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD;

    use super::*;

    fn picture(size: usize) -> Picture {
        Picture {
            content_type: "image/png",
            data: Bytes::from(vec![0; size]),
        }
    }

    #[test]
    fn pictures_expire_and_make_room() {
        let pictures = Pictures::default();
        assert!(pictures.add("a", "k", picture(1), 0));
        assert!(!pictures.add("a", "k", picture(1), 0));
        assert!(pictures.get("a", "k", 0).is_some());
        assert!(pictures.get("a", "other", 0).is_none());
        assert!(pictures.get("a", "k", LIFETIME_MS).is_none());

        assert!(pictures.add("b", "k", picture(MAX_BYTES - 1), 1));
        assert!(pictures.get("a", "k", 1).is_some());
        assert!(pictures.add("c", "k", picture(1), 2));
        assert!(pictures.get("a", "k", 2).is_none());
        assert!(pictures.get("b", "k", 2).is_some());
    }

    #[test]
    fn links_end_and_cannot_be_changed() {
        let keys = |byte| Keys::derive(&Secret::new(STANDARD.encode([byte; 32]))).unwrap();
        let mine = keys(1);
        let token = token(&mine, Purpose::Video, "v", "k", 0).unwrap();
        let link = open(&mine, &token, LIFETIME_MS - 1).unwrap();
        assert_eq!((link.purpose, link.id.as_str()), (Purpose::Video, "v"));
        assert_eq!(open(&mine, &token, LIFETIME_MS), None);
        assert_eq!(open(&keys(2), &token, 0), None);
        let changed = if token.ends_with('A') { "Q" } else { "A" };
        let changed = format!("{}{changed}", &token[..token.len() - 1]);
        assert_eq!(open(&mine, &changed, 0), None);
        // Another secret of llama-lb is no link.
        let other = mine.encrypt("backend/a1", &Secret::new("{}")).unwrap();
        assert_eq!(open(&mine, &URL_SAFE_NO_PAD.encode(other), 0), None);
    }
}
