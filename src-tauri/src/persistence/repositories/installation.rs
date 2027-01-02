//! Durable installation ownership and append-only progress. Tokens never serialize in management responses.
use anyhow::{bail, Result};
use chrono::Utc;
use serde::Serialize;
use sqlx::{FromRow, SqlitePool};

#[derive(Clone, FromRow, Serialize, Default)]
pub struct InstallationSession {
    pub id: String,
    pub client_id: String,
    pub kind: String,
    pub recipe: String,
    pub media_id: Option<String>,
    pub media_checksum: Option<String>,
    /// What the session publishes: an image name, or `image@snapshot` for an
    /// adaptation that adds to its source image.
    pub image_name: Option<String>,
    pub draft_image_id: Option<String>,
    pub size_gb: Option<i64>,
    pub expected_bytes: Option<i64>,
    #[serde(skip)]
    pub prior_master: Option<String>,
    #[serde(skip)]
    pub prior_snapshot: Option<String>,
    #[serde(skip)]
    pub target_iqn: String,
    #[serde(skip)]
    pub source_ip: String,
    pub firmware: String,
    #[serde(skip)]
    pub verification_target_iqn: Option<String>,
    pub verification_image_id: Option<String>,
    #[serde(skip)]
    pub verification_snapshot: Option<String>,
    pub attempt: i64,
    pub published_image_id: Option<String>,
    /// Set while a verified first boot replaces the draft: `shutting_down`,
    /// `adopting` or `discarding`. The image stays a private draft meanwhile.
    pub first_boot_state: Option<String>,
    /// The replaced draft volume, which still holds the answer file.
    #[serde(skip)]
    pub retired_volume: Option<String>,
    #[serde(skip)]
    pub retired_volume_guid: Option<String>,
    pub assign_on_ready: bool,
    pub assignment_state: String,
    pub assignment_error: Option<String>,
    pub phase_deadline: Option<String>,
    pub cleanup_state: String,
    pub legacy: bool,
    pub closed_at: Option<String>,
    #[serde(skip)]
    pub token: String,
    #[serde(skip)]
    pub config_json: String,
    pub state: String,
    pub progress: i64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip)]
    pub image_id: String,
    #[serde(skip)]
    pub master: String,
    #[serde(skip)]
    pub expires_at: String,
}

impl InstallationSession {
    pub fn super_owner(&self) -> Result<Option<String>> {
        let config: serde_json::Value = serde_json::from_str(&self.config_json)?;
        Ok(config["super_client_id"].as_str().map(str::to_owned))
    }

    pub fn verification_clients(&self) -> Result<(String, Option<String>)> {
        let config: serde_json::Value = serde_json::from_str(&self.config_json)?;
        let passed = config["verified_boots"].as_array().map_or(0, Vec::len);
        let mut clients = vec![self.client_id.clone()];
        if let Some(checks) = config["regression_clients"].as_array() {
            for check in checks {
                clients.push(
                    check
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("invalid regression client"))?
                        .to_owned(),
                );
            }
        }
        let current = passed.min(clients.len() - 1);
        Ok((clients[current].clone(), clients.get(current + 1).cloned()))
    }

    pub fn raw_capture_pending(&self) -> bool {
        self.raw_capture_source().is_some() && !self.capture_flag("raw_capture_complete")
    }

    pub fn raw_capture_sparse(&self) -> bool {
        self.raw_capture_source().is_some() && self.capture_flag("raw_capture_sparse")
    }

    fn capture_flag(&self, key: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(&self.config_json)
            .ok()
            .and_then(|config| config[key].as_bool())
            .unwrap_or(false)
    }

    pub fn raw_capture_source(&self) -> Option<String> {
        if self.recipe != "windows" {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(&self.config_json)
            .ok()
            .and_then(|config| config["raw_capture_source"].as_str().map(str::to_owned))
    }

    /// The image in `install.wim` to install; the first unless one was chosen.
    pub fn windows_image_index(&self) -> u32 {
        serde_json::from_str::<serde_json::Value>(&self.config_json)
            .ok()
            .and_then(|config| config["windows_image_index"].as_u64())
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(1)
    }

    /// Saved network cards to add to the image besides the client's own.
    pub fn saved_network_cards(&self) -> Result<Vec<i64>> {
        let mut config: serde_json::Value = serde_json::from_str(&self.config_json)?;
        // Absent in sessions from before saved cards existed.
        Ok(
            serde_json::from_value::<Option<_>>(config["saved_network_cards"].take())?
                .unwrap_or_default(),
        )
    }

    /// Whether WinPE must work without a person at the client.
    pub fn unattended(&self) -> bool {
        serde_json::from_str::<serde_json::Value>(&self.config_json)
            .ok()
            .and_then(|config| config["unattended"].as_bool())
            == Some(true)
    }

    /// Whether the first boot answers Windows' setup questions by itself. The
    /// image is then the disk that finished this boot, not the one before it.
    pub fn has_windows_profile(&self) -> bool {
        serde_json::from_str::<serde_json::Value>(&self.config_json)
            .is_ok_and(|config| config["windows_profile"].is_object())
    }

    pub fn captures_windows(&self) -> bool {
        self.recipe == "windows"
            && serde_json::from_str::<serde_json::Value>(&self.config_json)
                .ok()
                .and_then(|config| config["capture_windows"].as_bool())
                == Some(true)
    }
}

#[derive(FromRow, Serialize)]
pub struct InstallationEvent {
    pub sequence: i64,
    pub state: String,
    pub progress: i64,
    pub message: String,
    pub actor: Option<String>,
    pub created_at: String,
}

#[derive(Clone)]
pub struct InstallationRepository {
    pool: SqlitePool,
}

const SESSION_SELECT: &str = "SELECT *, COALESCE(draft_image_id,published_image_id,'') AS image_id, COALESCE(prior_master,'') AS master, COALESCE(phase_deadline,'') AS expires_at FROM installation_sessions";

impl InstallationRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
    pub async fn get(&self, id: &str) -> Result<Option<InstallationSession>> {
        Ok(sqlx::query_as(&format!("{SESSION_SELECT} WHERE id=?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }
    pub async fn verification_target(
        &self,
        target_iqn: &str,
    ) -> Result<Option<InstallationSession>> {
        Ok(sqlx::query_as(&format!("{SESSION_SELECT} WHERE verification_target_iqn=? AND (state IN ('verifying','published') OR first_boot_state IS NOT NULL) AND legacy=0"))
            .bind(target_iqn).fetch_optional(&self.pool).await?)
    }
    pub async fn active(&self, client: &str) -> Result<Option<InstallationSession>> {
        Ok(sqlx::query_as(&format!(
            "{SESSION_SELECT} WHERE closed_at IS NULL AND (client_id=?1 OR json_extract(config_json,'$.super_client_id')=?1 OR EXISTS (SELECT 1 FROM json_each(config_json, '$.regression_clients') WHERE value=?1))"
        ))
        .bind(client)
        .fetch_optional(&self.pool)
        .await?)
    }
    /// When the latest boot verification of this Super session passed. The
    /// working disk is reserved until the verification closes, so later
    /// changes to it are not covered. `None` if the latest one did not pass.
    pub async fn super_verified_at(&self, super_session_id: &str) -> Result<Option<String>> {
        let latest: Option<Option<String>> = sqlx::query_scalar(
            "SELECT CASE WHEN state='published' THEN closed_at END FROM installation_sessions WHERE json_extract(config_json,'$.super_session_id')=? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(super_session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(latest.flatten())
    }
    /// Every open session whose client may currently be running WinPE.
    pub async fn running_windows_sessions(&self) -> Result<Vec<InstallationSession>> {
        Ok(sqlx::query_as(&format!(
            "{SESSION_SELECT} WHERE closed_at IS NULL AND recipe='windows' AND state IN ('installing','adapting')"
        ))
        .fetch_all(&self.pool)
        .await?)
    }
    pub async fn list(&self, client: &str) -> Result<Vec<InstallationSession>> {
        Ok(sqlx::query_as(&format!(
            "{SESSION_SELECT} WHERE client_id=? ORDER BY created_at DESC"
        ))
        .bind(client)
        .fetch_all(&self.pool)
        .await?)
    }
    pub async fn saving_sessions(&self) -> Result<Vec<InstallationSession>> {
        Ok(sqlx::query_as(&format!(
            "{SESSION_SELECT} WHERE state='saving' AND closed_at IS NULL AND legacy=0"
        ))
        .fetch_all(&self.pool)
        .await?)
    }
    pub async fn published_sessions(&self) -> Result<Vec<InstallationSession>> {
        Ok(sqlx::query_as(&format!(
            "{SESSION_SELECT} WHERE state='published' AND closed_at IS NULL AND legacy=0"
        ))
        .fetch_all(&self.pool)
        .await?)
    }
    /// First boots that did not shut down in time and were not handled yet.
    pub async fn expired_first_boots(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT id FROM installation_sessions WHERE state='saving' AND closed_at IS NULL AND first_boot_state IS NOT NULL AND phase_deadline<=?")
            .bind(Utc::now().to_rfc3339())
            .fetch_all(&self.pool)
            .await?)
    }
    /// Record the verified first boot. Its disk becomes the image only after
    /// Windows has shut down, so the draft stays private and a stopped server
    /// continues from here.
    pub async fn begin_first_boot_takeover(
        &self,
        s: &InstallationSession,
        result: &serde_json::Value,
        message: &str,
    ) -> Result<()> {
        // The build machine is switched off after this time; a PC needs a person.
        let minutes = if s.unattended() { 10 } else { 30 };
        let now = Utc::now();
        let deadline = (now + chrono::Duration::minutes(minutes)).to_rfc3339();
        let now = now.to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET state='saving',first_boot_state='shutting_down',progress=95,error=NULL,phase_deadline=?,updated_at=?,config_json=json_set(config_json,'$.verified_boots',json_array(json(?))) WHERE id=? AND kind='factory' AND legacy=0 AND state='verifying' AND closed_at IS NULL AND verification_target_iqn=? AND attempt=? AND verification_image_id IS NOT NULL AND EXISTS(SELECT 1 FROM images WHERE id=draft_image_id AND status='draft')")
            .bind(deadline).bind(&now).bind(result.to_string()).bind(&s.id).bind(&s.verification_target_iqn).bind(s.attempt)
            .execute(&mut *tx).await?.rows_affected();
        anyhow::ensure!(changed == 1, "verification attempt is no longer current");
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'saving',95,?,'verification',?)")
            .bind(&s.id).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Record the draft volume that is about to be replaced. From here on the
    /// takeover can only be completed.
    pub async fn begin_first_boot_adoption(&self, id: &str, name: &str, guid: &str) -> Result<()> {
        let changed = sqlx::query("UPDATE installation_sessions SET first_boot_state='adopting',retired_volume=?,retired_volume_guid=?,phase_deadline=NULL,updated_at=? WHERE id=? AND state='saving' AND first_boot_state='shutting_down' AND closed_at IS NULL")
            .bind(name).bind(guid).bind(Utc::now().to_rfc3339()).bind(id)
            .execute(&self.pool).await?.rows_affected();
        anyhow::ensure!(changed == 1, "first boot takeover changed");
        Ok(())
    }
    /// The image now is the verified disk; only the old draft is left to destroy.
    pub async fn record_first_boot_adopted(&self, id: &str) -> Result<()> {
        let changed = sqlx::query("UPDATE installation_sessions SET first_boot_state='discarding',updated_at=? WHERE id=? AND state='saving' AND first_boot_state='adopting' AND verification_image_id IS NULL AND closed_at IS NULL")
            .bind(Utc::now().to_rfc3339()).bind(id)
            .execute(&self.pool).await?.rows_affected();
        anyhow::ensure!(changed == 1, "first boot takeover changed");
        Ok(())
    }
    /// Give up on this boot while the saved draft is still untouched. The
    /// verification can then be repeated from it.
    pub async fn fail_first_boot(&self, s: &InstallationSession, message: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET state='verification_failed',first_boot_state=NULL,retired_volume=NULL,retired_volume_guid=NULL,phase_deadline=NULL,error=?,updated_at=?,config_json=json_remove(config_json,'$.verified_boots') WHERE id=? AND state='saving' AND first_boot_state=? AND verification_image_id IS NOT NULL AND closed_at IS NULL")
            .bind(message).bind(&now).bind(&s.id).bind(&s.first_boot_state)
            .execute(&mut *tx).await?.rows_affected();
        anyhow::ensure!(changed == 1, "first boot takeover changed");
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'verification_failed',?,?,'server',?)")
            .bind(&s.id).bind(s.progress).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn expired_sessions(&self) -> Result<Vec<InstallationSession>> {
        Ok(sqlx::query_as(&format!("{SESSION_SELECT} WHERE closed_at IS NULL AND first_boot_state IS NULL AND legacy=0 AND phase_deadline IS NOT NULL AND phase_deadline<=? AND state IN ('preparing','waiting','installing','adapting','saving','verifying','manual') AND NOT (state='saving' AND verification_snapshot IS NOT NULL AND COALESCE(json_array_length(config_json,'$.regression_clients'),0)>0)"))
            .bind(Utc::now().to_rfc3339()).fetch_all(&self.pool).await?)
    }
    /// Release catalog metadata without deleting the Super-owned ZVOL.
    pub async fn remove_super_draft_reference(&self, session: &InstallationSession) -> Result<()> {
        anyhow::ensure!(
            session.super_owner()?.is_some(),
            "installation does not borrow a Super disk"
        );
        sqlx::query("DELETE FROM images WHERE id=? AND status='draft'")
            .bind(&session.id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn finish_published_cleanup(&self, s: &InstallationSession) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET cleanup_state='complete',closed_at=?,updated_at=? WHERE id=? AND state='published' AND closed_at IS NULL AND updated_at=?")
            .bind(&now).bind(&now).bind(&s.id).bind(&s.updated_at).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("published cleanup changed; refresh before releasing session ownership");
        }
        let message = if s.super_owner()?.is_some() {
            sqlx::query("DELETE FROM images WHERE id=? AND status='draft'")
                .bind(&s.id)
                .execute(&mut *tx)
                .await?;
            "Boot verification complete. Use Super Save to publish the update."
        } else {
            "Published image cleanup completed"
        };
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'published',100,?,'server',?)")
            .bind(&s.id).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Record the outcome of the opt-in assignment, which runs after the closed
    /// session has released the client.
    /// Record the source publication before removing its proof from the draft.
    pub async fn record_published_adaptation(&self, id: &str, draft: &str) -> Result<()> {
        let updated = sqlx::query("UPDATE installation_sessions SET config_json = json_set(config_json, '$.adaptation_published', json('true')) WHERE id = ? AND draft_image_id = ? AND state = 'published' AND closed_at IS NULL")
            .bind(id).bind(draft).execute(&self.pool).await?.rows_affected();
        anyhow::ensure!(
            updated == 1,
            "installation session changed during publication"
        );
        Ok(())
    }

    /// The source image could not take the draft, which is published as `name`.
    pub async fn publish_draft_instead(&self, id: &str, draft_id: &str, name: &str) -> Result<()> {
        // A retry after the session already recorded the draft as its
        // published image is a no-op.
        let already: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT published_image_id, image_name FROM installation_sessions WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((published, image_name)) = already {
            if published.as_deref() == Some(draft_id) && image_name.as_deref() == Some(name) {
                return Ok(());
            }
        }
        let updated = sqlx::query("UPDATE installation_sessions SET published_image_id = ?1, image_name = ?2 WHERE id = ?3 AND draft_image_id = ?1 AND state = 'published' AND closed_at IS NULL")
            .bind(draft_id).bind(name).bind(id).execute(&self.pool).await?.rows_affected();
        anyhow::ensure!(
            updated == 1,
            "installation session changed during publication"
        );
        Ok(())
    }

    pub async fn record_assignment(&self, id: &str, error: Option<&str>) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let error = error.map(|message| message.chars().take(512).collect::<String>());
        let (state, message) = match error {
            None => ("applied", "Published image assigned to the client"),
            Some(_) => (
                "failed",
                "Requested assignment failed and requires administrator action",
            ),
        };
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET assignment_state=?,assignment_error=?,updated_at=? WHERE id=? AND closed_at IS NOT NULL AND assignment_state='pending'")
            .bind(state).bind(error).bind(&now).bind(id).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("published image assignment is not pending");
        }
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'published',100,?,'server',?)")
            .bind(id).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Assignments a stopped server left unfinished. They are reported instead
    /// of retried: the client may have been changed or booted since.
    pub async fn fail_interrupted_assignments(&self) -> Result<()> {
        let sessions: Vec<String> = sqlx::query_scalar("SELECT id FROM installation_sessions WHERE closed_at IS NOT NULL AND assignment_state='pending'")
            .fetch_all(&self.pool).await?;
        for id in sessions {
            self.record_assignment(
                &id,
                Some("The server stopped during the assignment; assign the published image to the client"),
            )
            .await?;
        }
        Ok(())
    }
    pub async fn record_published_cleanup_error(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE installation_sessions SET error='Published image cleanup failed; resources remain reserved. Retry cleanup after the client is powered off.',updated_at=? WHERE id=? AND state='published' AND closed_at IS NULL")
            .bind(&now).bind(id).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) SELECT id,state,progress,'Published cleanup step failed; session ownership remains reserved','server',? FROM installation_sessions WHERE id=? AND state='published' AND closed_at IS NULL")
            .bind(now).bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Record a cleanup failure on a stopped session without changing its
    /// state. A transition to `recovery_required` is rejected when the session
    /// is already in that state, and that rejection would otherwise replace
    /// the real cleanup error with an unrelated transition error.
    pub async fn record_cleanup_failure(&self, id: &str, message: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let message = message.chars().take(1024).collect::<String>();
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE installation_sessions SET error=?,cleanup_state='failed',updated_at=? WHERE id=? AND closed_at IS NULL")
            .bind(&message)
            .bind(&now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) SELECT id,state,progress,?,'server',? FROM installation_sessions WHERE id=? AND closed_at IS NULL")
            .bind(&message)
            .bind(&now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    /// Remove a client's closed session records once cleanup has completed and
    /// no image assignment is still pending. Open sessions, cleanup failures,
    /// and recovery ownership are never deleted: their storage reservation and
    /// recovery record outlive the history until cleanup completes. Storage
    /// itself is released by the recovery actions, not here.
    pub async fn clear_history(&self, client_id: &str) -> Result<u64> {
        let deleted = sqlx::query(
            "DELETE FROM installation_sessions WHERE client_id=? AND closed_at IS NOT NULL AND cleanup_state='complete' AND assignment_state!='pending' AND NOT EXISTS (SELECT 1 FROM super_sessions WHERE id=json_extract(installation_sessions.config_json,'$.super_session_id') AND state!='completed')",
        )
        .bind(client_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(deleted)
    }
    pub async fn events(&self, id: &str) -> Result<Vec<InstallationEvent>> {
        Ok(sqlx::query_as("SELECT sequence,state,progress,message,actor,created_at FROM installation_events WHERE session_id=? ORDER BY sequence DESC LIMIT 200").bind(id).fetch_all(&self.pool).await?)
    }
    /// Append a bounded, secret-free event without changing session state.
    pub async fn record_event(
        &self,
        s: &InstallationSession,
        message: &str,
        actor: &str,
    ) -> Result<()> {
        let message = message.chars().take(1024).collect::<String>();
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) SELECT id,state,progress,?,?,? FROM installation_sessions WHERE id=? AND closed_at IS NULL")
            .bind(message)
            .bind(actor)
            .bind(Utc::now().to_rfc3339())
            .bind(&s.id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    pub async fn insert(&self, s: &InstallationSession) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,media_checksum,image_name,draft_image_id,size_gb,expected_bytes,prior_master,prior_snapshot,target_iqn,source_ip,firmware,verification_target_iqn,verification_image_id,verification_snapshot,attempt,published_image_id,assign_on_ready,assignment_state,assignment_error,state,progress,error,phase_deadline,cleanup_state,legacy,closed_at,token,config_json,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&s.id).bind(&s.client_id).bind(&s.kind).bind(&s.recipe).bind(&s.media_id).bind(&s.media_checksum).bind(&s.image_name).bind(&s.draft_image_id).bind(s.size_gb).bind(s.expected_bytes).bind(&s.prior_master).bind(&s.prior_snapshot).bind(&s.target_iqn).bind(&s.source_ip).bind(&s.firmware).bind(&s.verification_target_iqn).bind(&s.verification_image_id).bind(&s.verification_snapshot).bind(s.attempt).bind(&s.published_image_id).bind(s.assign_on_ready).bind(&s.assignment_state).bind(&s.assignment_error).bind(&s.state).bind(s.progress).bind(&s.error).bind(&s.phase_deadline).bind(&s.cleanup_state).bind(s.legacy).bind(&s.closed_at).bind(&s.token).bind(&s.config_json).bind(&s.created_at).bind(&s.updated_at).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,created_at) VALUES (?,?,?,?,?)").bind(&s.id).bind(&s.state).bind(s.progress).bind("Installation session reserved").bind(&s.created_at).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn set_draft(&self, id: &str, image_id: &str, bytes: i64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let changed = sqlx::query("UPDATE installation_sessions SET draft_image_id=?,expected_bytes=?,updated_at=? WHERE id=? AND state='preparing' AND draft_image_id IS NULL")
            .bind(image_id).bind(bytes).bind(now).bind(id).execute(&self.pool).await?.rows_affected();
        if changed != 1 {
            bail!("installation preparation changed before draft ownership was recorded");
        }
        Ok(())
    }
    pub async fn set_expected_bytes(&self, id: &str, image_id: &str, bytes: i64) -> Result<()> {
        let changed = sqlx::query("UPDATE installation_sessions SET expected_bytes=?,updated_at=? WHERE id=? AND state='preparing' AND draft_image_id=?")
            .bind(bytes).bind(Utc::now().to_rfc3339()).bind(id).bind(image_id).execute(&self.pool).await?.rows_affected();
        if changed != 1 {
            bail!("installation draft changed before its exported size was recorded");
        }
        Ok(())
    }
    pub async fn fail_preparation(
        &self,
        id: &str,
        message: &str,
        cleanup_complete: bool,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let state = if cleanup_complete {
            "failed"
        } else {
            "recovery_required"
        };
        let closed_at = cleanup_complete.then_some(now.as_str());
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET state=?,error=?,cleanup_state=?,closed_at=?,token='',updated_at=? WHERE id=? AND state='preparing'")
            .bind(state).bind(message.chars().take(1024).collect::<String>()).bind(if cleanup_complete {"complete"} else {"failed"}).bind(closed_at).bind(&now).bind(id).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("installation preparation changed before failure was recorded");
        }
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?, ?, 0, ?, 'server', ?)")
            .bind(id).bind(state).bind("Installation preparation failed; review recovery state").bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn record_verification_snapshot(
        &self,
        s: &InstallationSession,
        snapshot: &str,
    ) -> Result<()> {
        let now = Utc::now();
        let deadline = (now + chrono::Duration::minutes(30)).to_rfc3339();
        let now = now.to_rfc3339();
        // The snapshot claim and its event commit together: a failed event
        // insert must not leave the session claiming a snapshot whose save
        // step reported failure.
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET verification_snapshot=?,attempt=attempt+1,phase_deadline=?,updated_at=? WHERE id=? AND state='saving' AND updated_at=?")
            .bind(snapshot).bind(&deadline).bind(&now).bind(&s.id).bind(&s.updated_at).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("installation save changed before verification snapshot was recorded");
        }
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'saving',90,'Draft verification snapshot created','server',?)")
            .bind(&s.id).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn record_verification_candidate(
        &self,
        s: &InstallationSession,
        image_id: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let changed = sqlx::query("UPDATE installation_sessions SET verification_image_id=?,updated_at=? WHERE id=? AND state='saving' AND verification_snapshot IS NOT NULL AND updated_at=?")
            .bind(image_id).bind(now).bind(&s.id).bind(&s.updated_at).execute(&self.pool).await?.rows_affected();
        if changed != 1 {
            bail!("installation save changed before candidate ownership was recorded");
        }
        Ok(())
    }
    pub async fn set_verification_target(
        &self,
        s: &InstallationSession,
        target: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let changed = sqlx::query("UPDATE installation_sessions SET verification_target_iqn=?,updated_at=? WHERE id=? AND state='saving' AND verification_image_id IS NOT NULL AND verification_target_iqn IS NULL AND updated_at=?")
            .bind(target).bind(now).bind(&s.id).bind(&s.updated_at).execute(&self.pool).await?.rows_affected();
        if changed != 1 {
            bail!("installation save changed before verification target was recorded");
        }
        Ok(())
    }
    pub async fn record_save_error(&self, id: &str, message: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let safe = message.chars().take(512).collect::<String>();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET error=?,updated_at=? WHERE id=? AND state='saving' AND closed_at IS NULL")
            .bind(&safe).bind(&now).bind(id).execute(&mut *tx).await?.rows_affected();
        if changed == 1 {
            sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) SELECT id,state,progress,'Draft save failed; retry is available','server',? FROM installation_sessions WHERE id=?")
                .bind(now).bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    /// Record a passing check and retain the old target until the save worker can remove it.
    pub async fn advance_verification(
        &self,
        session: &InstallationSession,
        result: &serde_json::Value,
        message: &str,
    ) -> Result<()> {
        let now = Utc::now();
        let deadline = (now + chrono::Duration::minutes(30)).to_rfc3339();
        let now = now.to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET state='saving',progress=88,phase_deadline=?,updated_at=?,config_json=json_set(config_json,'$.verified_boots',json_insert(COALESCE(json_extract(config_json,'$.verified_boots'),'[]'),'$[#]',json(?)),'$.verification_cleanup',1) WHERE id=? AND state='verifying' AND attempt=? AND updated_at=? AND closed_at IS NULL")
            .bind(deadline).bind(&now).bind(result.to_string()).bind(&session.id)
            .bind(session.attempt).bind(&session.updated_at).execute(&mut *tx).await?.rows_affected();
        anyhow::ensure!(changed == 1, "verification attempt is no longer current");
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'saving',88,?,'verification',?)")
            .bind(&session.id).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn finish_verification_cleanup(&self, session: &InstallationSession) -> Result<()> {
        let changed = sqlx::query("UPDATE installation_sessions SET attempt=attempt+1,verification_image_id=NULL,verification_target_iqn=NULL,config_json=json_remove(config_json,'$.verification_cleanup'),updated_at=? WHERE id=? AND state='saving' AND updated_at=? AND closed_at IS NULL")
            .bind(Utc::now().to_rfc3339()).bind(&session.id).bind(&session.updated_at)
            .execute(&self.pool).await?.rows_affected();
        anyhow::ensure!(changed == 1, "verification cleanup is no longer current");
        Ok(())
    }

    pub async fn retry_verification(&self, s: &InstallationSession) -> Result<()> {
        let now = Utc::now();
        let deadline = (now + chrono::Duration::minutes(30)).to_rfc3339();
        let now = now.to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE installation_sessions SET state='saving',progress=88,error=NULL,attempt=attempt+1,verification_image_id=NULL,verification_target_iqn=NULL,phase_deadline=?,updated_at=? WHERE id=? AND state='verification_failed' AND closed_at IS NULL AND updated_at=?")
            .bind(&deadline).bind(&now).bind(&s.id).bind(&s.updated_at).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("installation attempt changed; refresh before retrying");
        }
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'saving',88,'Administrator started a new verification attempt','admin',?)")
            .bind(&s.id).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn refresh_save_deadline(&self, id: &str) -> Result<()> {
        let deadline = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
        sqlx::query("UPDATE installation_sessions SET phase_deadline=?,error=NULL,updated_at=? WHERE id=? AND state='saving' AND closed_at IS NULL")
            .bind(deadline).bind(Utc::now().to_rfc3339()).bind(id).execute(&self.pool).await?;
        Ok(())
    }
    /// CAS keeps stale concurrent reports from reverting progress or resurrecting a cancelled operation.
    /// Claim the fresh draft before writing any sparse ranges. A lost reply
    /// also consumes the claim because the server cannot establish what was written.
    pub async fn begin_sparse_capture(&self, session: &InstallationSession) -> Result<()> {
        anyhow::ensure!(
            session.raw_capture_pending()
                && session.raw_capture_sparse()
                && session.state == "installing"
                && !session.capture_flag("sparse_capture_started"),
            "sparse capture requires a fresh draft"
        );
        let changed = sqlx::query(
            "UPDATE installation_sessions SET config_json=json_set(config_json,'$.sparse_capture_started',json('true')),updated_at=? WHERE id=? AND state='installing' AND closed_at IS NULL AND config_json=? AND updated_at=?",
        ).bind(Utc::now().to_rfc3339()).bind(&session.id).bind(&session.config_json)
            .bind(&session.updated_at).execute(&self.pool).await?.rows_affected();
        anyhow::ensure!(changed == 1, "sparse capture session changed");
        Ok(())
    }

    /// Advance from the Linux copy to WinPE without releasing draft ownership.
    pub async fn complete_raw_capture(&self, session: &InstallationSession) -> Result<()> {
        anyhow::ensure!(
            session.raw_capture_pending()
                && session.state == "installing"
                && (!session.raw_capture_sparse()
                    || session.capture_flag("sparse_capture_started")),
            "raw capture is not active"
        );
        let now = Utc::now();
        let deadline = (now + chrono::Duration::minutes(30)).to_rfc3339();
        let now = now.to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE installation_sessions SET config_json=json_set(config_json,'$.raw_capture_complete',json('true')), phase_deadline=?, updated_at=? WHERE id=? AND state='installing' AND closed_at IS NULL AND config_json=? AND updated_at=?",
        ).bind(deadline).bind(&now).bind(&session.id).bind(&session.config_json).bind(&session.updated_at).execute(&mut *tx).await?.rows_affected();
        anyhow::ensure!(changed == 1, "raw capture session changed");
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,actor,created_at) VALUES (?,'installing',?,'Whole-disk copy complete; booting WinPE to prepare Windows','client',?)")
            .bind(&session.id).bind(session.progress).bind(&now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn transition(
        &self,
        s: &InstallationSession,
        state: &str,
        progress: i64,
        message: &str,
    ) -> Result<()> {
        let allowed = match s.state.as_str() {
            "preparing" => match state {
                "saving" => {
                    s.super_owner()?.is_some()
                        && s.capture_flag("super_verify_only")
                        && s.draft_image_id.is_some()
                        && s.media_id.is_none()
                }
                _ => matches!(state, "waiting" | "manual" | "failed" | "recovery_required"),
            },
            "waiting" => matches!(
                state,
                "installing" | "cancelled" | "failed" | "recovery_required"
            ),
            "installing" => matches!(
                state,
                "installing" | "adapting" | "saving" | "failed" | "cancelled" | "recovery_required"
            ),
            "adapting" => matches!(
                state,
                "adapting" | "saving" | "failed" | "cancelled" | "recovery_required"
            ),
            "saving" => matches!(state, "verifying" | "recovery_required"),
            "verifying" => matches!(
                state,
                "published" | "verification_failed" | "recovery_required"
            ),
            "manual" => matches!(state, "cancelled" | "completed" | "recovery_required"),
            "verification_failed" => {
                matches!(state, "cancelled" | "completed" | "recovery_required")
            }
            "failed" | "cancelled" => matches!(state, "completed" | "recovery_required"),
            "recovery_required" => state == "completed",
            "published" => state == "published",
            _ => false,
        };
        if !allowed
            || !(0..=100).contains(&progress)
            || progress < s.progress
            || message.len() > 1024
        {
            bail!("invalid installation transition or progress");
        }
        let deadline = match state {
            "waiting" => Some((Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
            "installing" => Some((Utc::now() + chrono::Duration::hours(4)).to_rfc3339()),
            "adapting" if s.state != "adapting" => {
                Some((Utc::now() + chrono::Duration::hours(1)).to_rfc3339())
            }
            "saving" | "verifying" => {
                Some((Utc::now() + chrono::Duration::minutes(30)).to_rfc3339())
            }
            "manual" => Some((Utc::now() + chrono::Duration::hours(24)).to_rfc3339()),
            _ => None,
        };
        let now = Utc::now().to_rfc3339();
        let mut tx = self.pool.begin().await?;
        let closed_at = (state == "completed").then_some(now.as_str());
        let changed=sqlx::query("UPDATE installation_sessions SET state=?, progress=?,error=?,closed_at=COALESCE(?,closed_at),cleanup_state=CASE WHEN ?='completed' THEN 'complete' ELSE cleanup_state END,phase_deadline=COALESCE(?,phase_deadline),token=CASE WHEN ? IN ('failed','cancelled','recovery_required','completed','published') THEN '' ELSE token END,updated_at=? WHERE id=? AND state=? AND progress=? AND updated_at=?")
            .bind(state).bind(progress).bind(if matches!(state,"failed"|"recovery_required") {Some(message)} else {None}).bind(closed_at).bind(state).bind(deadline).bind(state).bind(&now).bind(&s.id).bind(&s.state).bind(s.progress).bind(&s.updated_at).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("installation session changed; refresh before retrying");
        }
        // A long step repeats one message with a rising percentage. Its first
        // report is the event; the session row carries the current percentage.
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,created_at) SELECT ?1,?2,?3,?4,?5 WHERE NOT (?2='installing' AND EXISTS (SELECT 1 FROM installation_events WHERE sequence=(SELECT MAX(sequence) FROM installation_events WHERE session_id=?1) AND state=?2 AND message=?4))").bind(&s.id).bind(state).bind(progress).bind(message).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Boot/report credentials are revoked after restart until explicit administrator recovery.
    pub async fn recover_interrupted(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,created_at) SELECT id,'recovery_required',progress,'Server restarted; administrator recovery is required before cleanup',? FROM installation_sessions WHERE state IN ('preparing','waiting','installing','adapting','manual') AND legacy=0").bind(&now).execute(&mut *tx).await?;
        let n=sqlx::query("UPDATE installation_sessions SET state='recovery_required',error='Server restarted; verify the client is powered off before recovery',token='',updated_at=? WHERE state IN ('preparing','waiting','installing','adapting','manual') AND legacy=0").bind(now).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n)
    }
}

pub(crate) async fn active_session_reserves_image(
    pool: &SqlitePool,
    image_id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM installation_sessions WHERE closed_at IS NULL AND ? IN (draft_image_id,verification_image_id,published_image_id))",
    )
    .bind(image_id)
    .fetch_one(pool)
    .await
}

pub(crate) async fn has_revision_in_configuration(
    pool: &SqlitePool,
    revision_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM installation_sessions WHERE instr(config_json, ?) > 0)",
    )
    .bind(revision_id)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn database() -> InstallationRepository {
        let pool = crate::test_support::memory_pool().await;
        sqlx::raw_sql("PRAGMA foreign_keys=ON; CREATE TABLE clients(id TEXT PRIMARY KEY,installer_media_id TEXT); CREATE TABLE images(id TEXT PRIMARY KEY); CREATE TABLE installer_media(id TEXT PRIMARY KEY); CREATE TABLE super_sessions(id TEXT PRIMARY KEY,state TEXT NOT NULL); INSERT INTO clients(id) VALUES ('client-a'),('client-b'); INSERT INTO images VALUES('image-a'); INSERT INTO installer_media VALUES('media-a');").execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0023_installer_sessions.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0028_verified_image_factory.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0061_first_boot_takeover.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        InstallationRepository::new(pool)
    }

    async fn legacy_database() -> sqlx::SqlitePool {
        let pool = crate::test_support::memory_pool().await;
        sqlx::raw_sql("PRAGMA foreign_keys=ON; CREATE TABLE clients(id TEXT PRIMARY KEY,installer_media_id TEXT); CREATE TABLE images(id TEXT PRIMARY KEY); CREATE TABLE installer_media(id TEXT PRIMARY KEY); INSERT INTO clients(id,installer_media_id) VALUES ('client-a','media-a'),('client-b',NULL); INSERT INTO images VALUES('image-a'); INSERT INTO installer_media VALUES('media-a');")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0023_installer_sessions.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn verified_factory_migration_archives_legacy_rows_without_live_credentials() {
        let pool = legacy_database().await;
        for (id, client, recipe, state) in [
            ("session-a", "client-a", "ubuntu", "completed"),
            ("session-b", "client-b", "interactive", "installing"),
        ] {
            sqlx::query("INSERT INTO installation_sessions (id,client_id,media_id,image_id,master,media_checksum,target_iqn,expected_bytes,source_ip,firmware,recipe,token,config_json,state,progress,created_at,updated_at,expires_at) VALUES (?,?, 'media-a','image-a','pool/image-a','checksum-a','iqn.example:client-a',1073741824,'192.0.2.10','uefi',?,'secret-token','{}',?,20,'now','now','later')")
                .bind(id).bind(client).bind(recipe).bind(state).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,created_at) VALUES (?,? ,20,'old event','now')")
                .bind(id).bind(state).execute(&pool).await.unwrap();
        }
        sqlx::raw_sql(include_str!(
            "../../../migrations/0028_verified_image_factory.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let rows = sqlx::query_as::<_, (String, String, String, i64, Option<String>, String, Option<String>)>(
            "SELECT id,kind,state,legacy,closed_at,token,published_image_id FROM installation_sessions ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows[0].0, "session-a");
        assert_eq!(rows[0].1, "factory");
        assert_eq!(rows[0].2, "completed");
        assert_eq!(rows[0].3, 1);
        assert!(rows[0].4.is_some());
        assert!(rows[0].5.is_empty());
        assert_eq!(rows[1].1, "manual");
        assert_eq!(rows[1].2, "recovery_required");
        assert_eq!(rows[1].3, 1);
        assert!(rows[1].4.is_none());
        assert!(rows[1].5.is_empty());
        assert!(rows[1].6.is_none());
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM installation_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 2);
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            violations.is_empty(),
            "legacy migration left foreign-key violations"
        );
        let client_media: Option<String> =
            sqlx::query_scalar("SELECT installer_media_id FROM clients WHERE id='client-a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            client_media.is_none(),
            "legacy client install mode must be cleared"
        );
    }
    fn session() -> InstallationSession {
        InstallationSession {
            id: "session-a".into(),
            client_id: "client-a".into(),
            kind: "factory".into(),
            recipe: "ubuntu".into(),
            media_id: Some("media-a".into()),
            media_checksum: Some("checksum-a".into()),
            draft_image_id: Some("image-a".into()),
            prior_master: Some("pool/image-a".into()),
            target_iqn: "iqn.example:client-a".into(),
            expected_bytes: Some(20 * 1024 * 1024 * 1024),
            source_ip: "192.0.2.10".into(),
            firmware: "uefi".into(),
            token: "secret-token".into(),
            config_json: "{\"password_hash\":\"secret-hash\"}".into(),
            state: "preparing".into(),
            progress: 0,
            error: None,
            assignment_state: "not_requested".into(),
            cleanup_state: "pending".into(),
            phase_deadline: Some((Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
            expires_at: (Utc::now() + chrono::Duration::hours(24)).to_rfc3339(),
            ..Default::default()
        }
    }
    /// Session lookups are scoped by id: a stale client operation must never
    /// resolve to another client's session, and an unknown id is missing.
    #[tokio::test]
    async fn getting_a_session_returns_only_the_requested_row() {
        let r = database().await;
        let first = session();
        r.insert(&first).await.unwrap();
        let mut second = session();
        second.id = "session-b".into();
        second.client_id = "client-b".into();
        second.token = "other-token".into();
        r.insert(&second).await.unwrap();

        let loaded = r.get("session-b").await.unwrap().expect("session-b exists");
        assert_eq!(loaded.id, "session-b");
        assert_eq!(loaded.client_id, "client-b");
        assert_eq!(loaded.token, "other-token");
        assert!(
            r.get("session-missing").await.unwrap().is_none(),
            "an unknown id must not resolve to another session"
        );
    }

    #[tokio::test]
    async fn direct_super_verification_enters_the_durable_save_queue_without_an_installer() {
        let repository = database().await;
        let mut session = session();
        session.media_id = None;
        session.config_json = r#"{"super_client_id":"client-b","super_verify_only":true}"#.into();
        repository.insert(&session).await.unwrap();
        repository
            .transition(&session, "saving", 88, "Freeze working disk")
            .await
            .unwrap();
        let queued = repository.saving_sessions().await.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, session.id);
        assert!(queued[0].verification_target_iqn.is_none());
    }

    #[tokio::test]
    async fn super_handoff_reserves_the_owner_and_releases_only_draft_metadata() {
        let repository = database().await;
        sqlx::raw_sql(
            "ALTER TABLE images ADD COLUMN status TEXT DEFAULT 'ready';
                       INSERT INTO images(id,status) VALUES ('session-a','draft');",
        )
        .execute(&repository.pool)
        .await
        .unwrap();
        let mut session = session();
        session.state = "published".into();
        session.published_image_id = Some("image-a".into());
        session.draft_image_id = Some(session.id.clone());
        session.config_json =
            r#"{"super_client_id":"client-b","super_session_id":"super-test"}"#.into();
        repository.insert(&session).await.unwrap();
        assert_eq!(
            repository.active("client-b").await.unwrap().unwrap().id,
            session.id
        );
        repository.finish_published_cleanup(&session).await.unwrap();
        let closed = repository.get(&session.id).await.unwrap().unwrap();
        assert!(closed.draft_image_id.is_none());
        assert_eq!(closed.published_image_id.as_deref(), Some("image-a"));
        assert!(repository.active("client-b").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn regression_verification_survives_reload_on_the_same_snapshot() {
        let repository = database().await;
        let mut first = session();
        first.recipe = "windows".into();
        first.state = "verifying".into();
        first.attempt = 1;
        first.verification_image_id = Some("image-a".into());
        first.verification_target_iqn = Some("iqn.example:verify.1".into());
        first.verification_snapshot = Some("frozen".into());
        first.config_json = r#"{"regression_clients":["client-b"]}"#.into();
        sqlx::raw_sql(
            "ALTER TABLE images ADD COLUMN status TEXT DEFAULT 'draft';
                       ALTER TABLE images ADD COLUMN description TEXT;
                       ALTER TABLE images ADD COLUMN updated_at TEXT;",
        )
        .execute(&repository.pool)
        .await
        .unwrap();
        let images =
            crate::persistence::repositories::image::ImageRepository::new(repository.pool.clone());
        repository.insert(&first).await.unwrap();
        assert_eq!(
            repository.active("client-b").await.unwrap().unwrap().id,
            first.id
        );
        assert_eq!(
            first.verification_clients().unwrap(),
            ("client-a".into(), Some("client-b".into()))
        );

        let result = serde_json::json!({"client_id":"client-a","boot_nic_ids":["NIC-A"]});
        assert!(images
            .publish_verified_draft(&first, "image-a", "image-a", &result, "Too early")
            .await
            .is_err());
        repository
            .advance_verification(&first, &result, "First NIC passed")
            .await
            .unwrap();
        assert!(repository
            .advance_verification(&first, &result, "Duplicate")
            .await
            .is_err());
        let pending = repository.get(&first.id).await.unwrap().unwrap();
        assert_eq!(pending.state, "saving");
        assert_eq!(
            pending.verification_clients().unwrap(),
            ("client-b".into(), None)
        );
        assert_eq!(
            pending.verification_target_iqn,
            first.verification_target_iqn
        );

        repository
            .finish_verification_cleanup(&pending)
            .await
            .unwrap();
        let next = repository.get(&first.id).await.unwrap().unwrap();
        assert_eq!(next.attempt, 2);
        assert!(next.verification_image_id.is_none());
        assert!(next.verification_target_iqn.is_none());
        assert_eq!(next.verification_snapshot, first.verification_snapshot);
        assert_eq!(
            next.verification_clients().unwrap(),
            ("client-b".into(), None)
        );
        let mut next = next;
        repository
            .record_verification_candidate(&next, "image-a")
            .await
            .unwrap();
        next = repository.get(&first.id).await.unwrap().unwrap();
        repository
            .set_verification_target(&next, "iqn.example:verify.2")
            .await
            .unwrap();
        next = repository.get(&first.id).await.unwrap().unwrap();
        repository
            .transition(&next, "verifying", 90, "Second NIC ready")
            .await
            .unwrap();
        next = repository.get(&first.id).await.unwrap().unwrap();
        let result = serde_json::json!({"client_id":"client-b","boot_nic_ids":["NIC-B"]});
        images
            .publish_verified_draft(&next, "image-a", "image-a", &result, "Second NIC passed")
            .await
            .unwrap();
        let published = repository.get(&first.id).await.unwrap().unwrap();
        assert_eq!(published.state, "published");
        assert_eq!(published.verification_snapshot, first.verification_snapshot);
        let config: serde_json::Value = serde_json::from_str(&published.config_json).unwrap();
        assert_eq!(config["verified_boots"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn failed_published_cleanup_keeps_the_verification_candidate_reference() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::raw_sql(
            "INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at)
             VALUES ('client-a', 'Client A', '02:00:00:00:00:01', '192.0.2.10', 'pool/image-a', '', '');
             INSERT INTO images (id, name, os_type, size_gb, path, status, created_at, updated_at)
             VALUES ('image-a', 'pool/image-a', 'windows', 20, '/dev/zvol/pool/image-a', 'ready', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('candidate', 'pool/candidate', 'windows', 20, '/dev/zvol/pool/candidate', 'verifying', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');"
        ).execute(&pool).await.unwrap();
        let repository = InstallationRepository::new(pool);
        let mut session = session();
        session.media_id = None;
        session.state = "published".into();
        session.published_image_id = Some("image-a".into());
        session.verification_image_id = Some("candidate".into());
        repository.insert(&session).await.unwrap();

        let images =
            crate::persistence::repositories::image::ImageRepository::new(repository.pool.clone());
        let transaction = images
            .begin_published_cleanup_delete(&session.id, "candidate", false)
            .await
            .unwrap();
        transaction.rollback().await.unwrap();
        let current = repository.get(&session.id).await.unwrap().unwrap();
        assert_eq!(current.verification_image_id.as_deref(), Some("candidate"));
        assert!(images.get("candidate").await.unwrap().is_some());

        images
            .begin_published_cleanup_delete(&session.id, "candidate", false)
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();
        assert!(repository
            .get(&session.id)
            .await
            .unwrap()
            .unwrap()
            .verification_image_id
            .is_none());
        assert!(images.get("candidate").await.unwrap().is_none());
    }
    #[tokio::test]
    async fn cancellation_retains_ownership_and_stale_reports_cannot_revive_session() {
        let r = database().await;
        let s = session();
        r.insert(&s).await.unwrap();
        r.transition(&s, "waiting", 0, "boot").await.unwrap();
        assert!(r
            .transition(&s, "failed", 0, "stale failure")
            .await
            .is_err());
        let s = r.get(&s.id).await.unwrap().unwrap();
        r.transition(&s, "installing", 30, "partitioning")
            .await
            .unwrap();
        let s = r.get(&s.id).await.unwrap().unwrap();
        assert!(r
            .transition(&s, "installing", 20, "reordered report")
            .await
            .is_err());
        r.transition(&s, "cancelled", 30, "stop").await.unwrap();
        let cancelled = r.active("client-a").await.unwrap().unwrap();
        assert!(r
            .transition(&cancelled, "installing", 40, "late report")
            .await
            .is_err());
        let next = InstallationSession {
            id: "session-b".into(),
            ..session()
        };
        assert!(r.insert(&next).await.is_err());
        r.transition(
            &cancelled,
            "completed",
            100,
            "offline administrator recovery",
        )
        .await
        .unwrap();
        r.insert(&next).await.unwrap();
        assert_eq!(r.events("session-a").await.unwrap().len(), 5);
    }
    #[tokio::test]
    async fn installer_can_report_nic_binding_progress_before_saving() {
        let r = database().await;
        let s = session();
        r.insert(&s).await.unwrap();
        for (state, progress) in [
            ("waiting", 5),
            ("installing", 10),
            ("adapting", 78),
            ("adapting", 80),
            ("saving", 88),
        ] {
            let current = r.get(&s.id).await.unwrap().unwrap();
            r.transition(&current, state, progress, "installer progress")
                .await
                .unwrap();
        }
        let saved = r.get(&s.id).await.unwrap().unwrap();
        assert_eq!((saved.state.as_str(), saved.progress), ("saving", 88));
    }

    #[tokio::test]
    async fn rising_progress_of_one_step_is_recorded_as_one_event() {
        let r = database().await;
        let s = session();
        r.insert(&s).await.unwrap();
        for (state, progress, message) in [
            ("waiting", 5, "ready"),
            ("installing", 35, "downloading"),
            ("installing", 36, "downloading"),
            ("installing", 54, "downloading"),
            ("installing", 55, "applying"),
            ("installing", 70, "applying"),
        ] {
            let current = r.get(&s.id).await.unwrap().unwrap();
            r.transition(&current, state, progress, message)
                .await
                .unwrap();
            let saved = r.get(&s.id).await.unwrap().unwrap();
            assert_eq!(saved.progress, progress);
        }
        let events = r.events(&s.id).await.unwrap();
        let steps = events
            .iter()
            .filter(|event| event.state == "installing")
            .map(|event| (event.progress, event.message.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(steps, [(55, "applying"), (35, "downloading")]);
    }

    #[tokio::test]
    async fn verification_failure_can_be_cancelled_without_publishing() {
        let r = database().await;
        let s = session();
        r.insert(&s).await.unwrap();
        sqlx::query("UPDATE installation_sessions SET state='verification_failed',attempt=1 WHERE id='session-a'")
            .execute(&r.pool)
            .await
            .unwrap();
        let s = r.get(&s.id).await.unwrap().unwrap();
        r.transition(&s, "cancelled", s.progress, "administrator cancelled")
            .await
            .unwrap();
        let s = r.get(&s.id).await.unwrap().unwrap();
        assert_eq!(s.state, "cancelled");
        assert!(s.published_image_id.is_none());
        r.transition(&s, "completed", 100, "offline recovery")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn restart_revokes_boot_state_and_preserves_events_and_foreign_keys() {
        let r = database().await;
        let s = session();
        r.insert(&s).await.unwrap();
        assert_eq!(r.recover_interrupted().await.unwrap(), 1);
        assert_eq!(r.recover_interrupted().await.unwrap(), 0);
        let recovered = r.get(&s.id).await.unwrap().unwrap();
        assert_eq!(recovered.state, "recovery_required");
        assert_eq!(recovered.media_checksum, s.media_checksum);
        assert_eq!(r.events(&s.id).await.unwrap().len(), 2);
        assert!(
            sqlx::query("DELETE FROM installer_media WHERE id='media-a'")
                .execute(&r.pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE installation_events SET message='changed'")
                .execute(&r.pool)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unfinished_sessions_block_owner_deletion_but_completed_history_cascades_with_client() {
        let r = database().await;
        let s = session();
        r.insert(&s).await.unwrap();
        r.transition(&s, "waiting", 0, "ready").await.unwrap();
        let waiting = r.get(&s.id).await.unwrap().unwrap();
        assert!(sqlx::query("DELETE FROM clients WHERE id='client-a'")
            .execute(&r.pool)
            .await
            .is_err());
        r.transition(&waiting, "cancelled", 0, "stop")
            .await
            .unwrap();
        let cancelled = r.get(&s.id).await.unwrap().unwrap();
        r.transition(&cancelled, "completed", 100, "offline recovery")
            .await
            .unwrap();
        sqlx::query("DELETE FROM clients WHERE id='client-a'")
            .execute(&r.pool)
            .await
            .unwrap();
        assert!(r.get(&s.id).await.unwrap().is_none());
        assert!(r.events(&s.id).await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn clearing_history_keeps_sessions_an_installer_still_owns() {
        let repo = database().await;
        sqlx::query("INSERT INTO clients(id) VALUES ('client-c'),('client-d')")
            .execute(&repo.pool)
            .await
            .unwrap();
        for (id, client, state, cleanup, assignment, closed) in [
            (
                "done-completed-a",
                "client-a",
                "completed",
                "complete",
                "not_requested",
                Some("now"),
            ),
            (
                "done-failed-a",
                "client-a",
                "failed",
                "complete",
                "not_requested",
                Some("now"),
            ),
            (
                "done-published-a",
                "client-a",
                "completed",
                "complete",
                "applied",
                Some("now"),
            ),
            (
                "pending-assignment-a",
                "client-a",
                "completed",
                "complete",
                "pending",
                Some("now"),
            ),
            (
                "cleanup-failed-a",
                "client-b",
                "failed",
                "failed",
                "not_requested",
                None,
            ),
            (
                "live-a",
                "client-a",
                "installing",
                "pending",
                "not_requested",
                None,
            ),
            (
                "recovery-a",
                "client-c",
                "recovery_required",
                "failed",
                "not_requested",
                None,
            ),
            (
                "failed-b",
                "client-d",
                "failed",
                "pending",
                "not_requested",
                None,
            ),
        ] {
            sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,source_ip,firmware,state,cleanup_state,assignment_state,progress,closed_at,created_at,updated_at) VALUES (?,?,'factory','windows','media-a','192.0.2.10','uefi',?,?,?,20,?,'now','now')")
                .bind(id)
                .bind(client)
                .bind(state)
                .bind(cleanup)
                .bind(assignment)
                .bind(closed)
                .execute(&repo.pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO installation_events(session_id,state,progress,message,created_at) VALUES (?,?,20,'event','now')")
                .bind(id)
                .bind(state)
                .execute(&repo.pool)
                .await
                .unwrap();
        }

        assert_eq!(repo.clear_history("client-a").await.unwrap(), 3);

        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT id FROM installation_sessions ORDER BY id")
                .fetch_all(&repo.pool)
                .await
                .unwrap();
        assert_eq!(
            remaining,
            vec![
                "cleanup-failed-a".to_string(),
                "failed-b".to_string(),
                "live-a".to_string(),
                "pending-assignment-a".to_string(),
                "recovery-a".to_string(),
            ]
        );
        let cleared_events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM installation_events WHERE session_id IN ('done-completed-a','done-failed-a','done-published-a')",
        )
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(cleared_events, 0, "cleared sessions must not leave events");
    }
    #[tokio::test]
    async fn publish_draft_instead_is_idempotent_for_an_already_published_draft() {
        let repo = database().await;
        let mut session = session();
        session.id = "session-a".into();
        session.state = "published".into();
        session.draft_image_id = Some("image-a".into());
        session.published_image_id = Some("image-a".into());
        session.image_name = Some("pool/other".into());
        repo.insert(&session).await.unwrap();
        repo.publish_draft_instead(&session.id, "image-a", "pool/image-a")
            .await
            .unwrap();
        let stored = repo.get(&session.id).await.unwrap().unwrap();
        assert_eq!(stored.published_image_id.as_deref(), Some("image-a"));
        assert_eq!(stored.image_name.as_deref(), Some("pool/image-a"));
        // A retry after the session recorded the draft as published is a
        // no-op.
        repo.publish_draft_instead(&session.id, "image-a", "pool/image-a")
            .await
            .unwrap();
        let stored = repo.get(&session.id).await.unwrap().unwrap();
        assert_eq!(stored.published_image_id.as_deref(), Some("image-a"));
        assert_eq!(stored.image_name.as_deref(), Some("pool/image-a"));
    }

    #[test]
    fn management_serialization_omits_boot_credentials_and_linux_password_hash() {
        let value = serde_json::to_string(&session()).unwrap();
        assert!(!value.contains("secret-token"));
        assert!(!value.contains("secret-hash"));
        assert!(!value.contains("config_json"));
    }

    #[tokio::test]
    async fn a_failed_event_insert_leaves_the_verification_snapshot_unrecorded() {
        let r = database().await;
        let mut saving = session();
        saving.state = "saving".into();
        r.insert(&saving).await.unwrap();
        let stored = r.get(&saving.id).await.unwrap().unwrap();
        sqlx::query("DROP TABLE installation_events")
            .execute(&r.pool)
            .await
            .unwrap();

        assert!(r
            .record_verification_snapshot(&stored, "verify-1")
            .await
            .is_err());

        let after = r.get(&saving.id).await.unwrap().unwrap();
        assert_eq!(after.verification_snapshot, None);
        assert_eq!(after.attempt, stored.attempt);
        assert_eq!(after.updated_at, stored.updated_at);
    }
}
