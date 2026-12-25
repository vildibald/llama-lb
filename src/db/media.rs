//! Jobs of media backends, which outlive the request that started them.

use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::{FromRow, types::Json};

use super::Db;

pub const VIDEO: &str = "video";
/// A prompt of `ComfyUI`.
pub const COMFYUI: &str = "comfyui";

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct MediaJob {
    /// The backend's id of the job.
    pub id: String,
    pub kind: String,
    pub api_key_id: String,
    pub backend_id: String,
    /// The job stays there, even when the config of the backend changes.
    pub backend_base_url: String,
    pub requested_model: String,
    pub session: String,
    /// The job as clients see it. While it runs, newer numbers are kept in memory.
    #[sqlx(rename = "job_json")]
    pub job: Json<Value>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    /// The engine of the backend when the job was started.
    pub engine: String,
}

/// A page of jobs.
#[derive(Debug, Clone, Copy)]
pub struct JobPage<'a> {
    /// The id of the last job of the previous page.
    pub after: Option<&'a str>,
    pub oldest_first: bool,
    pub limit: u32,
}

impl Db {
    pub async fn add_media_job(&self, job: &MediaJob) -> Result<()> {
        sqlx::query(
            "INSERT INTO media_job (id, kind, api_key_id, backend_id, backend_base_url,
                 requested_model, session, job_json, created_at, finished_at, engine)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&job.id)
        .bind(&job.kind)
        .bind(&job.api_key_id)
        .bind(&job.backend_id)
        .bind(&job.backend_base_url)
        .bind(&job.requested_model)
        .bind(&job.session)
        .bind(&job.job)
        .bind(job.created_at)
        .bind(job.finished_at)
        .bind(&job.engine)
        .execute(&self.pool)
        .await
        .context("saving a media job")?;
        Ok(())
    }

    /// Does nothing when the job was deleted in the meantime.
    pub async fn finish_media_job(&self, id: &str, job: &Value, now: i64) -> Result<()> {
        sqlx::query("UPDATE media_job SET job_json = ?, finished_at = ? WHERE id = ?")
            .bind(Json(job))
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("saving the end of a media job")?;
        Ok(())
    }

    /// A job of an API key.
    pub async fn media_job(
        &self,
        api_key_id: &str,
        kind: &str,
        id: &str,
    ) -> Result<Option<MediaJob>> {
        sqlx::query_as("SELECT * FROM media_job WHERE id = ? AND api_key_id = ? AND kind = ?")
            .bind(id)
            .bind(api_key_id)
            .bind(kind)
            .fetch_optional(&self.pool)
            .await
            .context("reading a media job")
    }

    /// The jobs of an API key.
    pub async fn media_jobs(
        &self,
        api_key_id: &str,
        kind: &str,
        page: JobPage<'_>,
    ) -> Result<Vec<MediaJob>> {
        let query = if page.oldest_first {
            "SELECT * FROM media_job WHERE api_key_id = ?1 AND kind = ?2 AND (?3 IS NULL
                 OR (created_at, id) > (SELECT created_at, id FROM media_job WHERE id = ?3))
             ORDER BY created_at, id LIMIT ?4"
        } else {
            "SELECT * FROM media_job WHERE api_key_id = ?1 AND kind = ?2 AND (?3 IS NULL
                 OR (created_at, id) < (SELECT created_at, id FROM media_job WHERE id = ?3))
             ORDER BY created_at DESC, id DESC LIMIT ?4"
        };
        sqlx::query_as(query)
            .bind(api_key_id)
            .bind(kind)
            .bind(page.after)
            .bind(page.limit)
            .fetch_all(&self.pool)
            .await
            .context("reading media jobs")
    }

    /// Those of the given jobs that belong to an API key.
    pub async fn own_media_jobs(
        &self,
        api_key_id: &str,
        kind: &str,
        ids: &[String],
    ) -> Result<Vec<MediaJob>> {
        sqlx::query_as(
            "SELECT * FROM media_job WHERE api_key_id = ? AND kind = ?
                 AND id IN (SELECT value FROM json_each(?))",
        )
        .bind(api_key_id)
        .bind(kind)
        .bind(Json(ids))
        .fetch_all(&self.pool)
        .await
        .context("reading media jobs")
    }

    /// Where a session's last job went.
    pub async fn last_media_backend(
        &self,
        api_key_id: &str,
        kind: &str,
        model: &str,
        session: &str,
    ) -> Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT backend_id FROM media_job
             WHERE api_key_id = ? AND kind = ? AND requested_model = ? AND session = ?
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(api_key_id)
        .bind(kind)
        .bind(model)
        .bind(session)
        .fetch_optional(&self.pool)
        .await
        .context("reading the last media job")
    }

    /// Whether any API key has a job with this id.
    pub async fn is_media_job(&self, id: &str) -> Result<bool> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM media_job WHERE id = ?)")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .context("reading a media job")
    }

    /// The jobs of all API keys that had not finished when they were last seen.
    pub async fn unfinished_media_jobs(&self) -> Result<Vec<MediaJob>> {
        sqlx::query_as("SELECT * FROM media_job WHERE finished_at IS NULL ORDER BY created_at")
            .fetch_all(&self.pool)
            .await
            .context("reading unfinished media jobs")
    }

    pub async fn delete_media_job(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM media_job WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("deleting a media job")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::db::{DAY_MS, testing::temp_db};

    fn job(id: &str, key: &str, created_at: i64) -> MediaJob {
        MediaJob {
            id: id.into(),
            kind: VIDEO.into(),
            api_key_id: key.into(),
            backend_id: "a1".into(),
            backend_base_url: "http://a1".into(),
            requested_model: "m".into(),
            session: String::new(),
            job: Json(json!({"id": id})),
            created_at,
            finished_at: None,
            engine: "radiance".into(),
        }
    }

    #[tokio::test]
    async fn pages_through_the_jobs_of_one_key() {
        let (db, _dir) = temp_db().await;
        // b and c were created at the same moment.
        for (id, key, at) in [("a", "k", 1), ("b", "k", 2), ("c", "k", 2), ("x", "o", 3)] {
            db.add_media_job(&job(id, key, at)).await.unwrap();
        }
        let ids = async |after, oldest_first, limit| {
            let page = JobPage {
                after,
                oldest_first,
                limit,
            };
            let jobs = db.media_jobs("k", VIDEO, page).await.unwrap();
            jobs.into_iter().map(|job| job.id).collect::<String>()
        };
        assert_eq!(ids(None, false, 9).await, "cba");
        assert_eq!(ids(None, false, 2).await, "cb");
        assert_eq!(ids(Some("b"), false, 9).await, "a");
        assert_eq!(ids(None, true, 9).await, "abc");
        assert_eq!(ids(Some("b"), true, 9).await, "c");
        assert_eq!(db.media_job("o", VIDEO, "a").await.unwrap(), None);
    }

    #[tokio::test]
    async fn only_finished_jobs_are_pruned() {
        let (db, _dir) = temp_db().await;
        for id in ["old", "running"] {
            db.add_media_job(&job(id, "k", 0)).await.unwrap();
        }
        let ended = json!({"status": "completed"});
        db.finish_media_job("old", &ended, 0).await.unwrap();
        let old = db.media_job("k", VIDEO, "old").await.unwrap().unwrap();
        assert_eq!((old.job.0, old.finished_at), (ended, Some(0)));
        assert_eq!(db.unfinished_media_jobs().await.unwrap().len(), 1);
        db.prune(2 * DAY_MS, 1, 1).await.unwrap();
        assert_eq!(db.media_job("k", VIDEO, "old").await.unwrap(), None);
        assert!(db.media_job("k", VIDEO, "running").await.unwrap().is_some());
    }
}
