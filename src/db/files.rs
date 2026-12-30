//! Files that clients have uploaded.

use std::collections::HashMap;

use anyhow::{Context, Result};
use sqlx::{Row, SqliteConnection};

use super::{Db, now_ms};

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct File {
    pub id: String,
    pub api_key_id: String,
    pub name: String,
    pub purpose: String,
    pub bytes: i64,
    pub sha256: Vec<u8>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

/// How many bytes the files of an API key, or of all keys of a user, may have together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quota<'a> {
    Key(&'a str, i64),
    User(i64, i64),
}

/// One page of a list, which starts after the file with this id.
#[derive(Debug, Clone, Copy)]
pub struct FilePage<'a> {
    pub after: Option<&'a str>,
    pub limit: u32,
    pub oldest_first: bool,
    pub purpose: Option<&'a str>,
}

/// Whether there is space for more bytes. What is made of files to search in them counts too.
pub(super) async fn fits(
    tx: &mut SqliteConnection,
    quotas: &[Quota<'_>],
    more: i64,
) -> Result<bool> {
    for quota in quotas {
        let (query, limit) = match quota {
            Quota::Key(id, limit) => (
                sqlx::query_scalar::<_, i64>(
                    "SELECT (SELECT coalesce(sum(bytes), 0) FROM file
                             WHERE api_key_id = ?1 AND (expires_at IS NULL OR expires_at > ?2))
                         + (SELECT coalesce(sum(f.usage_bytes), 0) FROM vector_store_file f
                            JOIN vector_store s ON s.id = f.store_id WHERE s.api_key_id = ?1)",
                )
                .bind(*id),
                limit,
            ),
            Quota::User(id, limit) => (
                // Also of the deleted keys, whose files are still there for a while.
                sqlx::query_scalar::<_, i64>(
                    "SELECT (SELECT coalesce(sum(bytes), 0) FROM file
                             WHERE api_key_id IN (SELECT id FROM api_keys WHERE user_id = ?1)
                                 AND (expires_at IS NULL OR expires_at > ?2))
                         + (SELECT coalesce(sum(f.usage_bytes), 0) FROM vector_store_file f
                            JOIN vector_store s ON s.id = f.store_id
                            WHERE s.api_key_id IN (SELECT id FROM api_keys WHERE user_id = ?1))",
                )
                .bind(*id),
                limit,
            ),
        };
        let used = query
            .bind(now_ms())
            .fetch_one(&mut *tx)
            .await
            .context("reading the size of the files")?;
        if used.saturating_add(more) > *limit {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Db {
    /// Saves a file, unless one of the quotas has too little space left. Then the answer is false.
    pub async fn add_file(&self, file: &File, data: &[u8], quotas: &[Quota<'_>]) -> Result<bool> {
        // Uploads at the same time wait here, so they see each other's files.
        let mut tx = self.begin_write().await?;
        if !fits(&mut tx, quotas, file.bytes).await? {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO file (id, api_key_id, name, purpose, bytes, sha256, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&file.id)
        .bind(&file.api_key_id)
        .bind(&file.name)
        .bind(&file.purpose)
        .bind(file.bytes)
        .bind(&file.sha256)
        .bind(file.created_at)
        .bind(file.expires_at)
        .execute(&mut *tx)
        .await
        .context("saving a file")?;
        sqlx::query("INSERT INTO file_content (file_id, data) VALUES (?, ?)")
            .bind(&file.id)
            .bind(data)
            .execute(&mut *tx)
            .await
            .context("saving the contents of a file")?;
        tx.commit().await?;
        Ok(true)
    }

    /// A file of an API key, unless it has expired.
    pub async fn file(&self, api_key_id: &str, id: &str) -> Result<Option<File>> {
        sqlx::query_as(
            "SELECT * FROM file
             WHERE id = ? AND api_key_id = ? AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(id)
        .bind(api_key_id)
        .bind(now_ms())
        .fetch_optional(&self.pool)
        .await
        .context("reading a file")
    }

    pub async fn file_content(&self, file: &File) -> Result<Option<Vec<u8>>> {
        sqlx::query_scalar("SELECT data FROM file_content WHERE file_id = ?")
            .bind(&file.id)
            .fetch_optional(&self.pool)
            .await
            .context("reading the contents of a file")
    }

    pub async fn files(&self, api_key_id: &str, page: FilePage<'_>) -> Result<Vec<File>> {
        let query = if page.oldest_first {
            "SELECT * FROM file WHERE api_key_id = ?1 AND (expires_at IS NULL OR expires_at > ?2)
                 AND (?3 IS NULL OR purpose = ?3) AND (?4 IS NULL
                 OR (created_at, id) > (SELECT created_at, id FROM file WHERE id = ?4))
             ORDER BY created_at, id LIMIT ?5"
        } else {
            "SELECT * FROM file WHERE api_key_id = ?1 AND (expires_at IS NULL OR expires_at > ?2)
                 AND (?3 IS NULL OR purpose = ?3) AND (?4 IS NULL
                 OR (created_at, id) < (SELECT created_at, id FROM file WHERE id = ?4))
             ORDER BY created_at DESC, id DESC LIMIT ?5"
        };
        sqlx::query_as(query)
            .bind(api_key_id)
            .bind(now_ms())
            .bind(page.purpose)
            .bind(page.after)
            .bind(page.limit)
            .fetch_all(&self.pool)
            .await
            .context("reading files")
    }

    /// Whether there was such a file.
    pub async fn delete_file(&self, api_key_id: &str, id: &str) -> Result<bool> {
        let query = "DELETE FROM file
             WHERE id = ? AND api_key_id = ? AND (expires_at IS NULL OR expires_at > ?)";
        let done = sqlx::query(query)
            .bind(id)
            .bind(api_key_id)
            .bind(now_ms())
            .execute(&self.pool)
            .await
            .context("deleting a file")?;
        Ok(done.rows_affected() > 0)
    }

    /// The bytes that the files of every API key take together, with what is made of them to search in
    /// them. Keys without files are not there.
    pub async fn file_bytes(&self) -> Result<HashMap<String, i64>> {
        let rows = sqlx::query(
            "SELECT api_key_id, sum(bytes) FROM (
                 SELECT api_key_id, bytes FROM file WHERE expires_at IS NULL OR expires_at > ?
                 UNION ALL SELECT s.api_key_id, f.usage_bytes FROM vector_store_file f
                     JOIN vector_store s ON s.id = f.store_id
             ) GROUP BY api_key_id",
        )
        .bind(now_ms())
        .fetch_all(&self.pool)
        .await
        .context("reading the sizes of files")?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }

    /// Deletes expired files and those of deleted API keys, and returns how many. A key that is only
    /// missing in the YAML file can come back, so its files stay.
    pub async fn prune_files(&self, now: i64) -> Result<u64> {
        let done = sqlx::query(
            "DELETE FROM file WHERE expires_at <= ?
                 OR api_key_id IN (SELECT id FROM api_keys WHERE deleted)",
        )
        .bind(now)
        .execute(&self.pool)
        .await
        .context("deleting old files")?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::temp_db;

    fn file(key: &str, id: &str, created_at: i64) -> File {
        File {
            id: id.to_owned(),
            api_key_id: key.to_owned(),
            name: format!("{id}.txt"),
            purpose: "user_data".to_owned(),
            bytes: 4,
            sha256: vec![1; 32],
            created_at,
            expires_at: None,
        }
    }

    async fn contents(db: &Db) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM file_content")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pages_follow_each_other_in_both_orders() {
        let (db, _dir) = temp_db().await;
        for (id, created_at) in [("a", 1), ("b", 2), ("c", 2), ("d", 3)] {
            let mut file = file("laptop", id, created_at);
            if id == "d" {
                file.purpose = "vision".to_owned();
            }
            assert!(db.add_file(&file, b"text", &[]).await.unwrap());
        }
        db.add_file(&file("other", "e", 2), b"text", &[])
            .await
            .unwrap();
        let list = async |after, limit, oldest_first, purpose| {
            let page = FilePage {
                after,
                limit,
                oldest_first,
                purpose,
            };
            let files = db.files("laptop", page).await.unwrap();
            files.into_iter().map(|file| file.id).collect::<String>()
        };
        assert_eq!(list(None, 10, false, None).await, "dcba");
        assert_eq!(list(None, 2, true, None).await, "ab");
        assert_eq!(list(Some("b"), 2, true, None).await, "cd");
        assert_eq!(list(Some("c"), 1, false, None).await, "b");
        assert_eq!(list(None, 10, true, Some("user_data")).await, "abc");
    }

    #[tokio::test]
    async fn uploads_at_the_same_time_stay_below_the_quota() {
        let (db, _dir) = temp_db().await;
        let uploads = (0..10).map(|n| {
            let db = db.clone();
            async move {
                let file = file("laptop", &n.to_string(), n);
                let quotas = [Quota::Key("laptop", 12)];
                db.add_file(&file, b"text", &quotas).await.unwrap()
            }
        });
        let saved = futures::future::join_all(uploads).await;
        assert_eq!(saved.iter().filter(|saved| **saved).count(), 3);
        assert_eq!(db.file_bytes().await.unwrap()["laptop"], 12);
        // Deleting makes space again.
        let one = saved.iter().position(|saved| *saved).unwrap().to_string();
        assert!(!db.delete_file("other", &one).await.unwrap());
        assert!(db.delete_file("laptop", &one).await.unwrap());
        assert_eq!(contents(&db).await, 2);
        let quotas = [Quota::Key("laptop", 12)];
        let more = file("laptop", "more", 1);
        assert!(db.add_file(&more, b"text", &quotas).await.unwrap());
    }

    #[tokio::test]
    async fn expired_files_are_gone_at_once_and_deleted_later() {
        let (db, _dir) = temp_db().await;
        let now = now_ms();
        for (id, expires_at) in [("old", now - 1), ("new", now + 60_000)] {
            let mut file = file("laptop", id, 1);
            file.expires_at = Some(expires_at);
            db.add_file(&file, b"text", &[]).await.unwrap();
        }
        assert!(db.file("laptop", "old").await.unwrap().is_none());
        assert!(!db.delete_file("laptop", "old").await.unwrap());
        assert_eq!(db.file_bytes().await.unwrap()["laptop"], 4);
        let new = db.file("laptop", "new").await.unwrap().unwrap();
        assert_eq!(db.file_content(&new).await.unwrap().unwrap(), b"text");
        assert_eq!(contents(&db).await, 2);
        assert_eq!(db.prune_files(now).await.unwrap(), 1);
        assert_eq!(contents(&db).await, 1);
    }
}
