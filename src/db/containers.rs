//! Containers in which models run code, and their files. The contents are only in the sandbox.

use anyhow::{Context, Result};

use super::Db;

const MINUTE_MS: i64 = 60_000;
/// How long an expired container can still be seen.
const KEPT_MS: i64 = 7 * 24 * 60 * MINUTE_MS;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Container {
    pub id: String,
    pub api_key_id: String,
    pub name: String,
    pub is_automatic: bool,
    pub memory_mb: u32,
    pub expires_minutes: u32,
    pub created_at: i64,
    pub last_active_at: i64,
    pub is_lost: bool,
}

impl Container {
    pub fn is_running(&self, now: i64) -> bool {
        !self.is_lost && now < self.last_active_at + i64::from(self.expires_minutes) * MINUTE_MS
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ContainerFile {
    pub id: String,
    pub container_id: String,
    pub path: String,
    pub bytes: i64,
    pub by_user: bool,
    pub created_at: i64,
}

impl Db {
    pub async fn add_container(&self, container: &Container) -> Result<()> {
        sqlx::query(
            "INSERT INTO container (id, api_key_id, name, is_automatic, memory_mb,
                 expires_minutes, created_at, last_active_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&container.id)
        .bind(&container.api_key_id)
        .bind(&container.name)
        .bind(container.is_automatic)
        .bind(container.memory_mb)
        .bind(container.expires_minutes)
        .bind(container.created_at)
        .bind(container.last_active_at)
        .execute(&self.pool)
        .await
        .context("saving a container")?;
        Ok(())
    }

    pub async fn container(&self, api_key_id: &str, id: &str) -> Result<Option<Container>> {
        sqlx::query_as("SELECT * FROM container WHERE id = ? AND api_key_id = ?")
            .bind(id)
            .bind(api_key_id)
            .fetch_optional(&self.pool)
            .await
            .context("reading a container")
    }

    /// All of an API key, the oldest first. There are few, as they do not live long.
    pub async fn containers(&self, api_key_id: &str) -> Result<Vec<Container>> {
        sqlx::query_as("SELECT * FROM container WHERE api_key_id = ? ORDER BY created_at, id")
            .bind(api_key_id)
            .fetch_all(&self.pool)
            .await
            .context("reading containers")
    }

    pub async fn touch_container(&self, id: &str, now: i64) -> Result<()> {
        sqlx::query("UPDATE container SET last_active_at = max(last_active_at, ?) WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("saving the use of a container")?;
        Ok(())
    }

    /// Notes that the sandbox of a container is gone, and its files with it.
    pub async fn lose_container(&self, id: &str) -> Result<()> {
        let mut tx = self.begin_write().await?;
        sqlx::query("UPDATE container SET is_lost = 1 WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("saving the end of a container")?;
        sqlx::query("DELETE FROM container_file WHERE container_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("deleting the files of a container")?;
        tx.commit().await?;
        Ok(())
    }

    /// Whether there was such a container.
    pub async fn delete_container(&self, api_key_id: &str, id: &str) -> Result<bool> {
        let done = sqlx::query("DELETE FROM container WHERE id = ? AND api_key_id = ?")
            .bind(id)
            .bind(api_key_id)
            .execute(&self.pool)
            .await
            .context("deleting a container")?;
        Ok(done.rows_affected() > 0)
    }

    /// Saves files that are new or have changed. Those with a known path keep their id, which the
    /// answer has.
    pub async fn put_container_files(&self, files: &[ContainerFile]) -> Result<Vec<ContainerFile>> {
        let mut tx = self.begin_write().await?;
        let mut saved = Vec::new();
        for file in files {
            let file = sqlx::query_as(
                "INSERT INTO container_file (id, container_id, path, bytes, by_user, created_at)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (container_id, path)
                 DO UPDATE SET bytes = excluded.bytes, by_user = excluded.by_user
                 RETURNING *",
            )
            .bind(&file.id)
            .bind(&file.container_id)
            .bind(&file.path)
            .bind(file.bytes)
            .bind(file.by_user)
            .bind(file.created_at)
            .fetch_one(&mut *tx)
            .await
            .context("saving a file of a container")?;
            saved.push(file);
        }
        tx.commit().await?;
        Ok(saved)
    }

    /// The files of a container, the oldest first.
    pub async fn container_files(&self, container_id: &str) -> Result<Vec<ContainerFile>> {
        sqlx::query_as(
            "SELECT * FROM container_file WHERE container_id = ? ORDER BY created_at, path",
        )
        .bind(container_id)
        .fetch_all(&self.pool)
        .await
        .context("reading the files of a container")
    }

    pub async fn delete_container_file(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM container_file WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("deleting a file of a container")?;
        Ok(())
    }

    /// Deletes containers that expired long ago and those of deleted API keys, and returns how many.
    /// The sandbox ends them by itself.
    pub async fn prune_containers(&self, now: i64) -> Result<u64> {
        let done = sqlx::query(
            "DELETE FROM container WHERE last_active_at <= ?
                 OR api_key_id IN (SELECT id FROM api_keys WHERE deleted)",
        )
        .bind(now - KEPT_MS)
        .execute(&self.pool)
        .await
        .context("deleting old containers")?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::temp_db;

    fn container(id: &str, created_at: i64) -> Container {
        Container {
            id: id.to_owned(),
            api_key_id: "a".to_owned(),
            name: "test".to_owned(),
            is_automatic: true,
            memory_mb: 1024,
            expires_minutes: 20,
            created_at,
            last_active_at: created_at,
            is_lost: false,
        }
    }

    fn file(id: &str, path: &str, bytes: i64) -> ContainerFile {
        ContainerFile {
            id: id.to_owned(),
            container_id: "one".to_owned(),
            path: path.to_owned(),
            bytes,
            by_user: false,
            created_at: 1,
        }
    }

    #[tokio::test]
    async fn containers_belong_to_their_key_and_expire() {
        let (db, _dir) = temp_db().await;
        let one = container("one", 0);
        db.add_container(&one).await.unwrap();
        db.add_container(&container("two", 1)).await.unwrap();
        assert_eq!(db.container("a", "one").await.unwrap(), Some(one));
        assert_eq!(db.container("b", "one").await.unwrap(), None);
        assert_eq!(db.containers("a").await.unwrap().len(), 2);
        db.touch_container("one", MINUTE_MS).await.unwrap();
        let one = db.container("a", "one").await.unwrap().unwrap();
        assert!(one.is_running(21 * MINUTE_MS - 1) && !one.is_running(21 * MINUTE_MS));
        assert!(!db.delete_container("b", "one").await.unwrap());
        assert_eq!(db.prune_containers(KEPT_MS + 1).await.unwrap(), 1);
        assert_eq!(db.containers("a").await.unwrap(), [one]);
    }

    #[tokio::test]
    async fn changed_files_keep_their_id_and_go_with_the_sandbox() {
        let (db, _dir) = temp_db().await;
        db.add_container(&container("one", 0)).await.unwrap();
        let files = [file("f1", "a.csv", 1), file("f2", "b.csv", 2)];
        assert_eq!(db.put_container_files(&files).await.unwrap(), files);
        let changed = db.put_container_files(&[file("f3", "a.csv", 9)]).await;
        assert_eq!(changed.unwrap(), [file("f1", "a.csv", 9)]);
        db.delete_container_file("f2").await.unwrap();
        assert_eq!(db.container_files("one").await.unwrap().len(), 1);
        db.lose_container("one").await.unwrap();
        assert_eq!(db.container_files("one").await.unwrap(), []);
        let one = db.container("a", "one").await.unwrap().unwrap();
        assert!(!one.is_running(1));
    }
}
