use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use std::path::PathBuf;

use crate::core::image::{
    DriverRevisionStatus, Image, ImageDriverRevision, ImageFormat, ImageKind, OsType,
};

#[derive(sqlx::FromRow)]
pub(crate) struct ImageStorageRecovery {
    pub dataset: String,
    pub image_id: String,
    pub old_dataset: Option<String>,
    pub old_os: Option<String>,
}

#[derive(Clone)]
pub struct ImageRepository {
    pool: SqlitePool,
}

type ImageRow = (
    String,         // id
    String,         // name
    String,         // kind
    String,         // os_type
    i64,            // size_gb
    String,         // path
    String,         // format
    String,         // status
    Option<String>, // description
    Option<String>, // parent_id
    Option<String>, // source_snapshot
    Option<String>, // checksum
    i64,            // is_default
    String,         // created_at
    String,         // updated_at
);

/// Column list matching [`ImageRow`], shared by every image lookup.
macro_rules! image_columns {
    () => {
        "id, name, kind, os_type, size_gb, path, format, status, description, \
         parent_id, source_snapshot, checksum, is_default, created_at, updated_at"
    };
}

type DriverRevisionRow = (
    String,         // id
    String,         // source_image_id
    String,         // source_snapshot
    Option<String>, // revision_image_id
    String,         // driver_package_ids (JSON)
    String,         // driver_set_hash
    String,         // status
    String,         // created_at
    String,         // updated_at
);

/// Column list matching [`DriverRevisionRow`].
macro_rules! revision_columns {
    () => {
        "id, source_image_id, source_snapshot, revision_image_id, driver_package_ids, \
         driver_set_hash, status, created_at, updated_at"
    };
}

impl ImageRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn list(&self) -> Result<Vec<Image>> {
        let rows = sqlx::query_as::<_, ImageRow>(concat!(
            "SELECT ",
            image_columns!(),
            " FROM images ORDER BY name"
        ))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(Self::map_row).collect()
    }

    pub async fn get(&self, id_or_name: &str) -> Result<Option<Image>> {
        let row = sqlx::query_as::<_, ImageRow>(concat!(
            "SELECT ",
            image_columns!(),
            " FROM images WHERE id = ? OR name = ? LIMIT 1"
        ))
        .bind(id_or_name)
        .bind(id_or_name)
        .fetch_optional(&self.pool)
        .await?;

        row.map(Self::map_row).transpose()
    }

    pub async fn insert(&self, image: &Image) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO images (
                id,
                name,
                kind,
                os_type,
                size_gb,
                path,
                format,
                status,
                description,
                parent_id,
                source_snapshot,
                checksum,
                is_default,
                created_at,
                updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&image.id)
        .bind(&image.name)
        // ImageKind -> SQLite TEXT
        .bind(image.kind.to_string())
        .bind(image.os_type.to_string())
        .bind(image.size_gb as i64)
        .bind(image.path.to_string_lossy().to_string())
        .bind(image.format.to_string())
        .bind(&image.status)
        .bind(&image.description)
        .bind(&image.parent_id)
        .bind(&image.source_snapshot)
        .bind(&image.checksum)
        .bind(if image.is_default { 1_i64 } else { 0_i64 })
        .bind(image.created_at.to_rfc3339())
        .bind(image.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn update(&self, image: &Image, expected: DateTime<Utc>) -> Result<()> {
        // Preserve the exact SQLite value for compare-and-swap, including
        // timestamps written by older releases in UTC without an offset.
        let stored: String = sqlx::query_scalar("SELECT updated_at FROM images WHERE id = ?")
            .bind(&image.id)
            .fetch_one(&self.pool)
            .await?;
        anyhow::ensure!(
            parse_image_datetime(&stored)? == expected,
            "image changed during update"
        );
        let result = sqlx::query(
            r#"
            UPDATE images
            SET
                name = ?,
                kind = ?,
                os_type = ?,
                size_gb = ?,
                path = ?,
                format = ?,
                status = ?,
                description = ?,
                parent_id = ?,
                source_snapshot = ?,
                checksum = ?,
                updated_at = ?
            WHERE id = ? AND updated_at = ?
            "#,
        )
        .bind(&image.name)
        // ImageKind -> SQLite TEXT
        .bind(image.kind.to_string())
        .bind(image.os_type.to_string())
        .bind(image.size_gb as i64)
        .bind(image.path.to_string_lossy().to_string())
        .bind(image.format.to_string())
        .bind(&image.status)
        .bind(&image.description)
        .bind(&image.parent_id)
        .bind(&image.source_snapshot)
        .bind(&image.checksum)
        .bind(image.updated_at.to_rfc3339())
        .bind(&image.id)
        .bind(stored)
        .execute(&self.pool)
        .await?;

        anyhow::ensure!(
            result.rows_affected() == 1,
            "image changed or disappeared during update"
        );
        Ok(())
    }

    pub(crate) async fn reserve_rename(
        &self,
        image: &Image,
        destination: &str,
        restore_os: bool,
    ) -> Result<()> {
        let result = sqlx::query(
            "INSERT INTO image_storage_recovery (dataset, image_id, old_dataset, old_os)
             SELECT ?1, ?2, ?3, ?4
             WHERE NOT EXISTS (
                 SELECT 1 FROM clients
                 WHERE master IN (?1, ?3) OR writeback IN (?1, ?3)
                    OR block_device IN ('/dev/zvol/' || ?1, '/dev/zvol/' || ?3)
                    OR substr(snapshot, 1, length(?3) + 1) = ?3 || '@'
                    OR substr(snapshot, 1, length(?1) + 1) = ?1 || '@'
             ) AND NOT EXISTS (SELECT 1 FROM images WHERE parent_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM image_storage_recovery WHERE dataset = ?3 OR old_dataset = ?1)"
        )
        .bind(destination)
        .bind(&image.id)
        .bind(&image.name)
        .bind(restore_os.then(|| image.os_type.as_str()))
        .execute(&self.pool)
        .await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "image has boot assignments, dependent images, or pending recovery"
        );
        Ok(())
    }

    pub(crate) async fn reserve_image_volume(&self, dataset: &str, image_id: &str) -> Result<()> {
        let result = sqlx::query(
            "INSERT INTO image_storage_recovery (dataset, image_id)
             SELECT ?1, ?2 WHERE NOT EXISTS (
                 SELECT 1 FROM image_storage_recovery WHERE old_dataset = ?1
             )
             ON CONFLICT(dataset) DO UPDATE SET image_id = excluded.image_id
             WHERE image_storage_recovery.old_dataset IS NULL",
        )
        .bind(dataset)
        .bind(image_id)
        .execute(&self.pool)
        .await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "dataset has pending rename recovery"
        );
        Ok(())
    }

    pub(crate) async fn image_storage_recovery(&self) -> Result<Vec<ImageStorageRecovery>> {
        Ok(sqlx::query_as(
            "SELECT dataset, image_id, old_dataset, old_os FROM image_storage_recovery",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub(crate) async fn clear_storage_recovery(&self, dataset: &str) -> Result<()> {
        sqlx::query("DELETE FROM image_storage_recovery WHERE dataset = ?")
            .bind(dataset)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Record a verified boot. `published_id` is the draft itself, which becomes
    /// ready, or the source image an adaptation adds the draft to during cleanup.
    pub async fn publish_verified_draft(
        &self,
        session: &crate::persistence::repositories::installation::InstallationSession,
        draft_id: &str,
        published_id: &str,
        result: &serde_json::Value,
        message: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let now = Utc::now().to_rfc3339();
        let publishable = if published_id == draft_id {
            sqlx::query("UPDATE images SET status='ready',description='Published after verified normal boot',updated_at=? WHERE id=? AND status='draft'")
                .bind(&now).bind(draft_id).execute(&mut *tx).await?.rows_affected() == 1
        } else {
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM images WHERE id=? AND status='draft') AND EXISTS(SELECT 1 FROM images WHERE id=? AND status='ready')")
                .bind(draft_id).bind(published_id).fetch_one(&mut *tx).await?
        };
        if !publishable {
            anyhow::bail!("verified draft is no longer publishable");
        }
        let updated = sqlx::query("UPDATE installation_sessions SET state='published',published_image_id=?,progress=100,phase_deadline=NULL,updated_at=?,config_json=json_set(config_json,'$.verified_boots',json_insert(COALESCE(json_extract(config_json,'$.verified_boots'),'[]'),'$[#]',json(?))) WHERE id=? AND kind='factory' AND legacy=0 AND closed_at IS NULL AND state='verifying' AND verification_target_iqn=? AND attempt=? AND draft_image_id=? AND COALESCE(json_array_length(config_json,'$.verified_boots'),0)=COALESCE(json_array_length(config_json,'$.regression_clients'),0)")
            .bind(published_id).bind(&now).bind(result.to_string()).bind(&session.id).bind(&session.verification_target_iqn).bind(session.attempt).bind(draft_id).execute(&mut *tx).await?.rows_affected();
        if updated != 1 {
            anyhow::bail!("verification attempt is no longer current");
        }
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'published',100,?,'verification',?)")
            .bind(&session.id).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Publish a draft that has become the disk of its verified first boot, with
    /// its snapshot. The caller has confirmed that the old draft is destroyed.
    pub(crate) async fn publish_first_boot(
        &self,
        session_id: &str,
        draft_id: &str,
        snapshot: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let now = Utc::now().to_rfc3339();
        let image = sqlx::query("UPDATE images SET status='ready',description='Published after verified normal boot',updated_at=? WHERE id=? AND status='draft'")
            .bind(&now).bind(draft_id).execute(&mut *tx).await?.rows_affected();
        let release = sqlx::query("UPDATE images SET status='ready',updated_at=? WHERE parent_id=? AND kind='snapshot' AND name=?")
            .bind(&now).bind(draft_id).bind(snapshot).execute(&mut *tx).await?.rows_affected();
        let session = sqlx::query("UPDATE installation_sessions SET state='published',published_image_id=?1,progress=100,error=NULL,first_boot_state=NULL,retired_volume=NULL,retired_volume_guid=NULL,updated_at=?2 WHERE id=?3 AND draft_image_id=?1 AND state='saving' AND first_boot_state='discarding' AND verification_image_id IS NULL AND closed_at IS NULL")
            .bind(draft_id).bind(&now).bind(session_id).execute(&mut *tx).await?.rows_affected();
        anyhow::ensure!(
            (image, release, session) == (1, 1, 1),
            "verified draft is no longer publishable"
        );
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'published',100,'The image is the disk that finished its first boot','server',?)")
            .bind(session_id).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replaced draft volumes that open sessions still have to destroy.
    pub(crate) async fn retired_volumes(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT retired_volume FROM installation_sessions WHERE closed_at IS NULL AND retired_volume IS NOT NULL")
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn delete(&self, id: &str) -> Result<bool> {
        let (transaction, deleted) = self.begin_delete(id, false, &[]).await?;
        transaction.commit().await?;
        Ok(deleted)
    }

    pub async fn has_non_snapshot_children(&self, image_id: &str) -> Result<bool> {
        let exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM images WHERE parent_id = ? AND kind != 'snapshot')",
        )
        .bind(image_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(exists != 0)
    }

    pub(crate) async fn has_super_master_reservation(&self, image_id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM super_master_reservations WHERE prior_image_id = ?)",
        )
        .bind(image_id)
        .fetch_one(&self.pool)
        .await?)
    }

    pub(crate) async fn super_reserves_dataset(&self, dataset: &str) -> Result<bool> {
        let dataset = dataset
            .split_once('@')
            .map_or(dataset, |(parent, _)| parent);
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM super_master_reservations
             WHERE dataset = ?1 OR working_clone = ?1 OR substr(dataset, 1, length(?1) + 1) = ?1 || '/')",
        )
        .bind(dataset)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn assigned_client_targets(&self, image_name: &str) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT target_iqn FROM clients WHERE master = ? AND target_iqn IS NOT NULL AND target_iqn != ''",
        )
        .bind(image_name)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Client names whose saved boot assignment names one of `snapshot_names`.
    pub async fn clients_assigned_to_snapshots(
        &self,
        master_name: &str,
        snapshot_names: &[String],
    ) -> Result<Vec<String>> {
        if snapshot_names.is_empty() {
            return Ok(Vec::new());
        }
        let mut query =
            sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT name FROM clients WHERE snapshot IN (");
        let mut separated = query.separated(", ");
        for name in snapshot_names {
            separated.push_bind(format!("{}@{}", master_name, name));
        }
        query.push(") ORDER BY name");
        Ok(query.build_query_scalar().fetch_all(&self.pool).await?)
    }

    #[cfg(test)]
    pub(crate) fn test_pool(&self) -> &sqlx::SqlitePool {
        &self.pool
    }

    pub async fn has_pending_installation(&self, image_id: &str) -> Result<bool> {
        let exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM installation_sessions WHERE closed_at IS NULL AND ? IN (draft_image_id, verification_image_id, published_image_id))",
        )
        .bind(image_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(exists != 0)
    }

    pub async fn begin_delete_snapshots(
        &self,
        ids: &[String],
    ) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        let mut transaction = self.pool.begin().await?;
        for id in ids {
            sqlx::query("UPDATE windows_revision_boot_tests SET candidate_image_id = NULL WHERE candidate_image_id = ?")
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            // A prepared driver revision is this one snapshot of its image, so
            // removing it lets a later assignment build the revision again.
            sqlx::query(
                "UPDATE windows_image_driver_revisions SET status = 'failed', revision_image_id = NULL, updated_at = ?1
                 WHERE EXISTS (SELECT 1 FROM images AS snapshot WHERE snapshot.id = ?2
                     AND snapshot.parent_id = windows_image_driver_revisions.revision_image_id
                     AND snapshot.name = 'serviced-' || replace(windows_image_driver_revisions.id, '-', ''))",
            )
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(&mut *transaction)
            .await?;
            sqlx::query("DELETE FROM images WHERE id = ?")
                .bind(id)
                .execute(&mut *transaction)
                .await?;
        }
        Ok(transaction)
    }

    /// Stage metadata removal before destroying storage. Keep the transaction open
    /// until storage succeeds so constraints cannot fail after destructive work.
    /// Dropping it on failure restores the image and its boot-test references.
    /// `stale_children` are dependants whose storage is already gone; they are
    /// removed in the same transaction as their parent.
    pub async fn begin_delete(
        &self,
        id: &str,
        prune_missing_storage_revisions: bool,
        stale_children: &[String],
    ) -> Result<(sqlx::Transaction<'static, sqlx::Sqlite>, bool)> {
        let mut transaction = self.pool.begin().await?;
        for child in stale_children {
            Self::delete_in_transaction(&mut transaction, child, true).await?;
        }
        let deleted =
            Self::delete_in_transaction(&mut transaction, id, prune_missing_storage_revisions)
                .await?;
        Ok((transaction, deleted))
    }

    /// Release a published session's cleanup reference in the same transaction
    /// as image removal, so a failed destroy leaves the retry reference intact.
    pub(crate) async fn begin_published_cleanup_delete(
        &self,
        session_id: &str,
        image_id: &str,
        missing: bool,
    ) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        let mut transaction = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE installation_sessions
             SET verification_image_id = CASE WHEN verification_image_id = ?2 THEN NULL ELSE verification_image_id END,
                 draft_image_id = CASE WHEN draft_image_id = ?2 THEN NULL ELSE draft_image_id END
             WHERE id = ?1 AND closed_at IS NULL
               AND (state = 'published'
                    OR (first_boot_state = 'adopting' AND draft_image_id IS NOT ?2))
               AND published_image_id IS NOT ?2
               AND (verification_image_id = ?2 OR draft_image_id = ?2)",
        )
        .bind(session_id)
        .bind(image_id)
        .execute(&mut *transaction)
        .await?;
        anyhow::ensure!(
            changed.rows_affected() == 1,
            "published cleanup image reference changed"
        );
        Self::delete_in_transaction(&mut transaction, image_id, missing).await?;
        Ok(transaction)
    }

    async fn delete_in_transaction(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        id: &str,
        prune_missing_storage_revisions: bool,
    ) -> Result<bool> {
        if !prune_missing_storage_revisions {
            let image: Option<(String, String, Option<String>)> =
                sqlx::query_as("SELECT i.kind, i.name, i.parent_id FROM images i WHERE i.id = ?")
                    .bind(id)
                    .fetch_optional(&mut **transaction)
                    .await?;

            if let Some((kind, name, parent_id)) = image {
                if kind == "snapshot" {
                    let parent_id = parent_id.context("snapshot has no parent image")?;
                    let parent_name: Option<String> =
                        sqlx::query_scalar("SELECT name FROM images WHERE id = ?")
                            .bind(&parent_id)
                            .fetch_optional(&mut **transaction)
                            .await?;
                    let parent_name =
                        parent_name.context("snapshot parent image does not exist")?;
                    let full_name = format!("{parent_name}@{name}");

                    let assigned: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM clients WHERE snapshot = ? OR snapshot = ?",
                    )
                    .bind(&full_name)
                    .bind(&name)
                    .fetch_one(&mut **transaction)
                    .await?;
                    anyhow::ensure!(
                        assigned == 0,
                        "cannot delete image: snapshot is a client's assigned boot snapshot"
                    );

                    let clones: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM images WHERE source_snapshot = ? OR source_snapshot = ?",
                    )
                    .bind(&full_name)
                    .bind(&name)
                    .fetch_one(&mut **transaction)
                    .await?;
                    anyhow::ensure!(
                        clones == 0,
                        "cannot delete image: a managed clone was created from this snapshot"
                    );

                    let spares: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM client_writeback_spares WHERE source_snapshot = ? OR source_snapshot = ?",
                    )
                    .bind(&full_name)
                    .bind(&name)
                    .fetch_one(&mut **transaction)
                    .await?;
                    anyhow::ensure!(
                        spares == 0,
                        "cannot delete image: a prewarmed writeback uses this snapshot"
                    );

                    let sessions: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM installation_sessions
                         WHERE closed_at IS NULL
                           AND (verification_snapshot = ? OR verification_snapshot = ?)
                           AND (draft_image_id IS NULL
                                OR draft_image_id != ?
                                OR verification_snapshot != ?)",
                    )
                    .bind(&full_name)
                    .bind(&name)
                    .bind(&parent_id)
                    .bind(&name)
                    .bind(&name)
                    .fetch_one(&mut **transaction)
                    .await?;
                    anyhow::ensure!(
                        sessions == 0,
                        "cannot delete image: an unfinished installation session owns this snapshot"
                    );

                    let supers: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM super_sessions
                         WHERE prior_snapshot = ? OR prior_snapshot = ?
                            OR working_origin_snapshot = ? OR working_origin_snapshot = ?",
                    )
                    .bind(&full_name)
                    .bind(&name)
                    .bind(&full_name)
                    .bind(&name)
                    .fetch_one(&mut **transaction)
                    .await?;
                    anyhow::ensure!(
                        supers == 0,
                        "cannot delete image: a Super session recovery record references this snapshot"
                    );
                } else {
                    let assigned: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM clients c
                         WHERE c.master = ? OR c.writeback = ?)",
                    )
                    .bind(&name)
                    .bind(&name)
                    .fetch_one(&mut **transaction)
                    .await?;
                    anyhow::ensure!(
                        !assigned,
                        "cannot delete image while clients are assigned to it"
                    );
                }
            }

            let in_use: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM windows_revision_boot_tests t
                 JOIN windows_image_driver_revisions r ON r.id = t.revision_id
                 WHERE t.status = 'candidate' AND (t.candidate_image_id = ?1 OR r.revision_image_id = ?1))
                 OR EXISTS(SELECT 1 FROM windows_image_driver_revisions
                           WHERE revision_image_id = ?1 AND status = 'preparing')",
            )
            .bind(id)
            .fetch_one(&mut **transaction)
            .await?;
            anyhow::ensure!(
                !in_use,
                "cannot delete image: driver preparation or a boot test is still active"
            );

            // A failed attempt without output or test history owns no storage.
            sqlx::query(
                "DELETE FROM windows_image_driver_revisions
                 WHERE source_image_id = ? AND status = 'failed' AND revision_image_id IS NULL
                 AND NOT EXISTS (SELECT 1 FROM windows_revision_boot_tests
                                 WHERE revision_id = windows_image_driver_revisions.id)",
            )
            .bind(id)
            .execute(&mut **transaction)
            .await?;
        }
        // Output IDs have no foreign key. Invalidate the cached result so a
        // subsequent adaptation can rebuild it instead of reusing a deleted disk.
        sqlx::query(
            "UPDATE windows_image_driver_revisions SET status = 'failed', revision_image_id = NULL, updated_at = ? WHERE revision_image_id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&mut **transaction)
        .await?;
        // Preserve historical test results when their candidate image is removed.
        sqlx::query("UPDATE windows_revision_boot_tests SET candidate_image_id = NULL WHERE candidate_image_id = ?")
            .bind(id)
            .execute(&mut **transaction)
            .await?;
        if prune_missing_storage_revisions {
            // The storage is already gone, so no revision can be built from or
            // tested on this image again. Detach candidates and drop revisions
            // whose source was this image; otherwise the FK keeps an unusable
            // record alive forever.
            sqlx::query(
                "DELETE FROM windows_revision_boot_tests WHERE revision_id IN (SELECT id FROM windows_image_driver_revisions WHERE source_image_id = ?)",
            )
            .bind(id)
            .execute(&mut **transaction)
            .await?;
            sqlx::query("DELETE FROM windows_image_driver_revisions WHERE source_image_id = ?")
                .bind(id)
                .execute(&mut **transaction)
                .await?;
            // If the underlying disk is gone, Super sessions that only exist to
            // reference it cannot be preserved; detach or drop them so the
            // metadata can be removed.
            sqlx::query("DELETE FROM super_sessions WHERE prior_image_id = ?")
                .bind(id)
                .execute(&mut **transaction)
                .await?;
        }
        let sessions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM super_sessions WHERE prior_image_id = ?")
                .bind(id)
                .fetch_one(&mut **transaction)
                .await?;
        let result = sqlx::query("DELETE FROM images WHERE id = ?")
            .bind(id)
            .execute(&mut **transaction)
            .await
            .map_err(|error| {
                if matches!(&error, sqlx::Error::Database(error) if error.is_foreign_key_violation()) {
                    if sessions > 0 {
                        anyhow::anyhow!(
                            "cannot delete image: {sessions} Super session(s) still reference it; save or discard them first"
                        )
                    } else {
                        anyhow::anyhow!("cannot delete image: required by driver revisions or super sessions")
                    }
                } else {
                    error.into()
                }
            })?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_default(&self, id: &str) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("UPDATE images SET is_default = 0")
            .execute(&mut *transaction)
            .await?;
        let result = sqlx::query(
            r#"
            UPDATE images
            SET
                is_default = 1,
                updated_at = ?
            WHERE id = ?
            "#,
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&mut *transaction)
        .await?;

        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(false);
        }

        transaction.commit().await?;
        Ok(true)
    }

    fn map_row(row: ImageRow) -> Result<Image> {
        let (
            id,
            name,
            kind,
            os_type,
            size_gb,
            path,
            format,
            status,
            description,
            parent_id,
            source_snapshot,
            checksum,
            is_default,
            created_at,
            updated_at,
        ) = row;

        let kind = kind
            .parse::<ImageKind>()
            .with_context(|| format!("invalid image kind '{}' for image '{}'", kind, name))?;

        let os_type = os_type
            .parse::<OsType>()
            .with_context(|| format!("invalid OS type '{}' for image '{}'", os_type, name))?;

        let format = format
            .parse::<ImageFormat>()
            .with_context(|| format!("invalid image format '{}' for image '{}'", format, name))?;

        let created_at = parse_image_datetime(&created_at)
            .with_context(|| format!("invalid created_at '{}' for image '{}'", created_at, name))?;

        let updated_at = parse_image_datetime(&updated_at)
            .with_context(|| format!("invalid updated_at '{}' for image '{}'", updated_at, name))?;

        Ok(Image {
            id,
            name,
            kind,
            os_type,
            size_gb: size_gb.max(0) as u64,
            path: PathBuf::from(path),
            format,
            status,
            description,
            parent_id,
            source_snapshot,
            checksum,
            is_default: is_default != 0,
            created_at,
            updated_at,
        })
    }

    /// Create a driver revision record; duplicate IDs are rejected by the PK.
    pub async fn insert_driver_revision(&self, revision: &ImageDriverRevision) -> Result<()> {
        use anyhow::Context;
        sqlx::query(
            r#"INSERT INTO windows_image_driver_revisions
            (id, source_image_id, source_snapshot, revision_image_id, driver_package_ids, driver_set_hash, status, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&revision.id)
        .bind(&revision.source_image_id)
        .bind(&revision.source_snapshot)
        .bind(&revision.revision_image_id)
        .bind(serde_json::to_string(&revision.driver_package_ids).context("failed to encode driver package list")?)
        .bind(&revision.driver_set_hash)
        .bind(revision.status.to_string())
        .bind(revision.created_at.to_rfc3339())
        .bind(revision.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await
        .with_context(|| format!("failed to insert driver revision '{}'", revision.id))?;
        Ok(())
    }

    pub async fn list_driver_revisions(
        &self,
        source_image_id: &str,
    ) -> Result<Vec<ImageDriverRevision>> {
        use anyhow::Context;
        let rows = sqlx::query_as::<_, DriverRevisionRow>(concat!(
            "SELECT ",
            revision_columns!(),
            " FROM windows_image_driver_revisions WHERE source_image_id = ? ORDER BY created_at"
        ))
        .bind(source_image_id)
        .fetch_all(&self.pool)
        .await
        .with_context(|| {
            format!("failed to list driver revisions for image '{source_image_id}'")
        })?;
        rows.into_iter().map(Self::map_revision_row).collect()
    }

    pub async fn find_driver_revision_by_hash(
        &self,
        source_image_id: &str,
        source_snapshot: &str,
        driver_set_hash: &str,
    ) -> Result<Option<ImageDriverRevision>> {
        use anyhow::Context;
        // Failed attempts never block a retry; only the live record matches.
        let row = sqlx::query_as::<_, DriverRevisionRow>(concat!(
            "SELECT ",
            revision_columns!(),
            " FROM windows_image_driver_revisions WHERE source_image_id = ? AND source_snapshot = ? AND driver_set_hash = ? AND status != 'failed' LIMIT 1"
        ))
        .bind(source_image_id)
        .bind(source_snapshot)
        .bind(driver_set_hash)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("failed to look up driver revision for image '{source_image_id}'"))?;
        row.map(Self::map_revision_row).transpose()
    }

    /// Transition a revision's lifecycle status; invalid transitions are rejected.
    pub async fn transition_driver_revision(
        &self,
        id: &str,
        next: DriverRevisionStatus,
        revision_image_id: Option<&str>,
    ) -> Result<ImageDriverRevision> {
        let row = sqlx::query_as::<_, DriverRevisionRow>(concat!(
            "SELECT ",
            revision_columns!(),
            " FROM windows_image_driver_revisions WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("driver revision '{}' not found", id))?;
        let mut revision = Self::map_revision_row(row)?;
        if !revision.can_transition(next) {
            anyhow::bail!(
                "invalid driver revision transition from '{}' to '{}'",
                revision.status,
                next
            );
        }
        let previous = revision.status;
        revision.status = next;
        if let Some(image_id) = revision_image_id {
            revision.revision_image_id = Some(image_id.to_string());
        }
        revision.updated_at = Utc::now();
        self.store_revision_transition(&revision, previous).await?;
        Ok(revision)
    }

    /// Write `revision`'s new status only if the stored status is still
    /// `previous`, so a concurrent transition (for example startup recovery
    /// failing the build) is never overwritten by a stale read.
    async fn store_revision_transition(
        &self,
        revision: &ImageDriverRevision,
        previous: DriverRevisionStatus,
    ) -> Result<()> {
        let updated = sqlx::query(
            "UPDATE windows_image_driver_revisions SET status = ?, revision_image_id = ?, updated_at = ? WHERE id = ? AND status = ?",
        )
        .bind(revision.status.to_string())
        .bind(&revision.revision_image_id)
        .bind(revision.updated_at.to_rfc3339())
        .bind(&revision.id)
        .bind(previous.to_string())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            anyhow::bail!(
                "driver revision '{}' changed from '{}' before it could move to '{}'",
                revision.id,
                previous,
                revision.status
            );
        }
        Ok(())
    }

    fn map_revision_row(row: DriverRevisionRow) -> Result<ImageDriverRevision> {
        let (
            id,
            source_image_id,
            source_snapshot,
            revision_image_id,
            package_ids,
            hash,
            status,
            created_at,
            updated_at,
        ) = row;
        Ok(ImageDriverRevision {
            id,
            source_image_id,
            source_snapshot,
            revision_image_id,
            driver_package_ids: serde_json::from_str(&package_ids)
                .context("invalid driver package list")?,
            driver_set_hash: hash,
            status: status.parse::<DriverRevisionStatus>()?,
            created_at: parse_image_datetime(&created_at)?,
            updated_at: parse_image_datetime(&updated_at)?,
        })
    }
}

fn parse_image_datetime(value: &str) -> Result<DateTime<Utc>> {
    if let Ok(value) = DateTime::parse_from_rfc3339(value) {
        return Ok(value.with_timezone(&Utc));
    }
    if let Ok(value) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S") {
        return Ok(value.and_utc());
    }
    anyhow::bail!("invalid stored datetime: {value}")
}

pub(crate) async fn default_image_location(
    pool: &SqlitePool,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT name, path FROM images WHERE is_default = 1 LIMIT 1")
        .fetch_optional(pool)
        .await
}

/// Counts public masters, excluding drafts and verification candidates.
pub(crate) async fn count_available_images(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM images WHERE kind = 'master' AND status NOT IN ('draft', 'verifying')",
    )
    .fetch_one(pool)
    .await
}

pub(crate) async fn stored_os_type(
    pool: &SqlitePool,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT os_type FROM images WHERE name = ? OR id = ? LIMIT 1")
        .bind(name)
        .bind(name)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn stored_image_status(
    pool: &SqlitePool,
    id_or_name: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT status FROM images WHERE id=? OR name=? LIMIT 1")
        .bind(id_or_name)
        .bind(id_or_name)
        .fetch_optional(pool)
        .await
}

/// A revision's own servicing snapshot is named after it. An image published for
/// one revision may instead hold a single snapshot named after its build job; an
/// image that revisions add to holds one per revision, so only the name counts.
macro_rules! revision_snapshots {
    ($status:literal) => {
        concat!(
            "SELECT image.name, snapshot.name FROM windows_image_driver_revisions AS revision
             JOIN images AS image ON image.id = revision.revision_image_id
             JOIN images AS snapshot ON snapshot.parent_id = image.id AND snapshot.kind = 'snapshot'
                 AND snapshot.status = 'ready' AND snapshot.name LIKE 'serviced-%'
             WHERE revision.id = ? AND image.status = 'ready' AND ",
            $status,
            " AND (snapshot.name = 'serviced-' || replace(revision.id, '-', '')
                 OR (image.id != revision.source_image_id AND NOT EXISTS (
                     SELECT 1 FROM windows_image_driver_revisions AS other
                     WHERE snapshot.name = 'serviced-' || replace(other.id, '-', ''))))
             LIMIT 2"
        )
    };
}

/// Snapshots of a prepared revision that a later assignment can reuse.
pub(crate) async fn prepared_windows_snapshots(
    pool: &SqlitePool,
    revision_id: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(revision_snapshots!(
        "revision.status IN ('awaiting-test', 'ready')"
    ))
    .bind(revision_id)
    .fetch_all(pool)
    .await
}

/// Snapshots of a revision that is waiting for its boot test.
pub(crate) async fn candidate_windows_snapshots(
    pool: &SqlitePool,
    revision_id: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(revision_snapshots!("revision.status = 'awaiting-test'"))
        .bind(revision_id)
        .fetch_all(pool)
        .await
}

pub(crate) async fn revision_package_ids(
    pool: &SqlitePool,
    revision_id: &str,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT driver_package_ids FROM windows_image_driver_revisions WHERE id = ?")
        .bind(revision_id)
        .fetch_one(pool)
        .await
}

pub(crate) async fn active_revision_test(
    pool: &SqlitePool,
    revision_id: &str,
) -> Result<Option<(String, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT test_client_id, expected_nic_id, candidate_snapshot FROM windows_revision_boot_tests WHERE revision_id = ? AND status = 'candidate'",
    )
    .bind(revision_id)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn is_ready_non_snapshot(
    pool: &SqlitePool,
    id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM images WHERE id = ? AND status = 'ready' AND kind <> 'snapshot')",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

pub(crate) async fn ssh_settings(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT username, password IS NOT NULL AS password_configured FROM image_ssh_credentials WHERE image_id = ?",
    )
    .bind(id)
.fetch_optional(pool)
    .await
}

pub(crate) async fn delete_ssh_credentials(
    pool: &SqlitePool,
    id: &str,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("DELETE FROM image_ssh_credentials WHERE image_id = ?")
        .bind(id)
        .execute(pool)
        .await
}

pub(crate) async fn upsert_ssh_credentials(
    pool: &SqlitePool,
    id: &str,
    username: &str,
    password: Option<&str>,
    clear_password: bool,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO image_ssh_credentials (image_id, username, password) VALUES (?, ?, ?)
         ON CONFLICT(image_id) DO UPDATE SET username = excluded.username,
         password = CASE WHEN ? OR excluded.username <> image_ssh_credentials.username THEN excluded.password
                         ELSE COALESCE(excluded.password, image_ssh_credentials.password) END",
    )
    .bind(id)
.bind(username)
.bind(password)
.bind(clear_password)
.execute(pool)
    .await
}

pub(crate) async fn power_ssh_credentials(
    pool: &SqlitePool,
    master: &str,
    os: &str,
    include_password: bool,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.username, CASE WHEN ? THEN c.password END
             FROM image_ssh_credentials c JOIN images i ON c.image_id = i.id
             WHERE (i.id = ? OR i.name = ?) AND i.os_type = ? AND i.status = 'ready'
             ORDER BY i.id = ? DESC LIMIT 1",
    )
    .bind(include_password)
    .bind(master)
    .bind(master)
    .bind(os)
    .bind(master)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn revision_boot_tests(
    pool: &SqlitePool,
    revision_id: &str,
) -> Result<Vec<RevisionBootTestRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT id, revision_id, test_client_id, expected_nic_id, candidate_image_id, candidate_snapshot, status,
        reported_revision, reported_nic_id, result_at, created_at
        FROM windows_revision_boot_tests WHERE revision_id = ? ORDER BY created_at"#,
    )
    .bind(revision_id)
    .fetch_all(pool)
    .await
}

pub(crate) type RevisionBootTestRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

#[cfg(test)]
mod delete_missing_storage_tests {
    use super::*;
    use crate::core::image::{
        DriverRevisionStatus, Image, ImageDriverRevision, ImageFormat, ImageKind, OsType,
    };

    async fn pool() -> sqlx::SqlitePool {
        let pool = crate::test_support::migrated_memory_pool().await;
        pool
    }

    async fn insert_image(repo: &ImageRepository, id: &str, name: &str) {
        let now = Utc::now();
        repo.insert(&Image {
            id: id.into(),
            name: name.into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: format!("/dev/zvol/{name}").into(),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn deleting_adapted_image_releases_only_unused_revisions_atomically() {
        let pool = pool().await;
        let repo = ImageRepository::new(pool.clone());
        insert_image(&repo, "base", "pool/base").await;
        insert_image(&repo, "adapt", "pool/adapt").await;
        sqlx::query("INSERT INTO windows_image_driver_revisions
            (id, source_image_id, source_snapshot, revision_image_id, driver_set_hash, status, created_at, updated_at) VALUES
            ('output','base','snap','adapt','hash','awaiting-test','2026-10-12T00:00:00Z','2026-10-12T00:00:00Z'),
            ('retry','adapt','snap',NULL,'hash','failed','2026-10-12T00:00:00Z','2026-10-12T00:00:00Z')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO windows_revision_boot_tests
            (id,revision_id,test_client_id,expected_nic_id,candidate_image_id,candidate_snapshot,status,created_at)
            VALUES ('test','output','pc','nic','adapt','snap','candidate','')")
            .execute(&pool).await.unwrap();
        assert!(repo
            .delete("adapt")
            .await
            .unwrap_err()
            .to_string()
            .contains("boot test"));
        sqlx::query("UPDATE windows_revision_boot_tests SET status='failed'")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO clients(id,name,mac,ip,master,created_at,updated_at)
            VALUES ('pc','pc','02:00:00:00:00:01','192.0.2.2','pool/adapt','','')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(repo
            .delete("adapt")
            .await
            .unwrap_err()
            .to_string()
            .contains("clients are assigned"));
        sqlx::query("UPDATE clients SET master='pool/base'")
            .execute(&pool)
            .await
            .unwrap();

        let (tx, _) = repo.begin_delete("adapt", false, &[]).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(repo.list_driver_revisions("adapt").await.unwrap().len(), 1);
        assert_eq!(
            repo.list_driver_revisions("base").await.unwrap()[0]
                .revision_image_id
                .as_deref(),
            Some("adapt")
        );

        assert!(repo.delete("adapt").await.unwrap());
        assert!(repo
            .list_driver_revisions("adapt")
            .await
            .unwrap()
            .is_empty());
        let revisions = repo.list_driver_revisions("base").await.unwrap();
        assert_eq!(revisions[0].status, DriverRevisionStatus::Failed);
        assert!(revisions[0].revision_image_id.is_none());
        let test: (String, Option<String>) = sqlx::query_as(
            "SELECT status,candidate_image_id FROM windows_revision_boot_tests WHERE id='test'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(test, ("failed".into(), None));
    }

    #[tokio::test]
    async fn image_with_missing_storage_drops_its_driver_revisions() {
        let pool = pool().await;
        let repo = ImageRepository::new(pool.clone());
        insert_image(&repo, "img", "pool/image-disk/windows").await;
        let now = Utc::now();
        repo.insert_driver_revision(&ImageDriverRevision {
            id: "rev".into(),
            source_image_id: "img".into(),
            source_snapshot: "installed".into(),
            revision_image_id: None,
            driver_package_ids: vec!["pkg-a".into()],
            driver_set_hash: "hash".into(),
            status: DriverRevisionStatus::AwaitingTest,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // While storage exists the reference must still block the delete.
        assert!(repo.begin_delete("img", false, &[]).await.is_err());

        let (transaction, deleted) = repo.begin_delete("img", true, &[]).await.unwrap();
        assert!(deleted);
        transaction.commit().await.unwrap();
        assert!(repo.get("img").await.unwrap().is_none());
        assert!(repo.list_driver_revisions("img").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn snapshot_delete_refuses_every_durable_owner_without_a_live_clone() {
        let pool = pool().await;
        let repo = ImageRepository::new(pool.clone());
        insert_image(&repo, "master", "pool/image").await;
        let now = Utc::now();
        repo.insert(&Image {
            id: "snap".into(),
            name: "stable".into(),
            kind: ImageKind::Snapshot,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/pool/image".into(),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: Some("master".into()),
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO clients(id,name,mac,ip,master,created_at,updated_at)
             VALUES ('pc','pc','02:00:00:00:00:01','192.0.2.2','pool/image','','')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // A client boot assignment names the snapshot even though no ZFS clone
        // or metadata clone record exists.
        sqlx::query("UPDATE clients SET snapshot='pool/image@stable'")
            .execute(&pool)
            .await
            .unwrap();
        let error = repo.begin_delete("snap", false, &[]).await.err().unwrap();
        assert!(error.to_string().contains("assigned"), "{error:#}");
        assert!(repo.get("snap").await.unwrap().is_some());

        sqlx::query("UPDATE clients SET snapshot=NULL")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO client_writeback_spares
             (client_id,dataset,source_snapshot,fingerprint,status,created_at,retry_after)
             VALUES ('pc','pool/clients/pc-spare','pool/image@stable','fp','ready',0,0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let error = repo.begin_delete("snap", false, &[]).await.err().unwrap();
        assert!(error.to_string().contains("prewarmed"), "{error:#}");
        sqlx::query("DELETE FROM client_writeback_spares")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO installation_sessions
             (id,client_id,kind,recipe,source_ip,firmware,verification_snapshot,state,created_at,updated_at)
             VALUES ('session','pc','factory','windows','192.0.2.10','uefi','stable','saving','now','now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let error = repo.begin_delete("snap", false, &[]).await.err().unwrap();
        assert!(
            error.to_string().contains("installation session"),
            "{error:#}"
        );
        sqlx::query("DELETE FROM installation_sessions")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO super_sessions
             (id,client_id,prior_image_id,prior_snapshot,working_clone,state,created_at,updated_at)
             VALUES ('super','pc','master','pool/image@stable','pool/super-clone','active','now','now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let error = repo.begin_delete("snap", false, &[]).await.err().unwrap();
        assert!(error.to_string().contains("Super session"), "{error:#}");
        sqlx::query("DELETE FROM super_sessions")
            .execute(&pool)
            .await
            .unwrap();

        // A managed clone record keeps only the bare snapshot name.
        sqlx::query(
            "INSERT INTO images
             (id,name,kind,os_type,size_gb,path,format,status,parent_id,source_snapshot,created_at,updated_at)
             VALUES ('clone','pool/clone','clone','windows',50,'','raw','ready','master','stable','now','now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let error = repo.begin_delete("snap", false, &[]).await.err().unwrap();
        assert!(error.to_string().contains("managed clone"), "{error:#}");
        assert!(repo.get("snap").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_stale_transition_never_overwrites_a_concurrent_status_change() {
        let pool = pool().await;
        let repo = ImageRepository::new(pool.clone());
        insert_image(&repo, "base", "pool/base").await;
        sqlx::query("INSERT INTO windows_image_driver_revisions
            (id, source_image_id, source_snapshot, driver_set_hash, status, created_at, updated_at)
            VALUES ('rev','base','snap','hash','preparing','2026-10-12T00:00:00Z','2026-10-12T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        let mut stale = repo.list_driver_revisions("base").await.unwrap().remove(0);
        assert_eq!(stale.status, DriverRevisionStatus::Preparing);

        // Startup recovery fails the build after the caller read it.
        sqlx::query("UPDATE windows_image_driver_revisions SET status = 'failed'")
            .execute(&pool)
            .await
            .unwrap();
        stale.status = DriverRevisionStatus::AwaitingTest;
        stale.revision_image_id = Some("published".into());

        let error = repo
            .store_revision_transition(&stale, DriverRevisionStatus::Preparing)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("changed from 'preparing'"));
        let stored = repo.list_driver_revisions("base").await.unwrap().remove(0);
        assert_eq!(stored.status, DriverRevisionStatus::Failed);
        assert_eq!(stored.revision_image_id, None);
        assert!(repo
            .transition_driver_revision("rev", DriverRevisionStatus::AwaitingTest, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn an_image_holds_one_prepared_snapshot_per_revision() {
        let pool = pool().await;
        let repo = ImageRepository::new(pool.clone());
        insert_image(&repo, "base", "pool/base").await;
        for id in ["rev-a", "rev-b"] {
            sqlx::query("INSERT INTO windows_image_driver_revisions (id, source_image_id, source_snapshot, revision_image_id, driver_set_hash, status, created_at, updated_at) VALUES (?1, 'base', 'snap', 'base', ?1, 'awaiting-test', '2026-10-12T00:00:00Z', '2026-10-12T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at) VALUES (?1, 'serviced-' || replace(?1, '-', ''), 'snapshot', 'windows', 50, '', 'raw', 'ready', 'base', '2026-10-12T00:00:00Z', '2026-10-12T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let own = vec![("pool/base".to_owned(), "serviced-reva".to_owned())];
        assert_eq!(
            prepared_windows_snapshots(&pool, "rev-a").await.unwrap(),
            own
        );

        // Removing one snapshot retires its revision and no other.
        repo.begin_delete_snapshots(&["rev-a".into()])
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();

        let revisions = repo.list_driver_revisions("base").await.unwrap();
        let status = |id: &str| revisions.iter().find(|r| r.id == id).unwrap().status;
        assert_eq!(status("rev-a"), DriverRevisionStatus::Failed);
        assert_eq!(status("rev-b"), DriverRevisionStatus::AwaitingTest);
    }
}
