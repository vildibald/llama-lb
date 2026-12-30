//! Prepares files in vector stores for searches. What is to be done is in the database, so it goes
//! on after a restart.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use tokio::{sync::Notify, time::timeout};

use super::split::split;
use crate::{
    db::{ChunkToEmbed, Indexed, Unindexed},
    files,
    proxy::{
        embed::{self, Error, embed},
        files::quotas,
    },
    state::{App, Caller},
};

/// When to look again for work that nobody has announced, and for what has failed.
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 60_000 });
/// How long to wait for a slot of the embedding model. Then others are looked after first.
const WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// How many chunks the embedding model gets at once.
const AT_ONCE: u32 = 32;
/// How often a chunk that is too long for the embedding model is cut in half.
const HALVES: usize = 2;

/// Wakes the indexer when there is something to do.
#[derive(Debug, Default)]
pub struct Indexer {
    files: Notify,
    chunks: Notify,
}

impl Indexer {
    pub fn wake(&self) {
        self.files.notify_one();
    }
}

/// Works until it is dropped. Making vectors can take long, so new files do not wait for it.
pub async fn run(app: Arc<App>) {
    let index = async {
        loop {
            if let Err(error) = index_all(&app).await {
                tracing::error!("{error:#}");
            }
            let _ = timeout(AGAIN, app.indexer.files.notified()).await;
        }
    };
    let embed = async {
        loop {
            if let Err(error) = embed_all(&app).await {
                tracing::error!("{error:#}");
            }
            let _ = timeout(AGAIN, app.indexer.chunks.notified()).await;
        }
    };
    tokio::join!(index, embed);
}

/// The API key as if it made a request now, if it is still there.
fn caller(app: &App, api_key_id: &str) -> Option<Caller> {
    let snapshot = app.live.snapshot();
    let mut keys = snapshot.config().api_keys.iter();
    let key = keys.find(|key| key.id == api_key_id)?.clone();
    Some(Caller { snapshot, key })
}

async fn index_all(app: &Arc<App>) -> Result<()> {
    let mut last = 0;
    while let Some(file) = app.db.next_unindexed(last).await? {
        last = file.id;
        // A key that is only missing in the YAML file for now may come back.
        if let Some(caller) = caller(app, &file.api_key_id) {
            index(app, &caller, &file).await?;
        }
    }
    Ok(())
}

async fn index(app: &App, caller: &Caller, file: &Unindexed) -> Result<()> {
    let fail = async |code: &str, why: &str| app.db.fail_store_file(file.id, code, why).await;
    let stored = app.db.file(&file.api_key_id, &file.file_id).await?;
    let data = match &stored {
        Some(stored) => app.db.file_content(stored).await?,
        None => None,
    };
    let (Some(stored), Some(data)) = (stored, data) else {
        return fail("invalid_file", "the file is no longer available").await;
    };
    let text = match app.files.read(&stored.name, data.into()).await {
        Ok(text) => text,
        Err(files::Error::Unreadable(why)) => return fail("unsupported_file", &why).await,
        Err(files::Error::Failed(why)) => {
            tracing::error!("{why}");
            return fail("server_error", "the file could not be read").await;
        }
    };
    let chunks = split(&text, file.chunk_tokens, file.overlap_tokens);
    let saved = app.db.save_chunks(file, &chunks, &quotas(caller)).await?;
    match saved {
        Indexed::Saved => app.indexer.chunks.notify_one(),
        Indexed::Gone => {}
        Indexed::NoSpace => {
            let why =
                "there is not enough space left for searching in this file; delete others first";
            fail("server_error", why).await?;
        }
    }
    Ok(())
}

async fn embed_all(app: &Arc<App>) -> Result<()> {
    let Some(maker) = embed::maker(&app.live.snapshot()) else {
        return Ok(());
    };
    let mut failed: Option<String> = None;
    for (file, key) in app.db.files_to_embed(&maker).await? {
        // Only some keys may use OpenRouter, so others can go on.
        if failed.as_ref() == Some(&key) {
            continue;
        }
        let Some(caller) = caller(app, &key) else {
            continue;
        };
        if embed::maker(&caller.snapshot).as_ref() != Some(&maker) {
            // The settings have changed.
            return Ok(());
        }
        match embed_file(app, &caller, file, &maker).await? {
            Ok(()) => app.db.set_embedded(file, &maker).await?,
            Err(why) => {
                tracing::warn!("files cannot be searched by meaning yet: {why}");
                failed = Some(key);
            }
        }
    }
    Ok(())
}

/// Makes the vectors that a file misses, or tells why this has to wait.
async fn embed_file(
    app: &Arc<App>,
    caller: &Caller,
    file: i64,
    maker: &str,
) -> Result<Result<(), String>> {
    let mut last = -1;
    loop {
        let chunks = app.db.chunks_to_embed(file, maker, last, AT_ONCE).await?;
        let Some(newest) = chunks.last() else {
            return Ok(Ok(()));
        };
        last = newest.position;
        match vectors(app, caller, &chunks).await {
            Ok(vectors) => app.db.save_vectors(file, maker, &vectors).await?,
            Err(why) => return Ok(Err(why)),
        }
    }
}

/// The vectors of chunks, without those that the model does not take.
async fn vectors(
    app: &Arc<App>,
    caller: &Caller,
    chunks: &[ChunkToEmbed],
) -> Result<Vec<(i64, Vec<u8>)>, String> {
    let prefix = &caller.snapshot.config().file_search.document_prefix;
    let ask = async |texts: &[&str]| {
        let texts: Vec<_> = texts.iter().map(|text| format!("{prefix}{text}")).collect();
        match embed(app, caller, &texts, WAIT).await {
            Ok(vectors) => Ok(Some(vectors)),
            Err(Error::Refused(_)) => Ok(None),
            Err(Error::Failed(why)) => Err(why),
        }
    };
    let texts: Vec<_> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
    if let Some(vectors) = ask(&texts).await? {
        let ids = chunks.iter().map(|chunk| chunk.id);
        return Ok(ids.zip(vectors).collect());
    }
    // One of them is too long, unless the model takes nothing at all.
    if ask(&["test"]).await?.is_none() {
        return Err("the embedding model refuses every text".to_owned());
    }
    let mut found = Vec::new();
    let mut refused = 0;
    for chunk in chunks {
        let mut text = chunk.text.as_str();
        let mut vector = ask(&[text]).await?;
        for _ in 0..HALVES {
            if vector.is_some() {
                break;
            }
            text = &text[..text.floor_char_boundary(text.len() / 2)];
            vector = ask(&[text]).await?;
        }
        match vector.and_then(|mut vectors| vectors.pop()) {
            Some(vector) => found.push((chunk.id, vector)),
            None => refused += 1,
        }
    }
    if refused > 0 {
        tracing::warn!(
            "{refused} parts of a file are too long for the embedding model, so they can only be found by their words"
        );
    }
    Ok(found)
}
