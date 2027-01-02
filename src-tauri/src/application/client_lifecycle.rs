//! Durable offline deadlines; independent of UI connections and ping status.
use super::storage_service::{
    CloneBaseline, OfflineAssignment, OfflineDeletion, OfflineReplacement, OwnedGameClone,
    StorageService,
};
use crate::{
    domain::{
        storage::{ClientStorageSpec, StorageSource},
        Client,
    },
    persistence::ClientRepository,
    state::AppState,
};
use anyhow::{bail, Context, Result};
use std::sync::Arc;

#[derive(Debug, Default, sqlx::FromRow)]
struct ResetState {
    fingerprint: String,
    offline_since: Option<i64>,
    completed: bool,
    retry_after: i64,
    operation: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Decision {
    Cancel,
    Start,
    Wait,
    Delete,
}

const DELETION_JOURNAL_KIND: &str = "offline_deletion";
const DELETION_JOURNAL_VERSION: u64 = 1;

enum PendingJournal {
    Assignment(Box<OfflineAssignment>),
    Deletion(OfflineDeletion),
    Replacement(OfflineReplacement),
}

fn serialize_deletion_journal(operation: &OfflineDeletion) -> Result<String> {
    Ok(serde_json::to_string(&serde_json::json!({
        "kind": DELETION_JOURNAL_KIND,
        "version": DELETION_JOURNAL_VERSION,
        "operation": operation,
    }))?)
}

fn deserialize_pending_journal(value: serde_json::Value) -> Result<PendingJournal> {
    if value.get("kind").and_then(serde_json::Value::as_str) == Some("offline_assignment") {
        anyhow::ensure!(
            value["version"] == 1,
            "unsupported assignment journal version"
        );
        return Ok(PendingJournal::Assignment(serde_json::from_value(
            value
                .get("operation")
                .cloned()
                .context("assignment journal has no operation")?,
        )?));
    }
    if value.get("kind").is_some() || value.get("version").is_some() {
        anyhow::ensure!(
            value.get("kind").is_some() && value.get("version").is_some(),
            "incomplete storage journal envelope"
        );
        anyhow::ensure!(
            value["kind"] == DELETION_JOURNAL_KIND,
            "unknown storage journal kind"
        );
        anyhow::ensure!(
            value["version"] == DELETION_JOURNAL_VERSION,
            "unsupported storage journal version"
        );
        let operation = value
            .get("operation")
            .cloned()
            .context("storage journal envelope has no operation")?;
        return Ok(PendingJournal::Deletion(serde_json::from_value(operation)?));
    }

    // Untagged journals predate the envelope; staged is the legacy replacement discriminator.
    if value.get("staged").is_some() {
        Ok(PendingJournal::Replacement(serde_json::from_value(value)?))
    } else {
        Ok(PendingJournal::Deletion(serde_json::from_value(value)?))
    }
}

fn decide(
    state: &ResetState,
    connected: Option<bool>,
    eligible: bool,
    now: i64,
    delay: i64,
) -> Decision {
    if !eligible || connected == Some(true) {
        return Decision::Cancel;
    }
    if connected.is_none() || state.completed {
        return Decision::Wait;
    }
    match state.offline_since {
        None => Decision::Start,
        Some(since) if now.saturating_sub(since) >= delay && now >= state.retry_after => {
            Decision::Delete
        }
        Some(_) => Decision::Wait,
    }
}

/// A live boot handoff suspends the offline deadline.
///
/// The confirmed-absent session belongs to a boot that has not reached the OS
/// yet, so the timer must not arm, and an already-armed timer must be cleared
/// rather than advanced toward deletion.
fn decide_with_handoff(
    handoff_live: bool,
    state: &ResetState,
    connected: Option<bool>,
    eligible: bool,
    now: i64,
    delay: i64,
) -> Decision {
    if handoff_live {
        return Decision::Cancel;
    }
    decide(state, connected, eligible, now, delay)
}

fn retry_delay(failures: i64) -> i64 {
    30 * (1_i64 << failures.clamp(0, 5))
}

/// A Super session owns the client's iSCSI target until it is saved or
/// discarded. The ordinary writeback lifecycle must stay out of the way while
/// that is true.
async fn incomplete_super_session(state: &AppState, client_id: &str) -> Result<bool> {
    Ok(state
        .application
        .super_sessions
        .get_for_client(client_id)
        .await?
        .is_some_and(|session| session.state != crate::persistence::SuperSessionState::Completed))
}

/// Drop a pending writeback deletion that an incomplete Super session has
/// superseded.
///
/// Entering Super mode rejects pending storage operations, so a journal seen
/// while a session is incomplete was created by the ordinary lifecycle after
/// the session started. It targets the normal writeback, not the session's
/// working clone, and cannot run while the session owns the target. Clearing it
/// lets the lifecycle evaluate the client again after the session finishes.
/// Replacement journals fail closed because they must never coexist with an
/// incomplete session.
pub(crate) async fn clear_suspended_deletion_journal(
    pool: &sqlx::SqlitePool,
    client_id: &str,
) -> Result<bool> {
    let journal: Option<Option<String>> =
        sqlx::query_scalar("SELECT operation FROM client_offline_resets WHERE client_id = ?")
            .bind(client_id)
            .fetch_optional(pool)
            .await?;
    let Some(Some(journal)) = journal else {
        return Ok(false);
    };
    match deserialize_pending_journal(serde_json::from_str(&journal)?)? {
        PendingJournal::Deletion(_) => {
            sqlx::query("UPDATE client_offline_resets SET operation = NULL, failures = 0, retry_after = 0, last_error = NULL WHERE client_id = ? AND operation IS NOT NULL")
                .bind(client_id)
                .execute(pool)
                .await?;
            Ok(true)
        }
        PendingJournal::Replacement(_) | PendingJournal::Assignment(_) => {
            bail!("client has an incomplete Super session and a pending storage replacement")
        }
    }
}

async fn storage_spec(pool: &sqlx::SqlitePool, client: &Client) -> Result<ClientStorageSpec> {
    let cached_source =
        super::hardware_identity_service::cached_source_for_client(pool, client).await?;
    let snapshot = cached_source
        .as_deref()
        .or(client.snapshot.as_deref())
        .filter(|s| s.contains('@'))
        .context("client has no snapshot")?;
    let dataset = client
        .writeback
        .as_deref()
        .context("client has no persisted writeback dataset")?;
    if dataset == client.master
        || snapshot.split('@').next() == Some(dataset)
        || dataset.contains("..")
        || dataset.contains('@')
    {
        bail!("refusing to delete a master or invalid dataset");
    }
    Ok(ClientStorageSpec {
        installer_iso: None,
        client_id: client.id.to_string(),
        client_name: client.name.clone(),
        source: StorageSource::Snapshot(snapshot.to_owned()),
        dataset: dataset.to_owned(),
        backstore: client
            .block_store
            .clone()
            .context("client has no persisted backstore")?,
        target_iqn: client
            .target_iqn
            .clone()
            .context("client has no persisted target IQN")?,
        lun: 0,
        use_game_disk: client.use_game_disk,
        game_disks: Vec::new(),
        // Resolved by the caller; journals from older
        // builds deserialize this as None via serde default.
        chap: None,
    })
}

/// Reject storage that a Super session, an installer or a pending recovery owns.
pub(crate) async fn ensure_storage_idle(state: &AppState, client: &Client) -> Result<()> {
    if incomplete_super_session(state, client.id.as_str()).await? {
        return Err(PendingRecoverySafetyError::IncompleteSuperSession.into());
    }
    if super::client_storage_reservations::has_storage_reservation(
        &state.db_pool,
        client.id.as_str(),
    )
    .await?
    {
        return Err(PendingRecoverySafetyError::StorageReserved.into());
    }
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM client_offline_resets WHERE client_id = ? AND operation IS NOT NULL",
    )
    .bind(client.id.as_str())
    .fetch_one(&state.db_pool)
    .await?;
    if pending != 0 {
        return Err(PendingRecoverySafetyError::PendingOperation.into());
    }
    Ok(())
}

/// Caller must hold `state.client_mutations`; pending operations are rejected here.
pub async fn delete_writeback_locked(state: &AppState, client: &Client) -> Result<()> {
    ensure_storage_idle(state, client).await?;
    let mut spec = storage_spec(&state.db_pool, client).await?;
    let persisted_device = client
        .block_device
        .as_deref()
        .context("client has no persisted block device")?;
    anyhow::ensure!(
        persisted_device == spec.block_device().to_string_lossy(),
        "persisted block device does not match writeback dataset"
    );
    validate_unshared_storage(&state.db_pool, client.id.as_str(), &spec).await?;
    let selected_games = if client.use_game_disk {
        crate::core::reconciliation::stored_game_selection(&state.db_pool, client.id.as_str())
            .await?
    } else {
        Vec::new()
    };
    let use_game_disk = client.use_game_disk;
    let storage = state.application.storage.clone();
    let client_id = client.id.to_string();
    let game_clones = tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>(selected_owned_game_clones(
            storage.list_game_clones()?,
            &client_id,
            use_game_disk,
            &selected_games,
        ))
    })
    .await??;
    spec.chap = None;
    let mut operation = OfflineDeletion::new(spec, game_clones);
    persist_deletion(state, client.id.as_str(), &mut operation, false).await
}

/// Reject boot-time repair when persisted resource identities are shared.
/// Direct master volumes are intentionally shared; their target and backstore are not.
pub(crate) async fn validate_boot_storage_owner(state: &AppState, client: &Client) -> Result<()> {
    if state
        .application
        .client_repository
        .has_other_storage_owner(client)
        .await?
    {
        return Err(PendingRecoverySafetyError::SharedStorage.into());
    }
    Ok(())
}

fn selected_owned_game_clones(
    records: Vec<super::storage_service::GameCloneRecord>,
    client_id: &str,
    use_game_disk: bool,
    selected_masters: &[String],
) -> Vec<OwnedGameClone> {
    records
        .into_iter()
        .filter(|record| {
            record.client_id == client_id
                && use_game_disk
                && (selected_masters.is_empty()
                    || selected_masters.contains(&record.master_dataset))
        })
        .map(|record| OwnedGameClone {
            master_dataset: record.master_dataset,
            clone_dataset: record.clone_dataset,
        })
        .collect()
}

pub(crate) async fn validate_unshared_storage(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    spec: &ClientStorageSpec,
) -> Result<()> {
    let other: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clients WHERE id <> ? AND (block_device = ? OR block_store = ? OR writeback = ? OR target_iqn = ? OR master = ?)",
    )
    .bind(client_id)
    .bind(spec.block_device().to_string_lossy().as_ref())
    .bind(&spec.backstore)
    .bind(&spec.dataset)
    .bind(&spec.target_iqn)
    .bind(&spec.dataset)
    .fetch_one(pool)
    .await?;
    if other != 0 {
        return Err(PendingRecoverySafetyError::SharedStorage.into());
    }
    Ok(())
}

async fn validate_deletion_owner(
    pool: &sqlx::SqlitePool,
    client: &Client,
    operation: &OfflineDeletion,
) -> Result<()> {
    let expected = storage_spec(pool, client).await?;
    anyhow::ensure!(
        operation.spec.client_id == client.id.as_str()
            && operation.spec.client_name == expected.client_name
            && operation.spec.source == expected.source
            && operation.spec.dataset == expected.dataset
            && operation.spec.backstore == expected.backstore
            && operation.spec.target_iqn == expected.target_iqn
            && client.block_device.as_deref()
                == Some(expected.block_device().to_string_lossy().as_ref()),
        "recovery journal storage identity does not match the client record"
    );
    Ok(())
}

async fn validate_assignment_storage(
    state: &AppState,
    id: &str,
    spec: &ClientStorageSpec,
) -> Result<()> {
    if spec.owns_dataset() {
        return validate_unshared_storage(&state.db_pool, id, spec).await;
    }
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM clients WHERE id <> ? AND (target_iqn = ? OR block_store = ?))",
    ).bind(id).bind(&spec.target_iqn).bind(&spec.backstore).fetch_one(&state.db_pool).await?;
    anyhow::ensure!(
        !shared,
        "client target or backstore is shared by another client"
    );
    Ok(())
}

pub(crate) async fn stage_assignment(
    state: &AppState,
    prior: ClientStorageSpec,
    desired: ClientStorageSpec,
    game_selection: Vec<String>,
) -> Result<crate::domain::storage::ClientStorage> {
    let id = prior.client_id.clone();
    validate_assignment_storage(state, &id, &prior).await?;
    validate_assignment_storage(state, &id, &desired).await?;
    let storage = state.application.storage.clone();
    let operation = tokio::task::spawn_blocking(move || {
        let exists = storage.volume_exists(&prior.dataset)?;
        let mut operation = OfflineAssignment::new(prior, desired, exists, game_selection);
        storage.inspect_assignment(&mut operation)?;
        Ok::<_, anyhow::Error>(operation)
    })
    .await??;
    let journal = serialize_assignment(&operation)?;
    let written = sqlx::query(
        "INSERT INTO client_offline_resets (client_id, fingerprint, operation) VALUES (?, '', ?)
         ON CONFLICT(client_id) DO UPDATE SET operation = excluded.operation
         WHERE client_offline_resets.operation IS NULL",
    )
    .bind(&id)
    .bind(journal)
    .execute(&state.db_pool)
    .await?;
    anyhow::ensure!(
        written.rows_affected() == 1,
        "client already has a pending storage operation"
    );
    let storage = state.application.storage.clone();
    let persistent: bool =
        sqlx::query_scalar("SELECT COALESCE(keep_writeback, 1) <> 0 FROM clients WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.db_pool)
            .await?;
    let operation = tokio::task::spawn_blocking(move || {
        let mut operation = operation;
        storage.prepare_assignment(&mut operation, persistent)?;
        Ok::<_, anyhow::Error>(operation)
    })
    .await??;
    sqlx::query("UPDATE client_offline_resets SET operation = ? WHERE client_id = ?")
        .bind(serialize_assignment(&operation)?)
        .bind(&id)
        .execute(&state.db_pool)
        .await?;
    let storage = state.application.storage.clone();
    tokio::task::spawn_blocking(move || storage.switch_assignment(&operation)).await?
}

fn serialize_assignment(operation: &OfflineAssignment) -> Result<String> {
    Ok(serde_json::to_string(&serde_json::json!({
        "kind": "offline_assignment", "version": 1, "operation": operation.journal(),
    }))?)
}

pub(crate) async fn finish_assignment(state: &AppState, id: &str) -> Result<()> {
    let journal: Option<String> =
        sqlx::query_scalar("SELECT operation FROM client_offline_resets WHERE client_id = ?")
            .bind(id)
            .fetch_one(&state.db_pool)
            .await?;
    let journal = journal.context("assignment journal is missing")?;
    let PendingJournal::Assignment(operation) =
        deserialize_pending_journal(serde_json::from_str(&journal)?)?
    else {
        bail!("pending operation is not an assignment");
    };
    recover_assignment(state, id, *operation, true).await
}

async fn recover_assignment(
    state: &AppState,
    id: &str,
    mut operation: OfflineAssignment,
    committed: bool,
) -> Result<()> {
    anyhow::ensure!(
        operation.prior.client_id == id && operation.desired.client_id == id,
        "assignment journal client mismatch"
    );
    validate_assignment_storage(state, id, &operation.prior).await?;
    validate_assignment_storage(state, id, &operation.desired).await?;
    let client = state
        .application
        .clients
        .get_by_string(id)
        .await?
        .context("client no longer exists")?;
    if committed {
        crate::persistence::repositories::client::replace_game_selection(
            &state.db_pool,
            id,
            &operation.game_selection,
        )
        .await?;
    } else {
        operation.prior.chap = crate::core::reconciliation::ensure_chap_credentials(
            &state.db_pool,
            id,
            &client.name,
            client.chap_enabled,
        )
        .await?;
    }
    let baseline = operation
        .desired_guid
        .clone()
        .zip(operation.desired_written)
        .map(|(guid, written)| CloneBaseline { guid, written });
    let storage = state.application.storage.clone();
    tokio::task::spawn_blocking(move || storage.recover_assignment(&operation, committed))
        .await??;
    clear_replacement_journal(&state.db_pool, id, committed, baseline.as_ref()).await
}

/// Clear the journal of a finished replacement. With `committed` the client has
/// a new disk, whose baseline is stored in the same transaction; without one,
/// the client counts as having saved changes. A rollback keeps the old disk
/// and with it the old baseline.
async fn clear_replacement_journal(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    committed: bool,
    baseline: Option<&CloneBaseline>,
) -> Result<()> {
    let mut transaction = pool.begin().await?;
    if committed {
        crate::persistence::repositories::client::store_baseline(
            &mut transaction,
            client_id,
            baseline,
        )
        .await?;
    }
    sqlx::query("UPDATE client_offline_resets SET operation = NULL WHERE client_id = ?")
        .bind(client_id)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

fn assignment_committed(client: &Client, operation: &OfflineAssignment) -> bool {
    let matches = |spec: &ClientStorageSpec| {
        client.name == spec.client_name
            && client.block_device.as_deref()
                == Some(spec.block_device().to_string_lossy().as_ref())
            && match &spec.source {
                StorageSource::Snapshot(snapshot) => client.snapshot.as_ref() == Some(snapshot),
                _ => client.snapshot.is_none() && client.master == spec.dataset,
            }
    };
    matches(&operation.desired) && !matches(&operation.prior)
}

/// The storage of a snapshot-backed client as its record describes it, with
/// its game disks and live CHAP credentials.
async fn reset_spec(state: &AppState, client: &Client) -> Result<ClientStorageSpec> {
    let client_id = client.id.as_str();
    let mut spec = storage_spec(&state.db_pool, client).await?;
    anyhow::ensure!(
        client.block_device.as_deref() == Some(spec.block_device().to_string_lossy().as_ref()),
        "persisted block device does not match writeback dataset"
    );
    validate_unshared_storage(&state.db_pool, client_id, &spec).await?;
    if spec.use_game_disk {
        spec.game_disks =
            crate::core::reconciliation::stored_game_selection(&state.db_pool, client_id).await?;
    }
    spec.chap = crate::core::reconciliation::ensure_chap_credentials(
        &state.db_pool,
        client_id,
        &spec.client_name,
        client.chap_enabled,
    )
    .await?;
    Ok(spec)
}

/// Stage and verify a replacement while retaining the old clone under a recovery journal.
/// The caller must hold the client mutation lock until this operation returns.
pub(crate) async fn reset_storage(state: &AppState, client_id: &str) -> Result<()> {
    let client = state
        .application
        .clients
        .get_by_string(client_id)
        .await?
        .context("client no longer exists")?;
    let spec = reset_spec(state, &client).await?;
    // The export of a switched-off client outlives its last run.
    if !state
        .application
        .nvmeof_boot
        .release_offline(&client.id)
        .await?
    {
        return Err(PendingRecoverySafetyError::ClientConnected.into());
    }

    let storage = state.application.storage.clone();
    let mut work = OfflineReplacement::new(spec);
    let mut journal = work.clone();
    journal.spec.chap = None;
    let check = OfflineDeletion::new(journal.spec.clone(), Vec::new());
    let storage_for_check = storage.clone();
    tokio::task::spawn_blocking(move || storage_for_check.ensure_offline_deletion(&check))
        .await??;
    let written = sqlx::query(
        "INSERT INTO client_offline_resets (client_id, fingerprint, operation) VALUES (?, '', ?)
         ON CONFLICT(client_id) DO UPDATE SET operation = excluded.operation
         WHERE client_offline_resets.operation IS NULL",
    )
    .bind(client_id)
    .bind(serde_json::to_string(&journal)?)
    .execute(&state.db_pool)
    .await?;
    anyhow::ensure!(
        written.rows_affected() == 1,
        "client already has a pending storage operation"
    );
    let storage_for_replace = storage.clone();
    let replacement = work.clone();
    let baseline =
        tokio::task::spawn_blocking(move || storage_for_replace.replace_offline(&replacement))
            .await??;

    journal.baseline.clone_from(&baseline);
    journal.committed = true;
    work.committed = true;
    sqlx::query("UPDATE client_offline_resets SET operation = ? WHERE client_id = ?")
        .bind(serde_json::to_string(&journal)?)
        .bind(client_id)
        .execute(&state.db_pool)
        .await?;
    tokio::task::spawn_blocking(move || storage.finish_offline_replacement(&work)).await??;
    clear_replacement_journal(&state.db_pool, client_id, true, baseline.as_ref()).await
}

async fn persist_deletion(
    state: &AppState,
    client_id: &str,
    operation: &mut OfflineDeletion,
    already_journaled: bool,
) -> Result<()> {
    let workflow: Arc<dyn LifecycleDeletionWorkflow> = Arc::new(SystemLifecycleDeletionWorkflow(
        state.application.storage.clone(),
    ));
    persist_deletion_with(
        &state.db_pool,
        client_id,
        operation,
        already_journaled,
        workflow,
    )
    .await
}

trait LifecycleDeletionWorkflow: Send + Sync + 'static {
    fn preflight(&self, operation: &OfflineDeletion) -> Result<()>;
    fn delete(&self, operation: &mut OfflineDeletion) -> Result<()>;
}

struct SystemLifecycleDeletionWorkflow(Arc<StorageService>);

impl LifecycleDeletionWorkflow for SystemLifecycleDeletionWorkflow {
    fn preflight(&self, operation: &OfflineDeletion) -> Result<()> {
        preflight_deletion(&self.0, operation)
    }

    fn delete(&self, operation: &mut OfflineDeletion) -> Result<()> {
        self.0.delete_offline(operation)
    }
}

async fn persist_deletion_with(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    operation: &mut OfflineDeletion,
    already_journaled: bool,
    workflow: Arc<dyn LifecycleDeletionWorkflow>,
) -> Result<()> {
    if !already_journaled {
        let work = operation.clone();
        let check = workflow.clone();
        tokio::task::spawn_blocking(move || check.preflight(&work)).await??;
        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES (?, '', ?) ON CONFLICT(client_id) DO UPDATE SET operation = excluded.operation")
            .bind(client_id)
            .bind(serialize_deletion_journal(operation)?)
            .execute(pool)
            .await?;
    }
    let work = operation.clone();
    let check = workflow.clone();
    tokio::task::spawn_blocking(move || check.preflight(&work)).await??;
    let mut work = operation.clone();
    let delete = workflow.clone();
    let (result, updated) = tokio::task::spawn_blocking(move || {
        let result = delete.delete(&mut work);
        (result, work)
    })
    .await?;
    *operation = updated;
    save_deletion_progress(pool, client_id, operation, result.is_ok()).await?;
    result.map(|_| ())
}

async fn save_deletion_progress(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    operation: &OfflineDeletion,
    succeeded: bool,
) -> Result<()> {
    sqlx::query("UPDATE client_offline_resets SET operation = CASE WHEN ? THEN NULL ELSE ? END, completed = ?, failures = CASE WHEN ? THEN 0 ELSE failures END, retry_after = CASE WHEN ? THEN 0 ELSE retry_after END, last_error = CASE WHEN ? THEN NULL ELSE last_error END WHERE client_id = ?")
        .bind(succeeded)
        .bind(serialize_deletion_journal(operation)?)
        .bind(if succeeded { 1 } else { 0 })
        .bind(succeeded)
        .bind(succeeded)
        .bind(succeeded)
        .bind(client_id)
        .execute(pool)
        .await?;
    Ok(())
}

fn preflight_deletion(storage: &StorageService, operation: &OfflineDeletion) -> Result<()> {
    storage.ensure_offline_deletion(operation)
}

pub async fn run(state: AppState, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {
                if let Err(error) = tick(&state).await {
                    tracing::error!(%error, "offline reset coordinator failed");
                }
            }
            _ = shutdown.changed() => break,
        }
    }
}

pub(super) async fn tick(state: &AppState) -> Result<()> {
    // Close expired boot handoffs first: an expired window is what allows the
    // offline timer to run again for the client in this same sweep.
    let probe: Arc<dyn super::boot_handoff_service::SessionProbe> = Arc::new(
        super::boot_handoff_service::SystemSessionProbe::new(state.application.storage.clone()),
    );
    if let Err(error) = super::boot_handoff_service::expire_due(
        &state.db_pool,
        probe,
        chrono::Utc::now().timestamp(),
    )
    .await
    {
        tracing::warn!(%error, "boot handoff expiry check failed");
    }
    let repository = ClientRepository::new(state.db_pool.clone());
    let clients = repository.find_all().await?;
    let pending: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT client_id FROM client_offline_resets WHERE operation IS NOT NULL OR offline_since IS NOT NULL OR failures > 0",
    ).fetch_all(&state.db_pool).await?.into_iter().collect();
    for client in clients {
        let eligible = !client.keep_writeback && client.has_snapshot();
        if !eligible && !pending.contains(client.id.as_str()) {
            continue;
        }
        let state = state.clone();
        tokio::spawn(async move { process_locked(state, client.id.to_string()).await }).await??;
    }
    Ok(())
}

async fn process_locked(state: AppState, client_id: String) -> Result<()> {
    // The detached child owns this guard through any spawn_blocking storage work.
    // Background polling must not queue behind user mutations or boot readiness.
    let Some(_guard) = state.client_mutations.try_lock_client(&client_id).await else {
        return Ok(());
    };
    // Whoever turned persistence off held this lock until it was confirmed.
    crate::persistence::repositories::client::restore_unverified_policy(
        &state.db_pool,
        Some(&client_id),
    )
    .await?;
    let id = crate::domain::ClientId::from_string(client_id.clone())?;
    let repository = ClientRepository::new(state.db_pool.clone());
    let current = repository
        .find_by_id(&id)
        .await?
        .with_context(|| format!("client '{client_id}' disappeared during lifecycle processing"))?;
    if let Err(error) = process(&state, &current).await {
        tracing::warn!(client_id, %error, "automatic client storage deletion deferred");
        let failures: Option<i64> =
            sqlx::query_scalar("SELECT failures FROM client_offline_resets WHERE client_id = ?")
                .bind(&client_id)
                .fetch_optional(&state.db_pool)
                .await?;
        if let Some(failures) = failures {
            sqlx::query("UPDATE client_offline_resets SET failures = failures + 1, retry_after = ?, last_error = ? WHERE client_id = ?")
                .bind(chrono::Utc::now().timestamp() + retry_delay(failures))
                .bind(format!("{error:#}"))
                .bind(&client_id)
                .execute(&state.db_pool)
                .await?;
        }
    }
    Ok(())
}

async fn process(state: &AppState, client: &Client) -> Result<()> {
    let has_identity_cache: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM client_identity_caches WHERE client_id=?)")
            .bind(client.id.as_str())
            .fetch_one(&state.db_pool)
            .await?;
    if has_identity_cache != 0 {
        return Ok(());
    }
    // The Super session owns the target and working clone. Suspending the
    // ordinary writeback lifecycle prevents it from trying to remove a target
    // that legitimately exports the session's backstore.
    if incomplete_super_session(state, client.id.as_str()).await? {
        clear_suspended_deletion_journal(&state.db_pool, client.id.as_str()).await?;
        return Ok(());
    }
    let settings = state.settings.read().await.clone();
    let now = chrono::Utc::now().timestamp();
    let eligible =
        !client.keep_writeback && client.snapshot.as_deref().is_some_and(|s| !s.is_empty());
    let fingerprint = lifecycle_fingerprint(state, client).await?;
    let saved = sqlx::query_as::<_, ResetState>(
        "SELECT fingerprint, offline_since, completed, failures, retry_after, operation FROM client_offline_resets WHERE client_id = ?",
    )
    .bind(client.id.as_str())
    .fetch_optional(&state.db_pool)
    .await?;
    let mut saved = saved.unwrap_or_default();
    let target = client.target_iqn.clone().unwrap_or_else(|| {
        format!(
            "{}:client.{}",
            settings.iscsi.target_prefix,
            client.name.trim().to_lowercase()
        )
    });
    let target_copy = target.clone();
    let storage = state.application.storage.clone();
    let connected =
        tokio::task::spawn_blocking(move || storage.target_connected_if_present(&target_copy))
            .await?
            .ok();
    // A client booted over NVMe/TCP has no iSCSI session. Unknown state must
    // not count as offline for either transport.
    let connected = match state
        .application
        .nvmeof_boot
        .boot_connection(&client.id)
        .await
    {
        Ok(Some(true)) => Some(true),
        Ok(_) => connected,
        Err(error) => {
            tracing::warn!(client_id = %client.id, "could not read the NVMe connection state: {error:#}");
            None
        }
    };
    // A session does not end the handoff, because iPXE opens one before the
    // system does. Only a check-in from Diskless Client, or the window, ends it.
    if connected == Some(true) {
        if let Some(handoff) =
            super::boot_handoff_service::load(&state.db_pool, client.id.as_str()).await?
        {
            if handoff.is_live_at(now) {
                super::boot_handoff_service::observe_session(
                    &state.db_pool,
                    client.id.as_str(),
                    &handoff.attempt_id,
                    now,
                )
                .await?;
            }
        }
    }
    // Only a confirmed-absent session can be explained by a boot in progress;
    // unknown state and an already-completed reset keep their existing paths.
    let handoff_live = match connected {
        Some(false) if !saved.completed => {
            super::boot_handoff_service::active(&state.db_pool, client.id.as_str(), now).await?
        }
        _ => false,
    };

    // Finish a journal before clearing a deadline or accepting new settings.
    if let Some(journal) = saved.operation.as_deref() {
        match deserialize_pending_journal(serde_json::from_str(journal)?)? {
            PendingJournal::Deletion(mut operation) => {
                validate_deletion_owner(&state.db_pool, client, &operation).await?;
                if now < saved.retry_after {
                    return Ok(());
                }
                validate_unshared_storage(&state.db_pool, client.id.as_str(), &operation.spec)
                    .await?;
                persist_deletion(state, client.id.as_str(), &mut operation, true).await?;
                return Ok(());
            }
            PendingJournal::Assignment(operation) => {
                if now >= saved.retry_after {
                    let committed = assignment_committed(client, &operation);
                    recover_assignment(state, client.id.as_str(), *operation, committed).await?;
                }
                return Ok(());
            }
            PendingJournal::Replacement(mut operation) => {
                validate_recovery_owner(&state.db_pool, client, &operation).await?;
                if connected == Some(true) {
                    if !operation.committed {
                        let storage = state.application.storage.clone();
                        let candidate = operation.clone();
                        if tokio::task::spawn_blocking(move || {
                            storage.replacement_is_attached(&candidate)
                        })
                        .await??
                        {
                            operation.committed = true;
                            sqlx::query(
                        "UPDATE client_offline_resets SET operation = ? WHERE client_id = ?",
                    )
                    .bind(serde_json::to_string(&operation)?)
                    .bind(client.id.as_str())
                    .execute(&state.db_pool)
                    .await?;
                        }
                    }
                    sqlx::query("UPDATE client_offline_resets SET offline_since = NULL, completed = 0, failures = 0, retry_after = 0 WHERE client_id = ?")
                .bind(client.id.as_str())
                .execute(&state.db_pool)
                .await?;
                    return Ok(());
                }
                if connected.is_none() {
                    return Ok(());
                }
                if now < saved.retry_after {
                    return Ok(());
                }
                let storage = state.application.storage.clone();
                let operations: Arc<dyn PendingRecoveryOperations> =
                    Arc::new(SystemPendingRecoveryOperations(storage));
                recover_pending_operation(&state.db_pool, client, &operation, operations).await?;
                saved.operation = None;
            }
        }
    }
    // The working copy of an open game-disk update session must survive the
    // client's reboots until an administrator saves or discards it. Checked
    // only for an offline client whose storage would otherwise be deleted.
    if eligible && client.use_game_disk && connected == Some(false) && !saved.completed {
        let storage = state.application.storage.clone();
        let client_id = client.id.to_string();
        if tokio::task::spawn_blocking(move || storage.client_has_game_update(&client_id)).await?? {
            return Ok(());
        }
    }
    if saved.fingerprint != fingerprint {
        saved = ResetState {
            fingerprint: fingerprint.clone(),
            ..Default::default()
        };
        sqlx::query("INSERT INTO client_offline_resets (client_id, fingerprint) VALUES (?, ?) ON CONFLICT(client_id) DO UPDATE SET fingerprint = excluded.fingerprint, offline_since = NULL, completed = 0, failures = 0, retry_after = 0, last_error = NULL")
            .bind(client.id.as_str())
            .bind(&fingerprint)
            .execute(&state.db_pool)
            .await?;
    }
    match decide_with_handoff(
        handoff_live,
        &saved,
        connected,
        eligible,
        now,
        i64::from(settings.client_lifecycle.non_persistent_reset_delay_minutes) * 60,
    ) {
        Decision::Cancel => {
            sqlx::query("UPDATE client_offline_resets SET offline_since = NULL, completed = 0, failures = 0, retry_after = 0 WHERE client_id = ?")
                .bind(client.id.as_str())
                .execute(&state.db_pool)
                .await?;
        }
        Decision::Start => {
            sqlx::query("UPDATE client_offline_resets SET offline_since = ? WHERE client_id = ?")
                .bind(now)
                .bind(client.id.as_str())
                .execute(&state.db_pool)
                .await?;
        }
        Decision::Wait => {}
        Decision::Delete => {
            if !state
                .application
                .nvmeof_boot
                .release_offline(&client.id)
                .await?
            {
                return Err(PendingRecoverySafetyError::ClientConnected.into());
            }
            delete_writeback_locked(state, client).await?;
            tracing::info!(client_id = %client.id, "non-persistent client storage deletion completed");
        }
    }
    Ok(())
}

pub(crate) async fn lifecycle_fingerprint(state: &AppState, client: &Client) -> Result<String> {
    let mut games =
        crate::core::reconciliation::stored_game_selection(&state.db_pool, client.id.as_str())
            .await?;
    games.sort();
    Ok(serde_json::to_string(&(
        &client.master,
        &client.snapshot,
        &client.writeback,
        &client.block_device,
        &client.block_store,
        &client.target_iqn,
        &client.name,
        client.keep_writeback,
        client.use_game_disk,
        games,
    ))?)
}

/// Manually retry a persisted storage recovery without starting a new reset.
#[derive(Debug, thiserror::Error)]
pub enum PendingRecoverySafetyError {
    #[error("client is connected; disconnect it before retrying recovery")]
    ClientConnected,
    #[error("client disk is exported over NVMe-oF; remove that export before retrying recovery")]
    NvmeExported,
    #[error("client has a pending storage operation")]
    PendingOperation,
    #[error("client storage is reserved by an installer session or hardware profile")]
    StorageReserved,
    #[error("client storage is shared with another client")]
    SharedStorage,
    #[error(
        "client has an incomplete Super session; finish or discard it before changing writeback storage"
    )]
    IncompleteSuperSession,
}

#[derive(Debug, thiserror::Error)]
enum PendingRecoveryError {
    #[error(transparent)]
    Safety(#[from] PendingRecoverySafetyError),
    #[error("storage recovery failed: {0:#}")]
    Attempt(#[source] anyhow::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

trait PendingRecoveryOperations: Send + Sync + 'static {
    fn target_connected(&self, target_iqn: &str) -> Result<bool>;
    fn device_exported(&self, device: &std::path::Path) -> Result<bool>;
    fn recover_offline(&self, operation: &OfflineReplacement) -> Result<()>;
}

struct SystemPendingRecoveryOperations(Arc<StorageService>);

impl PendingRecoveryOperations for SystemPendingRecoveryOperations {
    fn target_connected(&self, target_iqn: &str) -> Result<bool> {
        crate::infrastructure::iscsi::reconcile::target_has_active_sessions(target_iqn)
    }

    fn device_exported(&self, device: &std::path::Path) -> Result<bool> {
        crate::infrastructure::nvmeof::block_device_is_exported(device).map_err(Into::into)
    }

    fn recover_offline(&self, operation: &OfflineReplacement) -> Result<()> {
        self.0.recover_offline(operation)
    }
}

async fn validate_recovery_owner(
    pool: &sqlx::SqlitePool,
    client: &Client,
    operation: &OfflineReplacement,
) -> Result<()> {
    anyhow::ensure!(
        operation.spec.client_id == client.id.as_str(),
        "recovery journal client mismatch"
    );
    let expected = storage_spec(pool, client).await?;
    anyhow::ensure!(
        operation.spec.client_name == expected.client_name
            && operation.spec.source == expected.source
            && operation.spec.dataset == expected.dataset
            && operation.spec.backstore == expected.backstore
            && operation.spec.target_iqn == expected.target_iqn
            && client.block_device.as_deref()
                == Some(expected.block_device().to_string_lossy().as_ref()),
        "recovery journal storage identity does not match the client record"
    );
    validate_unshared_storage(pool, client.id.as_str(), &operation.spec).await
}

async fn recover_pending_operation(
    pool: &sqlx::SqlitePool,
    client: &Client,
    operation: &OfflineReplacement,
    operations: Arc<dyn PendingRecoveryOperations>,
) -> std::result::Result<(), PendingRecoveryError> {
    validate_recovery_owner(pool, client, operation)
        .await
        .map_err(PendingRecoveryError::Other)?;
    let device = client
        .block_device
        .as_deref()
        .or(client.block_store.as_deref())
        .ok_or_else(|| PendingRecoveryError::Other(anyhow::anyhow!("client has no disk")))?;
    let device = std::path::PathBuf::from(device);
    let mut operation = operation.clone();
    if client.chap_enabled {
        operation.spec.chap = crate::core::reconciliation::ensure_chap_credentials(
            pool,
            client.id.as_str(),
            &client.name,
            true,
        )
        .await
        .map_err(PendingRecoveryError::Other)?;
    }
    // Measured before the replacement was first exported, so still valid here.
    let (committed, baseline) = (operation.committed, operation.baseline.clone());
    let result = tokio::task::spawn_blocking(move || {
        if operations
            .target_connected(&operation.spec.target_iqn)
            .map_err(PendingRecoveryError::Other)?
        {
            return Err(PendingRecoverySafetyError::ClientConnected.into());
        }
        if operations
            .device_exported(&device)
            .map_err(PendingRecoveryError::Other)?
        {
            return Err(PendingRecoverySafetyError::NvmeExported.into());
        }
        operations
            .recover_offline(&operation)
            .map_err(PendingRecoveryError::Attempt)
    })
    .await
    .map_err(|error| PendingRecoveryError::Other(error.into()))?;
    result?;
    clear_replacement_journal(pool, client.id.as_str(), committed, baseline.as_ref())
        .await
        .map_err(PendingRecoveryError::Other)
}

async fn record_manual_recovery_failure(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    failures: i64,
    error: &anyhow::Error,
) -> Result<()> {
    sqlx::query("UPDATE client_offline_resets SET failures = failures + 1, retry_after = ?, last_error = ? WHERE client_id = ? AND operation IS NOT NULL")
        .bind(chrono::Utc::now().timestamp() + retry_delay(failures))
        .bind(format!("{error:#}"))
        .bind(client_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn retry_pending_recovery(state: &AppState, id: &str) -> Result<bool> {
    let Some((journal, failures)) = sqlx::query_as::<_, (Option<String>, i64)>(
        "SELECT operation, failures FROM client_offline_resets WHERE client_id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await?
    else {
        return Ok(false);
    };
    let Some(journal) = journal else {
        return Ok(false);
    };
    let parsed = deserialize_pending_journal(serde_json::from_str(&journal)?)?;
    let client_id = crate::domain::ClientId::from_string(id.to_owned())?;
    let client = ClientRepository::new(state.db_pool.clone())
        .find_by_id(&client_id)
        .await?
        .context("client no longer exists")?;
    if incomplete_super_session(state, id).await? {
        match parsed {
            PendingJournal::Deletion(_) => {
                clear_suspended_deletion_journal(&state.db_pool, id).await?;
                return Ok(false);
            }
            PendingJournal::Replacement(_) | PendingJournal::Assignment(_) => {
                return Err(PendingRecoverySafetyError::IncompleteSuperSession.into());
            }
        }
    }
    match parsed {
        PendingJournal::Deletion(mut operation) => {
            validate_deletion_owner(&state.db_pool, &client, &operation).await?;
            validate_unshared_storage(&state.db_pool, client.id.as_str(), &operation.spec).await?;
            if let Err(error) = persist_deletion(state, id, &mut operation, true).await {
                record_manual_recovery_failure(&state.db_pool, id, failures, &error).await?;
                return Err(error).context("storage deletion retry failed");
            }
            sqlx::query("UPDATE client_offline_resets SET failures = 0, retry_after = 0, last_error = NULL WHERE client_id = ? AND operation IS NULL")
            .bind(id)
            .execute(&state.db_pool)
            .await?;
            Ok(true)
        }
        PendingJournal::Assignment(operation) => {
            let committed = assignment_committed(&client, &operation);
            recover_assignment(state, id, *operation, committed).await?;
            Ok(true)
        }
        PendingJournal::Replacement(operation) => {
            validate_recovery_owner(&state.db_pool, &client, &operation).await?;
            let storage = state.application.storage.clone();
            let operations: Arc<dyn PendingRecoveryOperations> =
                Arc::new(SystemPendingRecoveryOperations(storage));
            match recover_pending_operation(&state.db_pool, &client, &operation, operations).await {
                Ok(()) => {}
                Err(PendingRecoveryError::Attempt(error)) => {
                    record_manual_recovery_failure(&state.db_pool, id, failures, &error).await?;
                    return Err(error).context("storage recovery retry failed");
                }
                Err(PendingRecoveryError::Safety(error)) => return Err(error.into()),
                Err(error) => return Err(error.into()),
            }

            sqlx::query("UPDATE client_offline_resets SET failures = 0, retry_after = 0, last_error = NULL WHERE client_id = ? AND operation IS NULL")
        .bind(id)
        .execute(&state.db_pool)
        .await?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::domain::ClientId;

    #[tokio::test]
    async fn background_processing_skips_busy_mutation_lock() {
        let (state, _, _, _) = crate::api::security_tests::setup().await;
        let guard = state.client_mutations.lock().await;
        // No client lookup or system inspection should run while mutations are busy.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            process_locked(state, "missing".into()),
        )
        .await
        .unwrap()
        .unwrap();
        drop(guard);
    }

    fn suspended_deletion_journal() -> String {
        serialize_deletion_journal(&OfflineDeletion::new(
            ClientStorageSpec {
                installer_iso: None,
                client_id: "client".into(),
                client_name: "pc".into(),
                source: StorageSource::Snapshot("pool/master@ready".into()),
                dataset: "pool/clients/pc".into(),
                backstore: "block_pc".into(),
                target_iqn: "iqn.test:pc".into(),
                lun: 0,
                use_game_disk: false,
                game_disks: Vec::new(),
                chap: None,
            },
            Vec::new(),
        ))
        .unwrap()
    }

    async fn client_with_super_session(
        session_state: crate::persistence::SuperSessionState,
    ) -> (AppState, Client) {
        let (state, _, _, _) = crate::api::security_tests::setup().await;
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, created_at, updated_at) VALUES ('image', 'pool/master', 'master', 'windows', 50, '/dev/zvol/pool/master', 'raw', 'ready', '2026-09-13T00:00:00+00:00', '2026-09-13T00:00:00+00:00')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, mode, created_at, updated_at) VALUES ('client', 'pc', '00:11:22:33:44:55', '192.168.1.101', 'pool/master', 'pool/master@ready', 'pool/clients/pc', '/dev/zvol/pool/clients/pc', 'block_pc', 'iqn.test:pc', 'super', '2026-09-13T00:00:00+00:00', '2026-09-13T00:00:00+00:00')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        state
            .application
            .super_sessions
            .insert(&crate::persistence::SuperSession {
                id: "session".into(),
                client_id: "client".into(),
                prior_image_id: "image".into(),
                prior_snapshot: Some("pool/master@ready".into()),
                working_origin_snapshot: Some("pool/master@ready".into()),
                working_clone: "pool/super-session".into(),
                installer_media_id: None,
                verification_only: false,
                state: session_state,
                resume_state: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        let client = ClientRepository::new(state.db_pool.clone())
            .find_by_id(&ClientId::from_string("client").unwrap())
            .await
            .unwrap()
            .expect("client should exist");
        (state, client)
    }

    #[tokio::test]
    async fn incomplete_super_session_suspends_the_ordinary_writeback_lifecycle() {
        let (state, client) =
            client_with_super_session(crate::persistence::SuperSessionState::Active).await;
        sqlx::query("INSERT INTO client_offline_resets (client_id, fingerprint, offline_since, failures, retry_after, last_error, operation) VALUES ('client', '', 100, 11, 999, 'stale failure', ?)")
            .bind(suspended_deletion_journal())
            .execute(&state.db_pool)
            .await
            .unwrap();

        process(&state, &client).await.unwrap();

        let (operation, failures, retry_after, last_error): (
            Option<String>,
            i64,
            i64,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT operation, failures, retry_after, last_error FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert!(operation.is_none(), "the stale journal must be cleared");
        assert_eq!((failures, retry_after, last_error), (0, 0, None));
    }

    #[tokio::test]
    async fn completed_super_session_does_not_suspend_the_lifecycle() {
        let (state, _) =
            client_with_super_session(crate::persistence::SuperSessionState::Completed).await;
        assert!(!incomplete_super_session(&state, "client").await.unwrap());
    }

    #[tokio::test]
    async fn retry_clears_a_deletion_suspended_by_an_active_super_session() {
        let (state, _) =
            client_with_super_session(crate::persistence::SuperSessionState::Active).await;
        sqlx::query("INSERT INTO client_offline_resets (client_id, fingerprint, offline_since, failures, retry_after, last_error, operation) VALUES ('client', '', 100, 11, 999, 'stale failure', ?)")
            .bind(suspended_deletion_journal())
            .execute(&state.db_pool)
            .await
            .unwrap();

        assert!(!retry_pending_recovery(&state, "client").await.unwrap());

        let operation: Option<String> = sqlx::query_scalar(
            "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert!(operation.is_none());
    }

    #[tokio::test]
    async fn retry_refuses_a_replacement_journal_during_an_active_super_session() {
        let (state, _) =
            client_with_super_session(crate::persistence::SuperSessionState::Active).await;
        let replacement = OfflineReplacement::new(ClientStorageSpec {
            installer_iso: None,
            client_id: "client".into(),
            client_name: "pc".into(),
            source: StorageSource::Snapshot("pool/master@ready".into()),
            dataset: "pool/clients/pc".into(),
            backstore: "block_pc".into(),
            target_iqn: "iqn.test:pc".into(),
            lun: 0,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap: None,
        });
        sqlx::query("INSERT INTO client_offline_resets (client_id, fingerprint, operation) VALUES ('client', '', ?)")
            .bind(serde_json::to_string(&replacement).unwrap())
            .execute(&state.db_pool)
            .await
            .unwrap();

        let error = retry_pending_recovery(&state, "client").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PendingRecoverySafetyError>(),
            Some(PendingRecoverySafetyError::IncompleteSuperSession)
        ));
        let operation: Option<String> = sqlx::query_scalar(
            "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert!(
            operation.is_some(),
            "a replacement journal must never be discarded silently"
        );
    }

    #[tokio::test]
    async fn manual_writeback_deletion_is_refused_during_an_active_super_session() {
        let (state, client) =
            client_with_super_session(crate::persistence::SuperSessionState::Active).await;
        let error = delete_writeback_locked(&state, &client).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PendingRecoverySafetyError>(),
            Some(PendingRecoverySafetyError::IncompleteSuperSession)
        ));
    }

    #[test]
    fn journal_envelope_and_legacy_formats_decode_safely() {
        let replacement = OfflineReplacement::new(ClientStorageSpec {
            installer_iso: None,
            client_id: "client".into(),
            client_name: "pc".into(),
            source: StorageSource::Snapshot("pool/master@ready".into()),
            dataset: "pool/client".into(),
            backstore: "block_client".into(),
            target_iqn: "iqn.test:client".into(),
            lun: 0,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap: None,
        });
        let encoded =
            serialize_deletion_journal(&OfflineDeletion::new(replacement.spec.clone(), Vec::new()))
                .unwrap();
        assert!(matches!(
            deserialize_pending_journal(serde_json::from_str(&encoded).unwrap()).unwrap(),
            PendingJournal::Deletion(_)
        ));
        assert!(matches!(
            deserialize_pending_journal(serde_json::to_value(&replacement).unwrap()).unwrap(),
            PendingJournal::Replacement(_)
        ));
        let deletion = OfflineDeletion::new(replacement.spec.clone(), Vec::new());
        assert!(matches!(
            deserialize_pending_journal(serde_json::to_value(deletion).unwrap()).unwrap(),
            PendingJournal::Deletion(_)
        ));
        for value in [
            serde_json::json!({"kind": "future_operation", "version": 1, "operation": {}}),
            serde_json::json!({"kind": DELETION_JOURNAL_KIND, "version": 2, "operation": {}}),
        ] {
            assert!(deserialize_pending_journal(value).is_err());
        }
    }

    #[test]
    fn clone_inventory_includes_only_selected_client_owned_games() {
        let records = vec![
            crate::application::storage_service::GameCloneRecord {
                master_dataset: "pool/games/a".into(),
                client_id: "client".into(),
                clone_dataset: "pool/games/client-a".into(),
                update_session: false,
            },
            crate::application::storage_service::GameCloneRecord {
                master_dataset: "pool/games/b".into(),
                client_id: "client".into(),
                clone_dataset: "pool/games/client-b".into(),
                update_session: false,
            },
            crate::application::storage_service::GameCloneRecord {
                master_dataset: "pool/games/a".into(),
                client_id: "other".into(),
                clone_dataset: "pool/games/other-a".into(),
                update_session: false,
            },
        ];
        let selected =
            selected_owned_game_clones(records.clone(), "client", true, &["pool/games/b".into()]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].clone_dataset, "pool/games/client-b");
        assert_eq!(
            selected_owned_game_clones(records.clone(), "client", true, &[]).len(),
            2,
            "an empty selection means all owned game clones when game disks are enabled"
        );
        assert!(selected_owned_game_clones(records, "client", false, &[]).is_empty());
    }

    #[tokio::test]
    async fn pending_deadline_and_replacement_journal_survive_database_restart() {
        let path = std::env::temp_dir().join(format!("diskless-reset-{}.db", uuid::Uuid::new_v4()));
        let url = format!("sqlite:{}?mode=rwc", path.display());
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO clients(id, name, mac, ip, master, created_at, updated_at) VALUES ('client', 'PC001', '00:11:22:33:44:55', '192.168.1.101', 'pool/master', '2026-09-13T00:00:00+00:00', '2026-09-13T00:00:00+00:00')")
            .execute(&pool)
            .await
            .unwrap();
        let op = OfflineReplacement::new(ClientStorageSpec {
            installer_iso: None,
            client_id: "client".into(),
            client_name: "PC001".into(),
            source: StorageSource::Snapshot("pool/master@ready".into()),
            dataset: "pool/pc001".into(),
            backstore: "block_pc001".into(),
            target_iqn: "iqn.test:pc001".into(),
            lun: 0,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap: None,
        });
        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, offline_since, retry_after, operation) VALUES ('client', 'unchanged', 100, 450, ?)")
            .bind(serde_json::to_string(&op).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let recovered = sqlx::query_as::<_, ResetState>("SELECT fingerprint, offline_since, completed, failures, retry_after, operation FROM client_offline_resets WHERE client_id = 'client'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            decide(&recovered, Some(false), true, 449, 300),
            Decision::Wait
        );
        assert_eq!(
            decide(&recovered, Some(false), true, 450, 300),
            Decision::Delete
        );
        let restored: OfflineReplacement =
            serde_json::from_str(recovered.operation.as_deref().unwrap()).unwrap();
        assert_eq!(restored.backup, op.backup);
        assert_eq!(restored.spec.dataset, "pool/pc001");
        assert!(!restored.committed);

        let repository = ClientRepository::new(pool.clone());
        let client_id = ClientId::from_string("client").unwrap();
        let mut client = repository
            .find_by_id(&client_id)
            .await
            .unwrap()
            .expect("client should exist");
        client.ip = "192.168.1.102".parse().unwrap();
        repository.update(&client).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM client_offline_resets WHERE client_id = 'client' AND offline_since = 100")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "a client edit must preserve the reset journal");
        pool.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn delete_requires_confirmed_offline_for_full_delay() {
        let state = ResetState {
            offline_since: Some(100),
            ..Default::default()
        };
        assert_eq!(decide(&state, Some(false), true, 399, 300), Decision::Wait);
        assert_eq!(
            decide(&state, Some(false), true, 400, 300),
            Decision::Delete
        );
        assert_eq!(decide(&state, None, true, 400, 300), Decision::Wait);
        assert_eq!(decide(&state, Some(true), true, 400, 300), Decision::Cancel);
        assert_eq!(
            decide(&state, Some(false), false, 400, 300),
            Decision::Cancel
        );
    }

    #[test]
    fn live_boot_handoff_suspends_the_offline_deadline() {
        let state = ResetState {
            offline_since: Some(100),
            ..Default::default()
        };
        // Without a handoff the deadline has long passed and the storage is
        // deleted; during a boot handoff the same state must not advance.
        assert_eq!(
            decide(&state, Some(false), true, 1000, 300),
            Decision::Delete
        );
        assert_eq!(
            decide_with_handoff(true, &state, Some(false), true, 1000, 300),
            Decision::Cancel
        );
        // An unarmed client still starts its timer once the window closes.
        assert_eq!(
            decide_with_handoff(false, &ResetState::default(), Some(false), true, 1000, 300),
            Decision::Start
        );
    }

    #[test]
    fn settings_changes_apply_to_pending_deadline() {
        let state = ResetState {
            offline_since: Some(100),
            ..Default::default()
        };
        assert_eq!(decide(&state, Some(false), true, 250, 300), Decision::Wait);
        assert_eq!(
            decide(&state, Some(false), true, 250, 120),
            Decision::Delete
        );
    }

    #[test]
    fn successful_deletion_is_not_repeated_until_next_connection() {
        let state = ResetState {
            offline_since: Some(100),
            completed: true,
            ..Default::default()
        };
        assert_eq!(decide(&state, Some(false), true, 1000, 300), Decision::Wait);
        assert_eq!(
            decide(&state, Some(true), true, 1000, 300),
            Decision::Cancel
        );
        assert_eq!(
            decide(&ResetState::default(), Some(false), true, 1000, 300),
            Decision::Start
        );
    }

    #[test]
    fn retries_respect_deadline_and_backoff_is_bounded() {
        let state = ResetState {
            offline_since: Some(100),
            retry_after: 500,
            ..Default::default()
        };
        assert_eq!(decide(&state, Some(false), true, 499, 300), Decision::Wait);
        assert_eq!(
            decide(&state, Some(false), true, 500, 300),
            Decision::Delete
        );
        assert_eq!(retry_delay(0), 30);
        assert_eq!(retry_delay(100), 960);
    }

    #[tokio::test]
    async fn cancelling_coordinator_wait_keeps_mutation_lock_until_storage_work_finishes() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let operation_lock = lock.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let coordinator = tokio::spawn(async move {
            let child = tokio::spawn(async move {
                let _guard = operation_lock.lock().await;
                let _ = started_tx.send(());
                tokio::task::spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_millis(100))
                })
                .await
                .unwrap();
            });
            child.await.unwrap();
        });

        started_rx.await.unwrap();
        coordinator.abort();
        assert!(lock.try_lock().is_err());
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(lock.try_lock().is_ok());
    }
}

#[cfg(test)]
mod pending_recovery_tests {
    use super::*;
    use crate::domain::storage::ClientStorageSpec;

    type ClientMetadataRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<String>,
        Option<String>,
    );
    use std::{
        path::Path,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    struct FakeLifecycleWorkflow {
        fail_preflight: AtomicBool,
        fail_delete: AtomicBool,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    impl LifecycleDeletionWorkflow for FakeLifecycleWorkflow {
        fn preflight(&self, _: &OfflineDeletion) -> Result<()> {
            self.calls.lock().unwrap().push("preflight");
            if self.fail_preflight.load(Ordering::SeqCst) {
                bail!("injected preflight failure");
            }
            Ok(())
        }

        fn delete(&self, operation: &mut OfflineDeletion) -> Result<()> {
            self.calls.lock().unwrap().push("delete");
            if !operation.removed_datasets.contains(&operation.spec.dataset) {
                operation
                    .removed_datasets
                    .push(operation.spec.dataset.clone());
            }
            if self.fail_delete.load(Ordering::SeqCst) {
                bail!("injected partial deletion failure");
            }
            Ok(())
        }
    }

    fn deletion_operation() -> OfflineDeletion {
        OfflineDeletion::new(
            ClientStorageSpec {
                installer_iso: None,
                client_id: "client".into(),
                client_name: "pc".into(),
                source: StorageSource::Snapshot("pool/master@ready".into()),
                dataset: "pool/clients/pc".into(),
                backstore: "block_pc".into(),
                target_iqn: "iqn.test:pc".into(),
                lun: 0,
                use_game_disk: true,
                game_disks: vec!["pool/games/game".into()],
                chap: None,
            },
            vec![OwnedGameClone {
                master_dataset: "pool/games/game".into(),
                clone_dataset: "pool/games/client-game".into(),
            }],
        )
    }

    async fn deletion_test_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO clients(id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, keep_writeback, use_game_disk, chap_enabled, chap_user, chap_secret, created_at, updated_at) VALUES ('client', 'pc', '00:11:22:33:44:55', '192.168.1.101', 'pool/master', 'pool/master@ready', 'pool/clients/pc', '/dev/zvol/pool/clients/pc', 'block_pc', 'iqn.test:pc', 1, 1, 1, 'synthetic-user', 'synthetic-secret', '2026-09-13T00:00:00+00:00', '2026-09-13T00:00:00+00:00')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO client_game_disks(client_id, master_dataset) VALUES ('client', 'pool/games/game')")
            .execute(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn journaled_deletion_checks_safety_and_keeps_metadata_on_failure() {
        let pool = deletion_test_pool().await;
        let workflow = Arc::new(FakeLifecycleWorkflow {
            fail_preflight: AtomicBool::new(true),
            fail_delete: AtomicBool::new(false),
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut operation = deletion_operation();

        assert!(
            persist_deletion_with(&pool, "client", &mut operation, false, workflow.clone(),)
                .await
                .is_err()
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            count, 0,
            "failed safety preflight must not journal or mutate"
        );
        assert_eq!(workflow.calls.lock().unwrap().as_slice(), ["preflight"]);

        workflow.fail_preflight.store(false, Ordering::SeqCst);
        workflow.fail_delete.store(true, Ordering::SeqCst);
        assert!(
            persist_deletion_with(&pool, "client", &mut operation, false, workflow.clone(),)
                .await
                .is_err()
        );
        assert_eq!(
            workflow.calls.lock().unwrap().as_slice(),
            ["preflight", "preflight", "preflight", "delete"]
        );
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(pending.is_some(), "storage failure retains durable intent");

        workflow.fail_delete.store(true, Ordering::SeqCst);
        assert!(
            persist_deletion_with(&pool, "client", &mut operation, true, workflow.clone(),)
                .await
                .is_err()
        );
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let PendingJournal::Deletion(restored) =
            deserialize_pending_journal(serde_json::from_str(pending.as_deref().unwrap()).unwrap())
                .unwrap()
        else {
            panic!("expected deletion journal");
        };
        assert_eq!(restored.removed_datasets, ["pool/clients/pc"]);

        workflow.fail_delete.store(false, Ordering::SeqCst);
        persist_deletion_with(
            &pool,
            "client",
            &mut restored.clone(),
            true,
            workflow.clone(),
        )
        .await
        .unwrap();
        let cleared: Option<String> = sqlx::query_scalar(
            "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(cleared.is_none());
        let metadata: ClientMetadataRow = sqlx::query_as(
            "SELECT snapshot, writeback, target_iqn, keep_writeback, use_game_disk, chap_user, chap_secret FROM clients WHERE id = 'client'",
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(
            metadata,
            (
                Some("pool/master@ready".into()),
                Some("pool/clients/pc".into()),
                Some("iqn.test:pc".into()),
                1,
                1,
                Some("synthetic-user".into()),
                Some("synthetic-secret".into())
            )
        );
        let selected: Vec<String> = sqlx::query_scalar(
            "SELECT master_dataset FROM client_game_disks WHERE client_id = 'client'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(selected, ["pool/games/game"]);
        assert!(workflow
            .calls
            .lock()
            .unwrap()
            .ends_with(&["preflight", "delete"]));
    }

    #[tokio::test]
    async fn failed_deletion_progress_is_durable_without_changing_client_metadata() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO clients(id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, keep_writeback, created_at, updated_at) VALUES ('client', 'pc', '00:11:22:33:44:55', '192.168.1.101', 'pool/master', 'pool/master@ready', 'pool/clients/pc', '/dev/zvol/pool/clients/pc', 'block_pc', 'iqn.test:pc', 1, '2026-09-13T00:00:00+00:00', '2026-09-13T00:00:00+00:00')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, failures, retry_after, operation) VALUES ('client', 'persisted', 2, 123, '{}')")
            .execute(&pool).await.unwrap();

        let mut operation = OfflineDeletion::new(
            ClientStorageSpec {
                installer_iso: None,
                client_id: "client".into(),
                client_name: "pc".into(),
                source: StorageSource::Snapshot("pool/master@ready".into()),
                dataset: "pool/clients/pc".into(),
                backstore: "block_pc".into(),
                target_iqn: "iqn.test:pc".into(),
                lun: 0,
                use_game_disk: false,
                game_disks: Vec::new(),
                chap: None,
            },
            Vec::new(),
        );
        // Mirrors a fake storage adapter that completed one deletion step then failed.
        operation.removed_datasets.push("pool/clients/pc".into());
        save_deletion_progress(&pool, "client", &operation, false)
            .await
            .unwrap();

        let (journal, completed, failures, retry_after): (Option<String>, i64, i64, i64) =
            sqlx::query_as("SELECT operation, completed, failures, retry_after FROM client_offline_resets WHERE client_id = 'client'")
                .fetch_one(&pool).await.unwrap();
        let PendingJournal::Deletion(restored) =
            deserialize_pending_journal(serde_json::from_str(journal.as_deref().unwrap()).unwrap())
                .unwrap()
        else {
            panic!("expected deletion journal");
        };
        assert_eq!(restored.removed_datasets, operation.removed_datasets);
        assert_eq!((completed, failures, retry_after), (0, 2, 123));
        let metadata: (Option<String>, Option<String>, Option<String>, i64) = sqlx::query_as(
            "SELECT snapshot, writeback, target_iqn, keep_writeback FROM clients WHERE id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            metadata,
            (
                Some("pool/master@ready".into()),
                Some("pool/clients/pc".into()),
                Some("iqn.test:pc".into()),
                1
            )
        );
    }

    #[derive(Default)]
    struct FakeRecoveryOperations {
        connected: bool,
        exported: bool,
        fail_recovery: bool,
        recovery_called: AtomicBool,
    }

    impl PendingRecoveryOperations for FakeRecoveryOperations {
        fn target_connected(&self, _: &str) -> Result<bool> {
            Ok(self.connected)
        }

        fn device_exported(&self, _: &Path) -> Result<bool> {
            Ok(self.exported)
        }

        fn recover_offline(&self, _: &OfflineReplacement) -> Result<()> {
            self.recovery_called.store(true, Ordering::SeqCst);
            if self.fail_recovery {
                bail!("injected recovery failure");
            }
            Ok(())
        }
    }

    fn operation(client_id: &str) -> OfflineReplacement {
        OfflineReplacement::new(ClientStorageSpec {
            installer_iso: None,
            client_id: client_id.to_owned(),
            client_name: "client".into(),
            source: StorageSource::Snapshot("pool/master@ready".into()),
            dataset: "pool/client".into(),
            backstore: "block_client".into(),
            target_iqn: "iqn.test:client".into(),
            lun: 0,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap: None,
        })
    }

    fn client(id: &str) -> Client {
        Client {
            installer_media_id: None,
            id: crate::domain::ClientId::from_string(id.to_owned()).unwrap(),
            name: "client".into(),
            mac: crate::domain::MacAddress::parse("00:11:22:33:44:55").unwrap(),
            ip: "192.168.1.101".parse().unwrap(),
            master: "pool/master".into(),
            enabled: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            snapshot: Some("pool/master@ready".into()),
            block_store: Some("block_client".into()),
            target_iqn: Some("iqn.test:client".into()),
            writeback: Some("pool/client".into()),
            last_modified: None,
            block_device: Some("/dev/zvol/pool/client".into()),
            status: crate::domain::ClientStatus::Offline,
            mode: crate::domain::BootMode::Normal,
            pxe_mode: crate::domain::PxeMode::Uefi,
            keep_writeback: false,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_user: None,
            chap_secret: None,
            chap_enabled: false,
        }
    }

    async fn pending_pool(operation: &OfflineReplacement) -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO clients(id, name, mac, ip, master, created_at, updated_at) VALUES ('client', 'PC001', '00:11:22:33:44:55', '192.168.1.101', 'pool/master', '2026-09-13T00:00:00+00:00', '2026-09-13T00:00:00+00:00')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, failures, retry_after, operation, last_error) VALUES ('client', 'fingerprint', 2, 123, ?, 'previous failure')")
            .bind(serde_json::to_string(operation).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn shared_recovery_clears_only_the_journal_after_success() {
        let operation = operation("client");
        let pool = pending_pool(&operation).await;
        let operations = Arc::new(FakeRecoveryOperations::default());

        recover_pending_operation(&pool, &client("client"), &operation, operations.clone())
            .await
            .unwrap();

        let state: (Option<String>, i64, i64, Option<String>) = sqlx::query_as(
            "SELECT operation, failures, retry_after, last_error FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(state.0, None);
        assert_eq!(
            (state.1, state.2, state.3.as_deref()),
            (2, 123, Some("previous failure"))
        );
        assert!(operations.recovery_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn shared_recovery_rejects_unsafe_or_foreign_journals_without_mutation() {
        for (client_id, connected, exported, expected_safety_error) in [
            ("client", true, false, Some(true)),
            ("client", false, true, Some(false)),
            ("another-client", false, false, None),
        ] {
            let operation = operation(client_id);
            let pool = pending_pool(&operation).await;
            let operations = Arc::new(FakeRecoveryOperations {
                connected,
                exported,
                ..Default::default()
            });

            let result =
                recover_pending_operation(&pool, &client("client"), &operation, operations.clone())
                    .await;

            match (expected_safety_error, result) {
                (Some(true), Err(error)) => {
                    assert!(matches!(
                        &error,
                        PendingRecoveryError::Safety(PendingRecoverySafetyError::ClientConnected)
                    ));
                }
                (Some(false), Err(error)) => {
                    assert!(matches!(
                        &error,
                        PendingRecoveryError::Safety(PendingRecoverySafetyError::NvmeExported)
                    ));
                }
                (None, Err(error)) => assert!(error.to_string().contains("client mismatch")),
                _ => panic!("recovery unexpectedly ran"),
            }
            let remaining: Option<String> = sqlx::query_scalar(
                "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(remaining.is_some());
            assert!(!operations.recovery_called.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn failed_storage_recovery_retains_its_journal() {
        let operation = operation("client");
        let pool = pending_pool(&operation).await;
        let operations = Arc::new(FakeRecoveryOperations {
            fail_recovery: true,
            ..Default::default()
        });

        let result =
            recover_pending_operation(&pool, &client("client"), &operation, operations).await;

        assert!(matches!(result, Err(PendingRecoveryError::Attempt(_))));
        let remaining: Option<String> = sqlx::query_scalar(
            "SELECT operation FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(remaining.is_some());
    }

    #[tokio::test]
    async fn manual_storage_failure_records_backoff_without_clearing_journal() {
        let operation = operation("client");
        let pool = pending_pool(&operation).await;
        let before = chrono::Utc::now().timestamp();

        record_manual_recovery_failure(&pool, "client", 2, &anyhow::anyhow!("recovery failed"))
            .await
            .unwrap();

        let state: (Option<String>, i64, i64, Option<String>) = sqlx::query_as(
            "SELECT operation, failures, retry_after, last_error FROM client_offline_resets WHERE client_id = 'client'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(state.0.is_some());
        assert_eq!(state.1, 3);
        assert!(
            (before + retry_delay(2)..=chrono::Utc::now().timestamp() + retry_delay(2))
                .contains(&state.2)
        );
        assert_eq!(state.3.as_deref(), Some("recovery failed"));
    }
}
