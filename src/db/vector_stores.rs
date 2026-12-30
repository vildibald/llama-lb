//! Vector stores: files that clients have put together to search in them.

use anyhow::{Context, Result};
use futures::TryStreamExt;
use serde_json::Value;
use sqlx::{SqliteConnection, types::Json};

use super::{DAY_MS, Db, Quota, files::fits, now_ms};

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Store {
    pub id: String,
    pub api_key_id: String,
    pub name: String,
    pub description: Option<String>,
    pub metadata: Json<Value>,
    pub created_at: i64,
    pub last_active_at: i64,
    pub expires_days: Option<i64>,
}

impl Store {
    pub fn expires_at(&self) -> Option<i64> {
        self.expires_days
            .map(|days| self.last_active_at.saturating_add(days * DAY_MS))
    }
}

/// How many files a store or a batch has in each state, and what they take.
#[derive(Debug, Clone, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct Counts {
    pub in_progress: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub usage_bytes: i64,
}

/// A file in a store.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StoreFile {
    pub id: i64,
    pub store_id: String,
    pub file_id: String,
    pub status: String,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub attributes: Json<Value>,
    pub chunk_tokens: u32,
    pub overlap_tokens: u32,
    pub usage_bytes: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewStoreFile {
    pub file_id: String,
    pub attributes: Value,
    pub chunk_tokens: u32,
    pub overlap_tokens: u32,
}

/// One page of a list, which starts after the store with this id.
#[derive(Debug, Clone, Copy)]
pub struct StorePage<'a> {
    pub after: Option<&'a str>,
    pub limit: u32,
    pub oldest_first: bool,
}

/// One page of the files of a store, or of one of its batches.
#[derive(Debug, Clone, Copy)]
pub struct StoreFilePage<'a> {
    /// The place of the file that the page follows.
    pub after: Option<i64>,
    pub limit: u32,
    pub oldest_first: bool,
    pub status: Option<&'a str>,
    pub batch: Option<&'a str>,
}

/// A file that cannot be searched yet.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Unindexed {
    /// The place of the file in the store.
    pub id: i64,
    pub store_id: String,
    pub file_id: String,
    pub api_key_id: String,
    pub chunk_tokens: u32,
    pub overlap_tokens: u32,
}

/// What became of the chunks of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Indexed {
    Saved,
    /// The file was removed or its batch cancelled in the meantime.
    Gone,
    NoSpace,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ChunkToEmbed {
    pub id: i64,
    pub position: i64,
    pub text: String,
}

/// A file that a search may go through.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Searchable {
    /// The place of the file in the store.
    pub id: i64,
    pub file_id: String,
    pub name: String,
    pub attributes: Json<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Chunk {
    pub id: i64,
    pub store_file_id: i64,
    pub text: String,
}

/// The word that stands for a store in the index. Ids are letters and digits after the prefix.
fn word_of(store_id: &str) -> &str {
    store_id.trim_start_matches("vs_")
}

async fn insert_files(
    tx: &mut SqliteConnection,
    store_id: &str,
    batch_id: Option<&str>,
    files: &[NewStoreFile],
) -> Result<()> {
    for file in files {
        // A file that is added again is read again.
        sqlx::query("DELETE FROM vector_store_file WHERE store_id = ? AND file_id = ?")
            .bind(store_id)
            .bind(&file.file_id)
            .execute(&mut *tx)
            .await
            .context("replacing a file of a vector store")?;
        sqlx::query(
            "INSERT INTO vector_store_file (store_id, file_id, batch_id, status, attributes,
                 chunk_tokens, overlap_tokens, usage_bytes, created_at)
             VALUES (?, ?, ?, 'in_progress', ?, ?, ?, 0, ?)",
        )
        .bind(store_id)
        .bind(&file.file_id)
        .bind(batch_id)
        .bind(Json(&file.attributes))
        .bind(file.chunk_tokens)
        .bind(file.overlap_tokens)
        .bind(now_ms())
        .execute(&mut *tx)
        .await
        .context("adding a file to a vector store")?;
    }
    Ok(())
}

impl Db {
    pub async fn add_store(&self, store: &Store, files: &[NewStoreFile]) -> Result<()> {
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO vector_store (id, api_key_id, name, description, metadata, created_at,
                 last_active_at, expires_days) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&store.id)
        .bind(&store.api_key_id)
        .bind(&store.name)
        .bind(&store.description)
        .bind(&store.metadata)
        .bind(store.created_at)
        .bind(store.last_active_at)
        .bind(store.expires_days)
        .execute(&mut *tx)
        .await
        .context("saving a vector store")?;
        insert_files(&mut tx, &store.id, None, files).await?;
        tx.commit().await?;
        Ok(())
    }

    /// A store of an API key, unless it has expired.
    pub async fn store(&self, api_key_id: &str, id: &str) -> Result<Option<Store>> {
        sqlx::query_as(
            "SELECT * FROM vector_store WHERE id = ?1 AND api_key_id = ?2
                 AND (expires_days IS NULL OR last_active_at + expires_days * ?3 > ?4)",
        )
        .bind(id)
        .bind(api_key_id)
        .bind(DAY_MS)
        .bind(now_ms())
        .fetch_optional(&self.pool)
        .await
        .context("reading a vector store")
    }

    pub async fn stores(&self, api_key_id: &str, page: StorePage<'_>) -> Result<Vec<Store>> {
        let query = if page.oldest_first {
            "SELECT * FROM vector_store WHERE api_key_id = ?1
                 AND (expires_days IS NULL OR last_active_at + expires_days * ?2 > ?3)
                 AND (?4 IS NULL
                     OR (created_at, id) > (SELECT created_at, id FROM vector_store WHERE id = ?4))
             ORDER BY created_at, id LIMIT ?5"
        } else {
            "SELECT * FROM vector_store WHERE api_key_id = ?1
                 AND (expires_days IS NULL OR last_active_at + expires_days * ?2 > ?3)
                 AND (?4 IS NULL
                     OR (created_at, id) < (SELECT created_at, id FROM vector_store WHERE id = ?4))
             ORDER BY created_at DESC, id DESC LIMIT ?5"
        };
        sqlx::query_as(query)
            .bind(api_key_id)
            .bind(DAY_MS)
            .bind(now_ms())
            .bind(page.after)
            .bind(page.limit)
            .fetch_all(&self.pool)
            .await
            .context("reading vector stores")
    }

    pub async fn count_stores(&self, api_key_id: &str) -> Result<i64> {
        sqlx::query_scalar("SELECT count(*) FROM vector_store WHERE api_key_id = ?")
            .bind(api_key_id)
            .fetch_one(&self.pool)
            .await
            .context("counting vector stores")
    }

    /// Saves everything about a store that can be changed. This counts as a use.
    pub async fn update_store(&self, store: &Store) -> Result<()> {
        sqlx::query(
            "UPDATE vector_store SET name = ?, description = ?, metadata = ?, expires_days = ?,
                 last_active_at = ? WHERE id = ?",
        )
        .bind(&store.name)
        .bind(&store.description)
        .bind(&store.metadata)
        .bind(store.expires_days)
        .bind(store.last_active_at)
        .bind(&store.id)
        .execute(&self.pool)
        .await
        .context("changing a vector store")?;
        Ok(())
    }

    /// Notes that stores were used, so that they do not expire yet.
    pub async fn touch_stores(&self, ids: &[String]) -> Result<()> {
        sqlx::query(
            "UPDATE vector_store SET last_active_at = ?
             WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(now_ms())
        .bind(Json(ids))
        .execute(&self.pool)
        .await
        .context("noting the use of vector stores")?;
        Ok(())
    }

    pub async fn delete_store(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM vector_store WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("deleting a vector store")?;
        Ok(())
    }

    /// The files of a store, or of one of its batches.
    pub async fn count_store_files(&self, store_id: &str, batch: Option<&str>) -> Result<Counts> {
        sqlx::query_as(
            "SELECT count(*) FILTER (WHERE status = 'in_progress') AS in_progress,
                 count(*) FILTER (WHERE status = 'completed') AS completed,
                 count(*) FILTER (WHERE status = 'failed') AS failed,
                 count(*) FILTER (WHERE status = 'cancelled') AS cancelled,
                 coalesce(sum(usage_bytes), 0) AS usage_bytes
             FROM vector_store_file WHERE store_id = ?1 AND (?2 IS NULL OR batch_id = ?2)",
        )
        .bind(store_id)
        .bind(batch)
        .fetch_one(&self.pool)
        .await
        .context("counting the files of a vector store")
    }

    /// Adds files, which are read later. With a `batch`, they are followed together.
    pub async fn add_store_files(
        &self,
        store_id: &str,
        batch: Option<&str>,
        files: &[NewStoreFile],
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        if let Some(batch) = batch {
            sqlx::query("INSERT INTO file_batch (id, store_id, created_at) VALUES (?, ?, ?)")
                .bind(batch)
                .bind(store_id)
                .bind(now_ms())
                .execute(&mut *tx)
                .await
                .context("saving a batch of files")?;
        }
        insert_files(&mut tx, store_id, batch, files).await?;
        tx.commit().await?;
        Ok(())
    }

    /// When a batch was created, if there is one.
    pub async fn file_batch(&self, store_id: &str, id: &str) -> Result<Option<i64>> {
        sqlx::query_scalar("SELECT created_at FROM file_batch WHERE id = ? AND store_id = ?")
            .bind(id)
            .bind(store_id)
            .fetch_optional(&self.pool)
            .await
            .context("reading a batch of files")
    }

    /// Leaves out the files of a batch that have not been read yet.
    pub async fn cancel_file_batch(&self, id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE vector_store_file SET status = 'cancelled'
             WHERE batch_id = ? AND status = 'in_progress'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .context("cancelling a batch of files")?;
        Ok(())
    }

    pub async fn store_file(&self, store_id: &str, file_id: &str) -> Result<Option<StoreFile>> {
        sqlx::query_as(
            "SELECT f.* FROM vector_store_file f JOIN file ON file.id = f.file_id
             WHERE f.store_id = ? AND f.file_id = ?
                 AND (file.expires_at IS NULL OR file.expires_at > ?)",
        )
        .bind(store_id)
        .bind(file_id)
        .bind(now_ms())
        .fetch_optional(&self.pool)
        .await
        .context("reading a file of a vector store")
    }

    pub async fn store_files(
        &self,
        store_id: &str,
        page: StoreFilePage<'_>,
    ) -> Result<Vec<StoreFile>> {
        let query = if page.oldest_first {
            "SELECT f.* FROM vector_store_file f JOIN file ON file.id = f.file_id
             WHERE f.store_id = ?1 AND (file.expires_at IS NULL OR file.expires_at > ?2)
                 AND (?3 IS NULL OR f.status = ?3) AND (?4 IS NULL OR f.batch_id = ?4)
                 AND (?5 IS NULL OR f.id > ?5)
             ORDER BY f.id LIMIT ?6"
        } else {
            "SELECT f.* FROM vector_store_file f JOIN file ON file.id = f.file_id
             WHERE f.store_id = ?1 AND (file.expires_at IS NULL OR file.expires_at > ?2)
                 AND (?3 IS NULL OR f.status = ?3) AND (?4 IS NULL OR f.batch_id = ?4)
                 AND (?5 IS NULL OR f.id < ?5)
             ORDER BY f.id DESC LIMIT ?6"
        };
        sqlx::query_as(query)
            .bind(store_id)
            .bind(now_ms())
            .bind(page.status)
            .bind(page.batch)
            .bind(page.after)
            .bind(page.limit)
            .fetch_all(&self.pool)
            .await
            .context("reading the files of a vector store")
    }

    pub async fn set_attributes(&self, id: i64, attributes: &Value) -> Result<()> {
        sqlx::query("UPDATE vector_store_file SET attributes = ? WHERE id = ?")
            .bind(Json(attributes))
            .bind(id)
            .execute(&self.pool)
            .await
            .context("changing a file of a vector store")?;
        Ok(())
    }

    /// The file itself stays.
    pub async fn remove_store_file(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM vector_store_file WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("removing a file from a vector store")?;
        Ok(())
    }

    /// The chunks of a file, in its order.
    pub async fn store_file_texts(&self, id: i64) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT text FROM chunk JOIN chunk_text ON chunk_id = chunk.id
             WHERE store_file_id = ? ORDER BY position",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .context("reading the text of a file of a vector store")
    }

    /// The first file after the given place that cannot be searched yet.
    pub async fn next_unindexed(&self, after: i64) -> Result<Option<Unindexed>> {
        sqlx::query_as(
            "SELECT f.id, f.store_id, f.file_id, s.api_key_id, f.chunk_tokens, f.overlap_tokens
             FROM vector_store_file f JOIN vector_store s ON s.id = f.store_id
             WHERE f.status = 'in_progress' AND f.id > ? ORDER BY f.id LIMIT 1",
        )
        .bind(after)
        .fetch_optional(&self.pool)
        .await
        .context("looking for files to index")
    }

    /// Saves the chunks of a file, which can be found by their words from now on.
    pub async fn save_chunks(
        &self,
        file: &Unindexed,
        texts: &[&str],
        quotas: &[Quota<'_>],
    ) -> Result<Indexed> {
        let mut tx = self.begin_write().await?;
        let bytes = texts.iter().map(|text| text.len()).sum::<usize>();
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        if !fits(&mut tx, quotas, bytes).await? {
            return Ok(Indexed::NoSpace);
        }
        let done = sqlx::query(
            "UPDATE vector_store_file SET status = 'completed', usage_bytes = ?
             WHERE id = ? AND status = 'in_progress'",
        )
        .bind(bytes)
        .bind(file.id)
        .execute(&mut *tx)
        .await
        .context("finishing a file of a vector store")?;
        if done.rows_affected() == 0 {
            return Ok(Indexed::Gone);
        }
        for (position, text) in (0_i64..).zip(texts) {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO chunk (store_file_id, position) VALUES (?, ?) RETURNING id",
            )
            .bind(file.id)
            .bind(position)
            .fetch_one(&mut *tx)
            .await
            .context("saving a chunk")?;
            sqlx::query("INSERT INTO chunk_text (chunk_id, text) VALUES (?, ?)")
                .bind(id)
                .bind(*text)
                .execute(&mut *tx)
                .await
                .context("saving the text of a chunk")?;
            sqlx::query("INSERT INTO chunk_words (rowid, store, text) VALUES (?, ?, ?)")
                .bind(id)
                .bind(word_of(&file.store_id))
                .bind(*text)
                .execute(&mut *tx)
                .await
                .context("saving the words of a chunk")?;
        }
        tx.commit().await?;
        Ok(Indexed::Saved)
    }

    /// Notes why a file cannot be searched.
    pub async fn fail_store_file(&self, id: i64, code: &str, why: &str) -> Result<()> {
        sqlx::query(
            "UPDATE vector_store_file SET status = 'failed', error_code = ?, error = ?
             WHERE id = ? AND status = 'in_progress'",
        )
        .bind(code)
        .bind(why)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("noting a failed file of a vector store")?;
        Ok(())
    }

    /// The places of the files that miss vectors of a model, with their API keys.
    pub async fn files_to_embed(&self, model: &str) -> Result<Vec<(i64, String)>> {
        sqlx::query_as(
            "SELECT f.id, s.api_key_id FROM vector_store_file f
             JOIN vector_store s ON s.id = f.store_id
             WHERE f.status = 'completed' AND f.embedded_by IS NOT ? ORDER BY f.id",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .context("looking for files without vectors")
    }

    /// Chunks of a file without a vector of the model, which come after a position.
    pub async fn chunks_to_embed(
        &self,
        store_file_id: i64,
        model: &str,
        after: i64,
        limit: u32,
    ) -> Result<Vec<ChunkToEmbed>> {
        sqlx::query_as(
            "SELECT c.id, c.position, t.text FROM chunk c JOIN chunk_text t ON t.chunk_id = c.id
             LEFT JOIN chunk_vector v ON v.chunk_id = c.id AND v.model = ?1
             WHERE c.store_file_id = ?2 AND c.position > ?3 AND v.chunk_id IS NULL
             ORDER BY c.position LIMIT ?4",
        )
        .bind(model)
        .bind(store_file_id)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("reading chunks without vectors")
    }

    /// Saves vectors of chunks, except of those that are gone by now.
    pub async fn save_vectors(
        &self,
        store_file_id: i64,
        model: &str,
        vectors: &[(i64, Vec<u8>)],
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let ids: Vec<_> = vectors.iter().map(|(id, _)| id).collect();
        let replaced: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(length(data)), 0) FROM chunk_vector
             WHERE chunk_id IN (SELECT value FROM json_each(?))",
        )
        .bind(Json(&ids))
        .fetch_one(&mut *tx)
        .await
        .context("reading the size of old vectors")?;
        let mut added = -replaced;
        for (chunk_id, data) in vectors {
            let done = sqlx::query(
                "INSERT OR REPLACE INTO chunk_vector (chunk_id, model, data)
                 SELECT id, ?2, ?3 FROM chunk WHERE id = ?1",
            )
            .bind(chunk_id)
            .bind(model)
            .bind(data)
            .execute(&mut *tx)
            .await
            .context("saving a vector")?;
            if done.rows_affected() > 0 {
                added += i64::try_from(data.len()).unwrap_or(0);
            }
        }
        sqlx::query("UPDATE vector_store_file SET usage_bytes = usage_bytes + ? WHERE id = ?")
            .bind(added)
            .bind(store_file_id)
            .execute(&mut *tx)
            .await
            .context("noting the size of the vectors")?;
        tx.commit().await?;
        Ok(())
    }

    /// Notes that a file has all the vectors it can get from the model.
    pub async fn set_embedded(&self, store_file_id: i64, model: &str) -> Result<()> {
        sqlx::query("UPDATE vector_store_file SET embedded_by = ? WHERE id = ?")
            .bind(model)
            .bind(store_file_id)
            .execute(&self.pool)
            .await
            .context("finishing the vectors of a file")?;
        Ok(())
    }

    /// The files of stores that can be searched.
    pub async fn searchable(&self, store_ids: &[String]) -> Result<Vec<Searchable>> {
        sqlx::query_as(
            "SELECT f.id, f.file_id, file.name, f.attributes
             FROM vector_store_file f JOIN file ON file.id = f.file_id
             WHERE f.store_id IN (SELECT value FROM json_each(?)) AND f.status = 'completed'
                 AND (file.expires_at IS NULL OR file.expires_at > ?)",
        )
        .bind(Json(store_ids))
        .bind(now_ms())
        .fetch_all(&self.pool)
        .await
        .context("reading the files to search")
    }

    /// The chunks of files that match an expression of FTS5 best, with how well they do.
    pub async fn chunks_with_words(
        &self,
        store_ids: &[String],
        store_file_ids: &[i64],
        words: &str,
        limit: u32,
    ) -> Result<Vec<(i64, f64)>> {
        let stores: Vec<_> = store_ids
            .iter()
            .map(|id| format!("\"{}\"", word_of(id)))
            .collect();
        sqlx::query_as(
            "SELECT c.id, -bm25(chunk_words, 0.0, 1.0) FROM chunk_words JOIN chunk c ON c.id = chunk_words.rowid
             WHERE chunk_words MATCH ?1
                 AND c.store_file_id IN (SELECT value FROM json_each(?2))
             ORDER BY bm25(chunk_words, 0.0, 1.0), c.id LIMIT ?3",
        )
        .bind(format!(
            "store:({}) AND text:({words})",
            stores.join(" OR ")
        ))
        .bind(Json(store_file_ids))
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("searching for words")
    }

    /// Goes through the vectors of files that a model has made.
    pub async fn each_vector(
        &self,
        store_file_ids: &[i64],
        model: &str,
        mut see: impl FnMut(i64, &[u8]) + Send,
    ) -> Result<()> {
        let mut rows = sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT v.chunk_id, v.data FROM chunk c JOIN chunk_vector v ON v.chunk_id = c.id
             WHERE c.store_file_id IN (SELECT value FROM json_each(?)) AND v.model = ?",
        )
        .bind(Json(store_file_ids))
        .bind(model)
        .fetch(&self.pool);
        while let Some((id, data)) = rows.try_next().await.context("reading vectors")? {
            see(id, &data);
        }
        Ok(())
    }

    /// Chunks in no particular order.
    pub async fn chunks(&self, ids: &[i64]) -> Result<Vec<Chunk>> {
        sqlx::query_as(
            "SELECT id, store_file_id, text FROM chunk JOIN chunk_text ON chunk_id = id
             WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(Json(ids))
        .fetch_all(&self.pool)
        .await
        .context("reading chunks")
    }

    /// Deletes expired stores and those of deleted API keys, and returns how many.
    pub async fn prune_stores(&self, now: i64) -> Result<u64> {
        let done = sqlx::query(
            "DELETE FROM vector_store WHERE last_active_at + expires_days * ? <= ?
                 OR api_key_id IN (SELECT id FROM api_keys WHERE deleted)",
        )
        .bind(DAY_MS)
        .bind(now)
        .execute(&self.pool)
        .await
        .context("deleting old vector stores")?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::db::{File, testing::temp_db};

    async fn add_file(db: &Db, id: &str, expires_at: Option<i64>) {
        let file = File {
            id: id.to_owned(),
            api_key_id: "laptop".to_owned(),
            name: format!("{id}.txt"),
            purpose: "assistants".to_owned(),
            bytes: 4,
            sha256: vec![1; 32],
            created_at: 1,
            expires_at,
        };
        assert!(db.add_file(&file, b"text", &[]).await.unwrap());
    }

    fn store(id: &str, key: &str, last_active_at: i64, expires_days: Option<i64>) -> Store {
        Store {
            id: id.to_owned(),
            api_key_id: key.to_owned(),
            name: String::new(),
            description: None,
            metadata: Json(json!({})),
            created_at: 1,
            last_active_at,
            expires_days,
        }
    }

    fn new(file_id: &str) -> NewStoreFile {
        NewStoreFile {
            file_id: file_id.to_owned(),
            attributes: json!({}),
            chunk_tokens: 800,
            overlap_tokens: 400,
        }
    }

    /// A store `vs_a` with the files, which have a chunk with their id and a vector.
    async fn filled(db: &Db, files: &[&str]) {
        let files: Vec<_> = files.iter().map(|id| new(id)).collect();
        let store = store("vs_a", "laptop", now_ms(), None);
        db.add_store(&store, &files).await.unwrap();
        while let Some(file) = db.next_unindexed(0).await.unwrap() {
            let text = format!("about {}", file.file_id);
            let saved = db.save_chunks(&file, &[&text], &[]).await.unwrap();
            assert_eq!(saved, Indexed::Saved);
            let chunks = db.chunks_to_embed(file.id, "m", -1, 9).await.unwrap();
            let vectors = [(chunks[0].id, vec![1, 2, 3])];
            db.save_vectors(file.id, "m", &vectors).await.unwrap();
        }
    }

    async fn count(db: &Db, table: &str) -> i64 {
        // Only names from below.
        let query = sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"));
        sqlx::query_scalar(query).fetch_one(&db.pool).await.unwrap()
    }

    /// The files of `vs_a` that have the word.
    async fn with_word(db: &Db, word: &str) -> usize {
        let stores = ["vs_a".to_owned()];
        let files = db.searchable(&stores).await.unwrap();
        let ids: Vec<_> = files.iter().map(|file| file.id).collect();
        let found = db.chunks_with_words(&stores, &ids, word, 9).await;
        found.unwrap().len()
    }

    #[tokio::test]
    async fn everything_of_a_file_goes_with_it() {
        let (db, _dir) = temp_db().await;
        add_file(&db, "one", None).await;
        add_file(&db, "two", None).await;
        filled(&db, &["one", "two"]).await;
        // Two files, their texts, and their vectors.
        assert_eq!(db.file_bytes().await.unwrap()["laptop"], 8 + 18 + 6);
        assert_eq!(with_word(&db, "about").await, 2);
        db.delete_file("laptop", "one").await.unwrap();
        assert_eq!(with_word(&db, "about").await, 1);
        assert_eq!(db.file_bytes().await.unwrap()["laptop"], 4 + 9 + 3);
        for table in ["chunk", "chunk_text", "chunk_vector", "chunk_words"] {
            assert_eq!(count(&db, table).await, 1, "{table}");
        }
        db.delete_store("vs_a").await.unwrap();
        for table in ["vector_store_file", "chunk", "chunk_text", "chunk_words"] {
            assert_eq!(count(&db, table).await, 0, "{table}");
        }
        assert_eq!(count(&db, "file").await, 1);
    }

    #[tokio::test]
    async fn vectors_of_another_model_replace_the_old_ones() {
        let (db, _dir) = temp_db().await;
        add_file(&db, "one", None).await;
        filled(&db, &["one"]).await;
        let (file, _) = db.files_to_embed("m").await.unwrap().remove(0);
        db.set_embedded(file, "m").await.unwrap();
        assert_eq!(db.files_to_embed("m").await.unwrap(), []);
        assert_eq!(db.files_to_embed("n").await.unwrap().len(), 1);
        let chunks = db.chunks_to_embed(file, "n", -1, 9).await.unwrap();
        let vectors = [(chunks[0].id, vec![1; 10])];
        db.save_vectors(file, "n", &vectors).await.unwrap();
        assert_eq!(count(&db, "chunk_vector").await, 1);
        assert_eq!(db.file_bytes().await.unwrap()["laptop"], 4 + 9 + 10);
    }

    #[tokio::test]
    async fn chunks_need_space_and_a_file_that_is_still_wanted() {
        let (db, _dir) = temp_db().await;
        add_file(&db, "one", None).await;
        let of_laptop = store("vs_a", "laptop", now_ms(), None);
        db.add_store(&of_laptop, &[]).await.unwrap();
        db.add_store_files("vs_a", Some("vsfb_1"), &[new("one")])
            .await
            .unwrap();
        let file = db.next_unindexed(0).await.unwrap().unwrap();
        let quota = |bytes| [Quota::Key("laptop", bytes)];
        let saved = db.save_chunks(&file, &["12345"], &quota(8)).await;
        assert_eq!(saved.unwrap(), Indexed::NoSpace);
        db.cancel_file_batch("vsfb_1").await.unwrap();
        let saved = db.save_chunks(&file, &["12345"], &quota(9)).await;
        assert_eq!(saved.unwrap(), Indexed::Gone);
        assert_eq!(count(&db, "chunk").await, 0);
        let counts = db.count_store_files("vs_a", Some("vsfb_1")).await.unwrap();
        assert_eq!((counts.cancelled, counts.usage_bytes), (1, 0));
    }

    #[tokio::test]
    async fn expired_stores_and_files_are_not_found() {
        let (db, _dir) = temp_db().await;
        let now = now_ms();
        add_file(&db, "old", Some(now - 1)).await;
        add_file(&db, "one", None).await;
        filled(&db, &["old", "one"]).await;
        assert_eq!(with_word(&db, "about").await, 1);
        for (id, last_active_at) in [("vs_old", now - DAY_MS), ("vs_new", now)] {
            let store = store(id, "laptop", last_active_at, Some(1));
            db.add_store(&store, &[]).await.unwrap();
        }
        assert!(db.store("laptop", "vs_old").await.unwrap().is_none());
        assert!(db.store("laptop", "vs_new").await.unwrap().is_some());
        assert!(db.store("other", "vs_new").await.unwrap().is_none());
        assert_eq!(db.prune_stores(now).await.unwrap(), 1);
        assert_eq!(count(&db, "vector_store").await, 2);
    }
}
