use crate::{
    application::{
        image_service::ImageService, installer_media_service::InstallerMediaService, StorageService,
    },
    config::RuntimeConfig,
    core::{config::Settings, image::ImageKind},
    domain::{
        client::{BootMode, Client, ClientId, ClientStatus},
        storage::{ClientStorageSpec, StorageSource},
    },
    infrastructure::iscsi::{ChapCredentials, IscsiProvisioner},
    persistence::{
        ClientRepository, InstallerMedia, InstallerMediaRepository, SuperSession,
        SuperSessionRepository, SuperSessionState,
    },
    state::ClientMutationLocks,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::sync::Arc;
use uuid::Uuid;

/// Operational prerequisites that callers can resolve without changing media.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SuperSessionConflict {
    #[error("Client must be enabled and offline to start Super mode")]
    ClientUnavailable,
    #[error("Client has an active iSCSI session. Shut it down before starting Super mode")]
    ActiveSession,
    #[error("Client storage recovery is pending. Retry that recovery first")]
    StorageRecovery,
    #[error(
        "An unfinished installation owns this client's disk. Resolve installer recovery first"
    )]
    InstallationRecovery,
    #[error("Enter a valid snapshot name")]
    InvalidSnapshotName,
    #[error("A snapshot with this name already exists on the image")]
    SnapshotNameTaken,
    #[error("This Super session was started by an older version and cannot be saved. Discard it and start a new one")]
    CannotSave,
}

/// Marks a save that was refused before anything changed on the image.
#[derive(Debug, thiserror::Error)]
#[error("Windows candidate safety verification failed")]
struct UnsafeWindowsDisk;

fn can_change_super_storage(status: &ClientStatus) -> bool {
    // Ready and Provisioning are saved provisioning states. Callers must
    // independently verify that the client has no active storage session.
    matches!(
        status,
        ClientStatus::Offline | ClientStatus::Ready | ClientStatus::Provisioning
    )
}

/// Coordinates Super sessions backed by a checkpointed master or a working clone.
/// Verification-only sessions attach a read-only installer ISO to their clone.
#[derive(Clone)]
pub struct SuperClientService {
    clients: ClientRepository,
    media: InstallerMediaRepository,
    sessions: SuperSessionRepository,
    images: ImageService,
    storage: Arc<StorageService>,
    iscsi: Arc<dyn IscsiProvisioner>,
    config: RuntimeConfig,
    settings: Settings,
    media_service: InstallerMediaService,
    mutation_locks: ClientMutationLocks,
    #[cfg(test)]
    volume_safety: Option<Arc<tests::FakeVolumeSafety>>,
}

/// Dependencies required to construct a [`SuperClientService`].
pub struct SuperClientServiceDeps {
    pub clients: ClientRepository,
    pub media: InstallerMediaRepository,
    pub sessions: SuperSessionRepository,
    pub images: ImageService,
    pub storage: Arc<StorageService>,
    pub iscsi: Arc<dyn IscsiProvisioner>,
    pub config: RuntimeConfig,
    pub settings: Settings,
    pub media_service: InstallerMediaService,
    pub mutation_locks: ClientMutationLocks,
}

impl SuperClientService {
    pub fn new(deps: SuperClientServiceDeps) -> Self {
        Self {
            clients: deps.clients,
            media: deps.media,
            sessions: deps.sessions,
            images: deps.images,
            storage: deps.storage,
            iscsi: deps.iscsi,
            config: deps.config,
            settings: deps.settings,
            media_service: deps.media_service,
            mutation_locks: deps.mutation_locks,
            #[cfg(test)]
            volume_safety: None,
        }
    }

    /// Start an installer session, or an explicitly confirmed disposable verification session.
    pub async fn enter(
        &self,
        client_id: &str,
        verification_only: bool,
        confirmed: bool,
    ) -> Result<SuperSession> {
        if verification_only && !confirmed {
            bail!("verification-only sessions require explicit confirmation");
        }
        let guard = self.mutation_locks.lock_client(client_id).await;
        let service = self.clone();
        let client_id = client_id.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            runtime.block_on(async move {
                let session = service.enter_locked(&client_id, verification_only).await?;
                service
                    .restore_custom_menu_backup(&session.client_id)
                    .await?;
                Ok(session)
            })
        })
        .await
        .context("Super-session worker failed")?
    }

    pub async fn save(&self, client_id: &str, snapshot_name: Option<String>) -> Result<()> {
        let guard = self.mutation_locks.lock_client(client_id).await;
        let service = self.clone();
        let operation_client_id = client_id.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            runtime.block_on(async move {
                service
                    .finish_locked(&operation_client_id, true, snapshot_name.as_deref())
                    .await?;
                service
                    .restore_custom_menu_backup(&operation_client_id)
                    .await
            })
        })
        .await
        .context("Super-session save worker failed")?
    }

    pub async fn discard(&self, client_id: &str) -> Result<()> {
        let guard = self.mutation_locks.lock_client(client_id).await;
        let service = self.clone();
        let operation_client_id = client_id.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            runtime.block_on(async move {
                service
                    .finish_locked(&operation_client_id, false, None)
                    .await?;
                service
                    .restore_custom_menu_backup(&operation_client_id)
                    .await
            })
        })
        .await
        .context("Super-session discard worker failed")?
    }

    /// Explicitly exit an unmanaged legacy Super client into the chosen image snapshot.
    pub async fn exit_legacy(&self, client_id: &str, selected_snapshot: &str) -> Result<Client> {
        let guard = self.mutation_locks.lock_client(client_id).await;
        let service = self.clone();
        let client_id = client_id.to_owned();
        let selected_snapshot = selected_snapshot.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            runtime.block_on(async move {
                let client = service
                    .exit_legacy_locked(&client_id, &selected_snapshot)
                    .await?;
                service.restore_custom_menu_backup(&client_id).await?;
                Ok(client)
            })
        })
        .await
        .context("legacy Super exit worker failed")?
    }

    async fn exit_legacy_locked(&self, client_id: &str, selected_snapshot: &str) -> Result<Client> {
        self.validate_no_conflicting_disk_owner(client_id).await?;
        let id = ClientId::from_string(client_id.to_owned()).map_err(anyhow::Error::from)?;
        let client = self
            .clients
            .find_by_id(&id)
            .await?
            .context("client does not exist")?;
        anyhow::ensure!(
            client.status != ClientStatus::Online,
            "client must be offline before legacy Super exit"
        );
        let target = client
            .target_iqn
            .as_deref()
            .context("client has no persisted target")?;
        anyhow::ensure!(
            self.iscsi
                .active_session_peer_ips(target, &client.name)?
                .is_empty(),
            "legacy Super exit requires no active iSCSI sessions"
        );
        self.validate_no_pending_storage_recovery(client_id).await?;
        let pending: Option<(String,)> =
            sqlx::query_as("SELECT selected_snapshot FROM legacy_super_exits WHERE client_id = ?")
                .bind(client_id)
                .fetch_optional(self.sessions.pool())
                .await?;
        if client.mode != BootMode::Super {
            if let Some((chosen,)) = pending {
                anyhow::ensure!(
                    client.snapshot.as_deref() == Some(chosen.as_str())
                        && selected_snapshot == chosen,
                    "a different legacy exit is pending; retry it with its recorded snapshot"
                );
                let spec = self.normal_spec(&client).await?;
                let storage_state = self.storage.reconcile_client_storage(&spec)?;
                if storage_state.zfs_present {
                    self.storage.validate_unmounted(&spec.dataset)?;
                    anyhow::ensure!(
                        self.storage.clone_origin(&spec.dataset)?.as_deref()
                            == Some(chosen.as_str()),
                        "normal client clone does not match the recorded legacy-exit snapshot"
                    );
                }
                self.storage.ensure_client_storage_for_boot(&spec)?;
                let storage_state = self.storage.reconcile_client_storage(&spec)?;
                anyhow::ensure!(
                    storage_state.zfs_present && storage_state.iscsi_present,
                    "normal client storage is not ready for legacy-exit recovery"
                );
                anyhow::ensure!(
                    self.storage.clone_origin(&spec.dataset)?.as_deref() == Some(chosen.as_str()),
                    "recovered client clone does not match the recorded legacy-exit snapshot"
                );
                sqlx::query("DELETE FROM legacy_super_exits WHERE client_id = ?")
                    .bind(client_id)
                    .execute(self.sessions.pool())
                    .await?;
                return Ok(client);
            }
            bail!("client is not in legacy Super mode");
        }
        anyhow::ensure!(
            self.sessions
                .get_for_client(client_id)
                .await?
                .map_or(true, |session| session.state
                    == SuperSessionState::Completed),
            "client has a managed Super session; finish it through the Super-session controls"
        );
        anyhow::ensure!(
            selected_snapshot.starts_with(&format!("{}@", client.master)),
            "selected snapshot must belong to the client's assigned image"
        );
        self.storage
            .validate_unmounted(&client.master)
            .context("legacy Super master must be unmounted")?;
        let image = self.images.get(&client.master).await?;
        let snapshot_name = selected_snapshot
            .strip_prefix(&format!("{}@", client.master))
            .context("selected snapshot must belong to the client's assigned image")?;
        anyhow::ensure!(
            self.images
                .snapshots(&image.id)
                .await?
                .iter()
                .any(|snapshot| snapshot.name == snapshot_name),
            "selected snapshot does not exist"
        );

        let now = chrono::Utc::now().to_rfc3339();
        let prior_snapshot = client.snapshot.clone();
        if let Some((chosen,)) = pending.as_ref() {
            anyhow::ensure!(
                chosen == selected_snapshot,
                "a different legacy exit is already pending"
            );
        } else {
            sqlx::query("INSERT INTO legacy_super_exits(client_id, prior_master, prior_snapshot, selected_snapshot, state, last_error, created_at, updated_at) VALUES (?, ?, ?, ?, 'pending', NULL, ?, ?)")
                .bind(client_id).bind(&client.master).bind(&prior_snapshot).bind(selected_snapshot).bind(&now).bind(&now)
                .execute(self.sessions.pool()).await.context("failed to persist legacy-exit recovery record")?;
        }
        let mut normal = client.clone();
        normal.mode = BootMode::Normal;
        normal.snapshot = Some(selected_snapshot.to_owned());
        let spec = self.normal_spec(&normal).await?;
        let backstore = client
            .block_store
            .as_deref()
            .context("legacy client has no backstore")?;
        let storage = match self.storage.exit_legacy_super(
            target,
            backstore,
            &spec,
            selected_snapshot,
        ) {
            Ok(storage) => storage,
            Err(error) => {
                sqlx::query("UPDATE legacy_super_exits SET state = 'recovery_required', last_error = ?, updated_at = ? WHERE client_id = ?")
                    .bind(format!("{error:#}")).bind(chrono::Utc::now().to_rfc3339()).bind(client_id)
                    .execute(self.sessions.pool()).await?;
                return Err(error).context("legacy Super exit failed; recovery record retained");
            }
        };
        normal.block_device = Some(storage.volume.block_device.to_string_lossy().into_owned());
        normal.block_store = Some(storage.volume.backstore.clone());
        normal.target_iqn = Some(storage.volume.target_iqn.clone());
        normal.writeback = Some(storage.volume.dataset.clone());
        normal.updated_at = chrono::Utc::now();
        self.clients.update(&normal).await?;
        sqlx::query("DELETE FROM legacy_super_exits WHERE client_id = ?")
            .bind(client_id)
            .execute(self.sessions.pool())
            .await
            .context("normal assignment is ready but legacy-exit journal cleanup failed")?;
        Ok(normal)
    }

    /// Reconcile durable sessions after startup or on an explicit retry.
    pub async fn recover_incomplete(&self) -> Result<()> {
        let mut failures = Vec::new();
        for session in self.sessions.list_incomplete().await? {
            let client_id = session.client_id.clone();
            let guard = self.mutation_locks.lock_client(&session.client_id).await;
            let service = self.clone();
            let runtime = tokio::runtime::Handle::current();
            let result = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                runtime.block_on(async move {
                    let recovery = service.recover_one(session).await;
                    let backup = service.restore_custom_menu_backup(&client_id).await;
                    match (recovery, backup) {
                        (Ok(()), Ok(())) => Ok(()),
                        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
                        (Err(error), Err(backup_error)) => Err(error).context(format!(
                            "custom menu restoration after recovery also failed: {backup_error:#}"
                        )),
                    }
                })
            })
            .await
            .context("Super-session recovery worker failed")?;
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
        }
        let legacy_exits: Vec<(String, String)> = sqlx::query_as(
            "SELECT client_id, selected_snapshot FROM legacy_super_exits ORDER BY created_at, client_id",
        )
        .fetch_all(self.sessions.pool())
        .await?;
        for (client_id, selected_snapshot) in legacy_exits {
            let guard = self.mutation_locks.lock_client(&client_id).await;
            let service = self.clone();
            let runtime = tokio::runtime::Handle::current();
            let recovery_client_id = client_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                runtime.block_on(async move {
                    service
                        .exit_legacy_locked(&client_id, &selected_snapshot)
                        .await?;
                    service.restore_custom_menu_backup(&client_id).await
                })
            })
            .await
            .context("legacy Super exit recovery worker failed")?;
            if let Err(error) = result {
                tracing::warn!(client_id = %recovery_client_id, %error, "legacy Super exit recovery or custom menu restoration failed");
            }
        }
        let backed_up_menus: Vec<String> =
            sqlx::query_scalar("SELECT client_id FROM client_boot_menu_backups ORDER BY client_id")
                .fetch_all(self.sessions.pool())
                .await?;
        for client_id in backed_up_menus {
            let guard = self.mutation_locks.lock_client(&client_id).await;
            let service = self.clone();
            let runtime = tokio::runtime::Handle::current();
            let menu_client_id = client_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                runtime.block_on(service.restore_custom_menu_backup(&client_id))
            })
            .await
            .context("custom menu backup recovery worker failed")?;
            if let Err(error) = result {
                failures.push(format!(
                    "client {menu_client_id} custom menu backup recovery failed: {error:#}"
                ));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            bail!(
                "{} Super-session recovery operation(s) remain pending: {}",
                failures.len(),
                failures.join("; ")
            )
        }
    }

    pub async fn restore_custom_menu_backup(&self, client_id: &str) -> Result<()> {
        let id = ClientId::from_string(client_id.to_owned()).map_err(anyhow::Error::from)?;
        let client = self
            .clients
            .find_by_id(&id)
            .await?
            .context("session client disappeared while restoring its custom menu")?;
        let session = self.sessions.get_for_client(client_id).await?;
        if session
            .as_ref()
            .is_some_and(|session| session.state != SuperSessionState::Completed)
        {
            return Ok(());
        }
        crate::application::client_boot::restore_legacy_client_menu_backup(
            &self.clients,
            &client,
            &self.settings,
        )
        .await
    }

    async fn recover_one(&self, mut session: SuperSession) -> Result<()> {
        if session.state == SuperSessionState::Active {
            let handed_off: Option<bool> = sqlx::query_scalar(
                "SELECT closed_at IS NULL OR state='published' FROM installation_sessions
                 WHERE json_extract(config_json,'$.super_session_id')=?
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(&session.id)
            .fetch_optional(self.sessions.pool())
            .await?;
            if handed_off == Some(true) {
                // An absent Super export is intentional until the handoff is closed or saved.
                return Ok(());
            }
        }
        self.validate_no_conflicting_disk_owner(&session.client_id)
            .await?;
        let client_id =
            ClientId::from_string(session.client_id.clone()).map_err(anyhow::Error::from)?;
        let client = self
            .clients
            .find_by_id(&client_id)
            .await?
            .context("session client was deleted")?;
        if session.state != SuperSessionState::Active {
            anyhow::ensure!(
                can_change_super_storage(&client.status),
                "cannot recover Super session while client is online"
            );
        }
        let prior_image = self.images.get(&session.prior_image_id).await?;
        let (working_dataset, _) =
            session_working_clone_path(&prior_image.name, &session.working_clone)?;
        if session.working_clone != working_dataset {
            anyhow::ensure!(
                self.sessions
                    .set_working_clone(&session.id, session.state, &working_dataset)
                    .await?,
                "Super-session state changed while normalizing its working clone"
            );
            session.working_clone = working_dataset;
        }
        if session.state == SuperSessionState::RecoveryRequired {
            let action = session
                .resume_state
                .context("recovery record has no resumable operation")?;
            anyhow::ensure!(
                self.sessions
                    .transition_state(&session.id, SuperSessionState::RecoveryRequired, action)
                    .await?,
                "recovery state changed"
            );
            session.state = action;
        }
        let result = match session.state {
            SuperSessionState::Preparing => {
                let prepared = async {
                    self.validate_prior_storage_safe(&client, &session).await?;
                    let media_id = session.installer_media_id.as_deref();
                    anyhow::ensure!(
                        !session.verification_only || media_id.is_some(),
                        "verification session installer media is missing"
                    );
                    if let Some(media_id) = media_id {
                        self.media_service.verify_integrity(media_id).await?;
                    }
                    self.prepare_storage(&client, &session).await
                }
                .await;
                match prepared {
                    Ok(()) => {
                        anyhow::ensure!(
                            self.sessions
                                .activate_with_client_reservation(&session.id, &session.client_id)
                                .await?,
                            "session state changed during recovery"
                        );
                        return Ok(());
                    }
                    Err(error) => Err(error),
                }
            }
            SuperSessionState::Active => {
                self.verify_active_session(&client, &session).await?;
                anyhow::ensure!(
                    self.sessions
                        .set_client_boot_mode(&session.client_id, "super")
                        .await?,
                    "session client disappeared during recovery"
                );
                return Ok(());
            }
            SuperSessionState::Saving | SuperSessionState::Discarding => {
                let save = session.state == SuperSessionState::Saving;
                match self
                    .finish_storage(&session.client_id, &session, save)
                    .await
                {
                    Err(error) if error.downcast_ref::<UnsafeWindowsDisk>().is_some() => {
                        return Err(self.reopen_after_refused_save(&session, error).await);
                    }
                    finished => finished,
                }
            }
            SuperSessionState::RecoveryRequired | SuperSessionState::Completed => Ok(()),
        };
        match result {
            Ok(()) => {
                let expected = session.state;
                self.sessions
                    .transition_state(&session.id, expected, SuperSessionState::Completed)
                    .await?;
                Ok(())
            }
            Err(error) => {
                match self
                    .sessions
                    .transition_state(
                        &session.id,
                        session.state,
                        SuperSessionState::RecoveryRequired,
                    )
                    .await
                {
                    Ok(true) => Err(error)
                        .context("Super-session recovery failed; durable record retained"),
                    Ok(false) => Err(error).context(
                        "Super-session recovery failed and its recovery state changed concurrently",
                    ),
                    Err(recovery_error) => Err(error).context(format!(
                        "Super-session recovery failed and could not persist recovery state: {recovery_error:#}"
                    )),
                }
            }
        }
    }

    async fn verify_active_session(&self, client: &Client, session: &SuperSession) -> Result<()> {
        let media = match session.installer_media_id.as_deref() {
            Some(media_id) => Some(self.media_service.verify_integrity(media_id).await?),
            None => None,
        };
        self.verify_active_session_target(client, session, media.as_ref())
            .await
    }

    /// Validate a verification session against the real LUN and backing-resource state.
    pub async fn verify_boot_verification_target(
        &self,
        client: &Client,
        session: &SuperSession,
        media: &InstallerMedia,
    ) -> Result<()> {
        anyhow::ensure!(
            session.state == SuperSessionState::Active
                && session.verification_only
                && session.client_id == client.id.as_ref()
                && session.installer_media_id.as_deref() == Some(media.id.as_str()),
            "verification session does not match the selected media"
        );
        let image = self.images.get(&client.master).await?;
        anyhow::ensure!(
            client.mode == BootMode::Super
                && session.prior_image_id == image.id
                && session.prior_snapshot.as_deref() == client.snapshot.as_deref(),
            "verification session does not match the current client assignment"
        );
        self.verify_active_session_target(client, session, Some(media))
            .await
    }

    async fn verify_active_session_target(
        &self,
        client: &Client,
        session: &SuperSession,
        media: Option<&InstallerMedia>,
    ) -> Result<()> {
        if let Some((master, checkpoint)) = session.master_checkpoint() {
            anyhow::ensure!(
                client.master == master && self.images.has_super_checkpoint(master, checkpoint)?,
                "Super checkpoint is missing or the master assignment changed"
            );
        }
        if let Some((master, base)) = session.isolated_base() {
            anyhow::ensure!(
                client.master == master,
                "Super Client master assignment changed"
            );
            self.images
                .verify_super_working_volume(&session.working_clone, &format!("{master}@{base}"))?;
        }
        let mut spec = self.normal_spec(client).await?;
        spec.dataset = session.boot_dataset().to_owned();
        spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
        spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        let installer_iso = media.map(|media| media.managed_path.clone());
        let desired = StorageService::build_super_session_iscsi_spec(&spec, installer_iso)?;
        self.storage.verify_super_session_target(&desired)?;
        Ok(())
    }

    async fn prior_assignment(&self, client: &Client, session: &SuperSession) -> Result<Client> {
        let image = self.images.get(&session.prior_image_id).await?;
        let mut prior = client.clone();
        prior.master = image.name;
        prior.snapshot = session.prior_snapshot.clone();
        Ok(prior)
    }

    async fn validate_prior_storage_safe(
        &self,
        client: &Client,
        session: &SuperSession,
    ) -> Result<()> {
        let prior = self.prior_assignment(client, session).await?;
        let prior_storage = self.normal_spec(&prior).await?;
        self.validate_normal_storage_offline(&prior, &prior_storage)
    }

    fn validate_normal_storage_offline(
        &self,
        client: &Client,
        spec: &ClientStorageSpec,
    ) -> Result<()> {
        // Offline cleanup can remove a non-persistent writeback and its target.
        let disposable_writeback =
            !client.keep_writeback && matches!(spec.source, StorageSource::Snapshot(_));
        if !disposable_writeback || self.iscsi.target_exists(&spec.target_iqn)? {
            anyhow::ensure!(
                self.iscsi
                    .active_session_peer_ips(&spec.target_iqn, &client.name)?
                    .is_empty(),
                SuperSessionConflict::ActiveSession
            );
        }
        if !disposable_writeback || self.storage.volume_exists(&spec.dataset)? {
            self.storage
                .validate_unmounted(&spec.dataset)
                .context("assigned client storage must be unmounted before Super mode")?;
        }
        Ok(())
    }

    async fn validate_no_pending_storage_recovery(&self, client_id: &str) -> Result<()> {
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM client_offline_resets WHERE client_id = ? AND operation IS NOT NULL)",
        )
        .bind(client_id)
        .fetch_one(self.sessions.pool())
        .await?;
        anyhow::ensure!(!pending, SuperSessionConflict::StorageRecovery);
        Ok(())
    }

    async fn validate_no_conflicting_disk_owner(&self, client_id: &str) -> Result<()> {
        let installation: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM installation_sessions WHERE closed_at IS NULL AND (client_id = ?1 OR json_extract(config_json,'$.super_client_id')=?1 OR EXISTS (SELECT 1 FROM json_each(config_json, '$.regression_clients') WHERE value=?1)))")
            .bind(client_id).fetch_one(self.sessions.pool()).await?;
        anyhow::ensure!(!installation, SuperSessionConflict::InstallationRecovery);
        let identity: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM client_identity_caches WHERE client_id = ?)",
        )
        .bind(client_id)
        .fetch_one(self.sessions.pool())
        .await?;
        anyhow::ensure!(
            !identity,
            "remove or restore the client identity cache before changing Super mode"
        );
        Ok(())
    }

    async fn enter_locked(&self, client_id: &str, verification_only: bool) -> Result<SuperSession> {
        self.validate_no_conflicting_disk_owner(client_id).await?;
        let id = ClientId::from_string(client_id.to_owned()).map_err(anyhow::Error::from)?;
        let client = self
            .clients
            .find_by_id(&id)
            .await?
            .context("client does not exist")?;
        anyhow::ensure!(
            client.enabled && can_change_super_storage(&client.status),
            SuperSessionConflict::ClientUnavailable
        );
        anyhow::ensure!(
            client.mode == BootMode::Normal,
            "client is already in Super mode"
        );
        if let Some(existing) = self.sessions.get_for_client(client_id).await? {
            anyhow::ensure!(
                existing.state == SuperSessionState::Completed,
                "client already has an incomplete Super-session operation"
            );
        }
        self.validate_no_pending_storage_recovery(client_id).await?;
        let prior_storage = self.normal_spec(&client).await?;
        self.validate_normal_storage_offline(&client, &prior_storage)?;
        anyhow::ensure!(
            !self.clients.has_other_storage_owner(&client).await?,
            "client storage is shared with another client"
        );
        self.storage
            .validate_client_target_for_replacement(&prior_storage)
            .context("assigned client target is not safe to replace")?;

        let image = self.images.get(&client.master).await?;
        anyhow::ensure!(
            image.status == "ready" && matches!(image.kind, ImageKind::Master | ImageKind::Clone),
            "assigned image is not a ready image revision"
        );
        // Only an explicit verification session depends on installer media.
        let media = if verification_only {
            let media = self
                .media
                .get_default()
                .await?
                .context("no default installer media is configured")?;
            Some(self.media_service.verify_integrity(&media.id).await?)
        } else {
            None
        };
        crate::application::client_boot::backup_custom_client_menu(
            &self.clients,
            &client,
            &self.settings,
        )
        .await?;

        let session_id = Uuid::new_v4().to_string();
        // Reserve the master for incremental publication. Clients already
        // booting from its immutable snapshots keep their own storage.
        if !verification_only {
            self.sessions
                .ensure_exclusive_master(client_id, &image.name)
                .await?;
        }
        let source_snapshot_name = if !verification_only {
            format!("super-base-{}", session_id.replace('-', ""))
        } else {
            match client
                .snapshot
                .as_deref()
                .filter(|snapshot| !snapshot.trim().is_empty())
            {
                Some(assigned) => {
                    let (source, name) = assigned
                        .split_once('@')
                        .context("assigned snapshot is malformed")?;
                    anyhow::ensure!(
                        source == image.name,
                        "assigned snapshot does not belong to the assigned image"
                    );
                    name.to_owned()
                }
                None => format!("super-origin-{}", session_id.replace('-', "")),
            }
        };
        let origin_snapshot = format!("{}@{}", image.name, source_snapshot_name);
        let working_prefix = if verification_only {
            "super-"
        } else {
            "super-work-"
        };
        let working_name = format!("{working_prefix}{}", session_id.replace('-', ""));
        let (working_dataset, _) = session_working_clone_path(&image.name, &working_name)?;
        let now = Utc::now();
        let mut session = SuperSession {
            id: session_id.clone(),
            client_id: client_id.to_owned(),
            prior_image_id: image.id.clone(),
            prior_snapshot: client.snapshot.clone(),
            working_origin_snapshot: Some(origin_snapshot),
            working_clone: working_dataset.clone(),
            installer_media_id: media.as_ref().map(|media| media.id.clone()),
            verification_only,
            state: SuperSessionState::Preparing,
            resume_state: None,
            created_at: now,
            updated_at: now,
        };
        {
            let _guard = self.images.lock_master_mutations().await;
            let current = self.images.get(&image.id).await?;
            anyhow::ensure!(
                current.name == image.name && current.status == "ready",
                "assigned image changed while starting Super Client"
            );
            self.sessions
                .insert(&session)
                .await
                .context("failed to persist Super-session before storage changes")?;
        }

        let result = self.prepare_storage(&client, &session).await;
        match result {
            Ok(()) => {
                if self
                    .sessions
                    .activate_with_client_reservation(&session.id, client_id)
                    .await?
                {
                    session.state = SuperSessionState::Active;
                    Ok(session)
                } else {
                    self.sessions
                        .transition_state(
                            &session.id,
                            SuperSessionState::Preparing,
                            SuperSessionState::RecoveryRequired,
                        )
                        .await?;
                    bail!("Super-session state changed during activation")
                }
            }
            Err(error) => {
                let cleanup = self.cleanup_failed_entry(&client, &session).await;
                let next = if cleanup.is_ok() {
                    SuperSessionState::Completed
                } else {
                    SuperSessionState::RecoveryRequired
                };
                let transition = self
                    .sessions
                    .transition_state(&session.id, SuperSessionState::Preparing, next)
                    .await;
                match transition {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(error).context(
                            "Super-session activation failed; session state changed concurrently",
                        )
                    }
                    Err(recovery_error) => {
                        return Err(error).context(format!(
                            "Super-session activation failed and could not persist final state: {recovery_error:#}"
                        ))
                    }
                }
                match cleanup {
                    Ok(()) => {
                        Err(error).context("Super-session activation failed and was rolled back")
                    }
                    Err(cleanup_error) => Err(error).context(format!(
                        "activation failed; cleanup requires recovery: {cleanup_error:#}"
                    )),
                }
            }
        }
    }

    async fn prepare_storage(&self, client: &Client, session: &SuperSession) -> Result<()> {
        let source = self.images.get(&session.prior_image_id).await?;
        let (working_path, working_name) =
            session_working_clone_path(&source.name, &session.working_clone)?;
        let snapshot_name = session
            .working_origin_snapshot
            .as_deref()
            .and_then(|origin| origin.rsplit_once('@'))
            .filter(|(dataset, _)| *dataset == source.name)
            .map(|(_, name)| name)
            .context("session origin does not match the source image")?;
        let dataset = if let Some((master, _)) = session.master_checkpoint() {
            self.sessions
                .ensure_exclusive_master(&session.client_id, master)
                .await?;
            master.to_owned()
        } else if let Some((master, base)) = session.isolated_base() {
            self.sessions
                .ensure_exclusive_master(&session.client_id, master)
                .await?;
            self.images
                .prepare_super_working_volume(master, base, &working_path)?;
            working_path
        } else {
            self.ensure_snapshot(&source.id, snapshot_name)
                .await
                .context("failed to pin assigned image before clone")?;
            if self.images.get_optional(&working_path).await?.is_none() {
                self.images
                    .clone_image(&source.id, snapshot_name, &working_name)
                    .await
                    .context("failed to create session-owned working clone")?;
            }
            working_path
        };
        let mut spec = crate::application::client_storage_mapping::storage_spec_for_values(
            &self.config,
            &self.settings,
            client.id.to_string(),
            &client.name,
            &client.master,
            client.snapshot.as_deref(),
            client.use_game_disk,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        spec.target_iqn = client
            .target_iqn
            .clone()
            .context("client target is missing")?;
        spec.dataset = dataset;
        spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
        spec.backstore = format!("super_{}", working_name);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        spec.chap = chap(client);
        let installer_iso = match session.installer_media_id.as_deref() {
            Some(media_id) => Some(
                self.media_service
                    .verify_integrity(media_id)
                    .await?
                    .managed_path,
            ),
            None => None,
        };
        let target = StorageService::build_super_session_iscsi_spec(&spec, installer_iso.clone())?;
        anyhow::ensure!(
            !self.clients.has_other_storage_owner(client).await?,
            "client storage is shared with another client"
        );
        if self.iscsi.inspect_target(&target)?.is_ready() {
            if let Some((master, checkpoint)) = session.master_checkpoint() {
                anyhow::ensure!(
                    self.images.has_super_checkpoint(master, checkpoint)?,
                    "Super checkpoint is missing"
                );
            }
            return self.storage.verify_super_session_target(&target);
        }
        let normal = self.normal_spec(client).await?;
        if let Err(normal_error) = self.storage.validate_client_target_for_replacement(&normal) {
            self.storage
                .validate_super_session_target_for_replacement(&target)
                .with_context(|| format!("assigned client target is unsafe: {normal_error:#}"))?;
        }
        if let Some((master, checkpoint)) = session.master_checkpoint() {
            self.storage.validate_unmounted(master)?;
            self.iscsi.remove_target_with_backstores(
                &spec.target_iqn,
                std::slice::from_ref(&normal.backstore),
            )?;
            self.iscsi.remove_target(&spec.target_iqn)?;
            if !self.images.has_super_checkpoint(master, checkpoint)? {
                self.images.ensure_super_checkpoint(master, checkpoint)?;
            }
            anyhow::ensure!(
                self.images.has_super_checkpoint(master, checkpoint)?,
                "Super checkpoint was not created"
            );
        }
        self.storage
            .create_super_session_target(&spec, installer_iso)
            .context("failed to publish verified Super-session storage")?;
        self.storage
            .verify_super_session_target(&target)
            .context("published Super-session target did not verify")
    }

    async fn cleanup_failed_entry(&self, client: &Client, session: &SuperSession) -> Result<()> {
        let target = client
            .target_iqn
            .as_deref()
            .context("client target is missing")?;
        let backstores = StorageService::super_session_backstores(
            &session.client_id,
            &session.working_clone,
            session.installer_media_id.is_some(),
        );
        self.storage
            .remove_super_session_target(target, &backstores)?;
        if let Some((master, checkpoint)) = session.master_checkpoint() {
            if self.images.has_super_checkpoint(master, checkpoint)? {
                self.storage.validate_unmounted(master)?;
                self.images.rollback_super_checkpoint(master, checkpoint)?;
                self.images.remove_super_checkpoint(master, checkpoint)?;
            }
        }
        if let Some((master, base)) = session.isolated_base() {
            self.images.remove_super_working_volume(
                &session.working_clone,
                &format!("{master}@{base}"),
                None,
            )?;
            self.images.remove_super_checkpoint(master, base)?;
        }
        let normal = self.normal_spec(client).await?;
        self.storage
            .ensure_client_storage_for_boot(&normal)
            .context("failed to restore normal client target")?;
        if let Some(working) = self.images.get_optional(&session.working_clone).await? {
            self.images
                .delete(&working.id)
                .await
                .context("failed to remove session-owned working clone")?;
        }
        if session.publication_base().is_none() {
            self.remove_session_origin_snapshot(session).await?;
        }
        Ok(())
    }

    /// The caller holds the maintenance client's mutation lock and has reserved the disk.
    pub(crate) async fn detach_for_winpe(&self, session: &SuperSession) -> Result<()> {
        let id = ClientId::from_string(session.client_id.clone())?;
        let client = self
            .clients
            .find_by_id(&id)
            .await?
            .context("Super client is missing")?;
        anyhow::ensure!(
            can_change_super_storage(&client.status),
            "shut down the Super client first"
        );
        let (master, base) = session
            .isolated_base()
            .context("Super working clone is missing")?;
        self.images
            .verify_super_working_volume(&session.working_clone, &format!("{master}@{base}"))?;
        let mut spec = self.normal_spec(&client).await?;
        spec.dataset = session.working_clone.clone();
        spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
        spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        spec.installer_iso = None;
        anyhow::ensure!(
            self.iscsi
                .active_session_peer_ips(&spec.target_iqn, &client.name)?
                .is_empty(),
            "Super client still has an active iSCSI session"
        );
        let desired = StorageService::build_super_session_iscsi_spec(&spec, None)?;
        self.storage
            .validate_super_session_target_for_replacement(&desired)?;
        let owned = StorageService::super_session_backstores(
            &session.client_id,
            &session.working_clone,
            false,
        );
        self.storage
            .remove_super_session_target(&spec.target_iqn, &owned)?;
        self.check_windows_disk(&session.working_clone)
    }

    /// Restore the original export after the installer and verification exports are gone.
    pub(crate) async fn resume_after_winpe(&self, owner: &str, expected: &str) -> Result<()> {
        let session = self
            .sessions
            .get_for_client(owner)
            .await?
            .context("Super session is missing")?;
        anyhow::ensure!(
            session.id == expected && session.state == SuperSessionState::Active,
            "Super session changed during maintenance"
        );
        let id = ClientId::from_string(owner.to_owned())?;
        let client = self
            .clients
            .find_by_id(&id)
            .await?
            .context("Super client is missing")?;
        self.prepare_storage(&client, &session).await
    }

    async fn finish_locked(
        &self,
        client_id: &str,
        save: bool,
        snapshot_name: Option<&str>,
    ) -> Result<()> {
        self.validate_no_conflicting_disk_owner(client_id).await?;
        let session = self
            .sessions
            .get_for_client(client_id)
            .await?
            .context("client has no Super session")?;
        anyhow::ensure!(
            !save || !session.verification_only,
            "verification-only sessions cannot be saved"
        );
        anyhow::ensure!(
            !save || session.publication_base().is_some(),
            SuperSessionConflict::CannotSave
        );
        let expected = if save {
            SuperSessionState::Saving
        } else {
            SuperSessionState::Discarding
        };
        if session.state == SuperSessionState::RecoveryRequired
            && session.resume_state == Some(expected)
        {
            return self.recover_one(session).await;
        }
        anyhow::ensure!(
            session.state == SuperSessionState::Active,
            "Super session is not active and requires recovery"
        );
        let started = if let (true, Some((master, checkpoint))) = (save, session.publication_base())
        {
            let name = snapshot_name
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or(SuperSessionConflict::InvalidSnapshotName)?;
            anyhow::ensure!(
                crate::validation::validate_snapshot_name(name).is_ok()
                    && !name.starts_with("pre-super-")
                    && !name.starts_with("super-"),
                SuperSessionConflict::InvalidSnapshotName
            );
            anyhow::ensure!(
                self.images.has_super_checkpoint(master, checkpoint)?,
                "Super checkpoint is missing"
            );
            anyhow::ensure!(
                !self.images.has_super_checkpoint(master, name)?
                    && !self
                        .images
                        .snapshots(&session.prior_image_id)
                        .await?
                        .iter()
                        .any(|snapshot| snapshot.name == name),
                SuperSessionConflict::SnapshotNameTaken
            );
            self.sessions
                .begin_checkpoint_save(&session.id, name)
                .await?
        } else {
            self.sessions
                .transition_state(&session.id, SuperSessionState::Active, expected)
                .await?
        };
        anyhow::ensure!(
            started,
            "Super-session state changed before operation started"
        );
        let result = self.finish_storage(client_id, &session, save).await;
        match result {
            Ok(()) => {
                anyhow::ensure!(
                    self.sessions
                        .transition_state(&session.id, expected, SuperSessionState::Completed)
                        .await?,
                    "Super-session state changed before completion"
                );
                Ok(())
            }
            Err(error) if error.downcast_ref::<UnsafeWindowsDisk>().is_some() => {
                Err(self.reopen_after_refused_save(&session, error).await)
            }
            Err(error) => {
                match self
                    .sessions
                    .transition_state(&session.id, expected, SuperSessionState::RecoveryRequired)
                    .await
                {
                    Ok(true) => Err(error)
                        .context("Super-session operation failed; recovery record retained"),
                    Ok(false) => Err(error).context(
                        "Super-session operation failed and its recovery state changed concurrently",
                    ),
                    Err(recovery_error) => Err(error).context(format!(
                        "Super-session operation failed and could not persist recovery state: {recovery_error:#}"
                    )),
                }
            }
        }
    }

    /// Refuse to publish a hibernated Windows or a damaged registry. The check
    /// mounts the disk read-only, so the disk must no longer be exported.
    fn check_windows_disk(&self, dataset: &str) -> Result<()> {
        self.storage.validate_unmounted(dataset)?;
        #[cfg(test)]
        if let Some(guard) = &self.volume_safety {
            return guard.check(dataset);
        }
        self.storage.verify_windows_super_candidate(dataset)?;
        self.storage.validate_unmounted(dataset)
    }

    /// Export the working disk again after a refused save, so the client can
    /// boot it, shut Windows down properly and save, or discard the session.
    /// Returns the error to report.
    async fn reopen_after_refused_save(
        &self,
        session: &SuperSession,
        refusal: anyhow::Error,
    ) -> anyhow::Error {
        let reopened = async {
            let client_id = ClientId::from_string(session.client_id.clone())?;
            let client = self
                .clients
                .find_by_id(&client_id)
                .await?
                .context("session client was deleted")?;
            self.prepare_storage(&client, session).await?;
            anyhow::ensure!(
                self.sessions
                    .transition_state(
                        &session.id,
                        SuperSessionState::Saving,
                        SuperSessionState::Active
                    )
                    .await?,
                "Super-session state changed while reopening it"
            );
            Ok(())
        }
        .await;
        let Err(error) = reopened else {
            return refusal;
        };
        match self
            .sessions
            .transition_state(
                &session.id,
                SuperSessionState::Saving,
                SuperSessionState::RecoveryRequired,
            )
            .await
        {
            Ok(_) => refusal.context(format!("could not reopen the Super session: {error:#}")),
            Err(recovery) => refusal.context(format!(
                "could not reopen the Super session: {error:#}; nor record it: {recovery:#}"
            )),
        }
    }

    async fn finish_storage(
        &self,
        client_id: &str,
        session: &SuperSession,
        save: bool,
    ) -> Result<()> {
        anyhow::ensure!(
            !save || !session.verification_only,
            "verification-only sessions cannot be saved"
        );
        let client_key =
            ClientId::from_string(client_id.to_owned()).map_err(anyhow::Error::from)?;
        let mut client = self
            .clients
            .find_by_id(&client_key)
            .await?
            .context("client does not exist")?;
        anyhow::ensure!(
            can_change_super_storage(&client.status),
            "client must be offline"
        );
        let target = client
            .target_iqn
            .as_deref()
            .context("client target is missing")?
            .to_owned();
        anyhow::ensure!(
            self.iscsi
                .active_session_peer_ips(&target, &client.name)?
                .is_empty(),
            "client has an active iSCSI session"
        );
        // A pending ordinary writeback deletion cannot run while this session
        // owns the target. Saving changes the writeback identity and
        // discarding rebuilds it, so the journal is obsolete either way.
        crate::application::client_lifecycle::clear_suspended_deletion_journal(
            self.sessions.pool(),
            client_id,
        )
        .await?;
        if let Some((master, checkpoint)) = session.publication_base() {
            return self
                .finish_master_checkpoint(&client, session, &target, master, checkpoint, save)
                .await;
        }
        // Only verification sessions, and sessions started before saves went
        // into the source image, get here. Both can only be discarded.
        anyhow::ensure!(!save, SuperSessionConflict::CannotSave);
        client = self.prior_assignment(&client, session).await?;
        let owned = StorageService::super_session_backstores(
            client_id,
            &session.working_clone,
            session.installer_media_id.is_some(),
        );
        self.storage
            .remove_super_session_target(target.as_str(), &owned)?;

        let normal = self.normal_spec(&client).await?;
        let storage = self
            .storage
            .ensure_client_storage_for_boot(&normal)
            .context("failed to rebuild normal client storage")?;
        client.block_device = Some(storage.volume.block_device.to_string_lossy().into_owned());
        anyhow::ensure!(
            self.storage.reconcile_client_storage(&normal)?.state
                == crate::domain::storage::StorageState::Ready,
            "normal client storage did not verify ready"
        );
        client.mode = BootMode::Normal;
        client.updated_at = Utc::now();
        self.clients
            .update(&client)
            .await
            .context("failed to restore normal boot mode")?;
        if let Some(working) = self.images.get_optional(&session.working_clone).await? {
            self.images
                .delete(&working.id)
                .await
                .context("failed to remove session-owned working clone")?;
        }
        self.remove_session_origin_snapshot(session).await?;
        Ok(())
    }

    async fn finish_master_checkpoint(
        &self,
        client: &Client,
        session: &SuperSession,
        target: &str,
        master: &str,
        checkpoint: &str,
        save: bool,
    ) -> Result<()> {
        self.sessions
            .ensure_exclusive_master(&session.client_id, master)
            .await?;
        let (name, rolled_back) = self.sessions.checkpoint_progress(&session.id).await?;
        let image = self.images.get(&session.prior_image_id).await?;
        anyhow::ensure!(image.name == master, "Super checkpoint master changed");

        let previous_disk = client.writeback.clone();
        // A save keeps the image identity but moves the client onto the new
        // release snapshot so its next boot uses the updated image. A discard
        // restores the assignment the client had before the session.
        let mut client = if save {
            let name = name.as_deref().context("Saved snapshot name is missing")?;
            let mut client = client.clone();
            client.master = image.name.clone();
            client.snapshot = Some(format!("{}@{name}", image.name));
            // Boot from a fresh writeback clone of the release; the concrete
            // dataset is persisted after storage is rebuilt.
            client.writeback = None;
            client
        } else {
            self.prior_assignment(client, session).await?
        };

        let mut normal = self.normal_spec(&client).await?;
        let mut replaces_disk = false;
        if let (true, StorageSource::Snapshot(release)) = (save, &normal.source) {
            let parent = normal
                .dataset
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .context("client writeback dataset has no parent")?;
            let replacement = format!("{parent}/release-writeback-{}", session.id.replace('-', ""));
            // Never write over the old disk. Reuse the same replacement
            // if a prior attempt created it before target setup failed.
            if self.storage.volume_exists(&replacement)?
                || (self.storage.volume_exists(&normal.dataset)?
                    && self.storage.clone_origin(&normal.dataset)?.as_deref() != Some(release))
            {
                normal.dataset = replacement;
                replaces_disk = true;
            }
            client.writeback = Some(normal.dataset.clone());
            client.block_device = Some(normal.block_device().to_string_lossy().into_owned());
            anyhow::ensure!(
                !self.clients.has_other_storage_owner(&client).await?,
                "release writeback storage is shared with another client"
            );
        }
        let checkpoint_exists = self.images.has_super_checkpoint(master, checkpoint)?;
        let finished = if save {
            !checkpoint_exists
        } else {
            rolled_back
        };
        if !finished
            || self
                .storage
                .validate_client_target_for_replacement(&normal)
                .is_err()
        {
            // Validate ownership of the session's actual writable export.
            let mut super_spec = normal.clone();
            super_spec.dataset = session.boot_dataset().to_owned();
            super_spec.source = StorageSource::ExistingVolume(super_spec.dataset.clone());
            super_spec.backstore =
                StorageService::super_session_working_backstore(&session.working_clone);
            super_spec.use_game_disk = false;
            super_spec.game_disks.clear();
            super_spec.installer_iso = None;
            let desired = StorageService::build_super_session_iscsi_spec(&super_spec, None)?;
            self.storage
                .validate_super_session_target_for_replacement(&desired)?;
            let owned = StorageService::super_session_backstores(
                &session.client_id,
                &session.working_clone,
                false,
            );
            self.storage.remove_super_session_target(target, &owned)?;
        }
        // Once the release or its source snapshot exists, the disk has already
        // passed this check and may have been removed.
        if let (true, Some(name)) = (save, name.as_deref()) {
            let disk = session.boot_dataset();
            if image.os_type == crate::core::image::OsType::Windows
                && !self.images.has_super_checkpoint(master, name)?
                && !self.images.has_super_checkpoint(disk, name)?
            {
                self.check_windows_disk(disk).context(UnsafeWindowsDisk)?;
            }
        }
        if session.isolated_base().is_some() {
            let _guard = self.images.lock_master_mutations().await;
            if save {
                let name = name.context("Saved snapshot name is missing")?;
                self.images
                    .publish_super_working_volume(&image, checkpoint, &session.working_clone, &name)
                    .await?;
            } else {
                self.images.remove_super_working_volume(
                    &session.working_clone,
                    &format!("{master}@{checkpoint}"),
                    None,
                )?;
                self.images.remove_super_checkpoint(master, checkpoint)?;
                if !rolled_back {
                    self.sessions
                        .record_checkpoint_rollback(&session.id)
                        .await?;
                }
            }
        } else {
            self.storage.validate_unmounted(master)?;
            if save {
                let name = name.context("Saved snapshot name is missing")?;
                let _guard = self.images.lock_master_mutations().await;
                // Create the release first; only then drop the pre-super rollback
                // point. A failed snapshot keeps the checkpoint for recovery.
                self.images
                    .publish_super_release(&image, master, checkpoint, &name)
                    .await?;
            } else {
                if !rolled_back {
                    self.images.rollback_super_checkpoint(master, checkpoint)?;
                    self.sessions
                        .record_checkpoint_rollback(&session.id)
                        .await?;
                }
                self.images.remove_super_checkpoint(master, checkpoint)?;
            }
        }
        if replaces_disk {
            // Starting Super removed the client's target but not the backstore
            // of its old disk, which has the same name as the new disk's. This
            // drops only the export: the old disk itself is kept.
            self.storage
                .remove_super_session_target(target, std::slice::from_ref(&normal.backstore))?;
        }
        let storage = self.storage.ensure_client_storage_for_boot(&normal)?;
        anyhow::ensure!(
            self.storage.reconcile_client_storage(&normal)?.state
                == crate::domain::storage::StorageState::Ready,
            "normal client storage did not verify ready"
        );
        client.block_device = Some(storage.volume.block_device.to_string_lossy().into_owned());
        if save {
            client.writeback = Some(storage.volume.dataset.clone());
        }
        client.mode = BootMode::Normal;
        client.updated_at = Utc::now();
        self.clients.update(&client).await?;
        if save && !client.keep_writeback {
            let replaced = previous_disk.filter(|disk| client.writeback.as_ref() != Some(disk));
            if let Some(disk) = replaced {
                // The save is complete; a disk that cannot be removed is only wasted space.
                if let Err(error) = self.remove_replaced_disk(&client, master, &disk).await {
                    tracing::warn!(client_id = %client.id.as_str(), disk, "kept the replaced client disk: {error:#}");
                }
            }
        }
        Ok(())
    }

    /// Delete the disk a saved client no longer boots from. Only a clone of the
    /// same image, beside the client's new disk and used by nobody else, goes.
    async fn remove_replaced_disk(&self, client: &Client, image: &str, disk: &str) -> Result<()> {
        if !self.storage.volume_exists(disk)? {
            return Ok(());
        }
        let parent = |path: &str| path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
        anyhow::ensure!(
            client.writeback.as_deref().and_then(parent) == parent(disk),
            "it is outside the client disk dataset"
        );
        anyhow::ensure!(
            self.storage
                .clone_origin(disk)?
                .is_some_and(|origin| origin.starts_with(&format!("{image}@"))),
            "it is not a clone of the saved image"
        );
        let mut holder = client.clone();
        holder.writeback = Some(disk.to_owned());
        holder.block_device = Some(format!("/dev/zvol/{disk}"));
        anyhow::ensure!(
            !self.clients.has_other_storage_owner(&holder).await?,
            "another client uses it"
        );
        self.storage.validate_unmounted(disk)?;
        self.images.destroy_client_disk(disk)
    }

    async fn remove_session_origin_snapshot(&self, session: &SuperSession) -> Result<()> {
        if session
            .prior_snapshot
            .as_deref()
            .is_some_and(|snapshot| !snapshot.trim().is_empty())
        {
            return Ok(());
        }
        let expected = format!("super-origin-{}", session.id.replace('-', ""));
        let name = session
            .working_origin_snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.rsplit_once('@').map(|(_, name)| name))
            .context("session working origin snapshot is missing")?;
        anyhow::ensure!(
            name == expected,
            "refusing to remove non-session origin snapshot"
        );
        // The discard removes the session-generated origin snapshot, so the
        // session record must stop referencing it before that image is
        // deleted.
        self.sessions
            .clear_working_origin_snapshot(&session.id)
            .await?;
        if let Some(snapshot) = self
            .images
            .snapshots(&session.prior_image_id)
            .await?
            .into_iter()
            .find(|snapshot| snapshot.name == expected)
        {
            self.images.delete(&snapshot.id).await?;
        }
        Ok(())
    }

    async fn ensure_snapshot(&self, image_id: &str, name: &str) -> Result<()> {
        if !self
            .images
            .snapshots(image_id)
            .await?
            .iter()
            .any(|snapshot| snapshot.name == name)
        {
            self.images.create_snapshot(image_id, name).await?;
        }
        Ok(())
    }

    async fn normal_spec(&self, client: &Client) -> Result<ClientStorageSpec> {
        let mut spec = crate::application::client_storage_mapping::storage_spec_for_values(
            &self.config,
            &self.settings,
            client.id.to_string(),
            &client.name,
            &client.master,
            client.snapshot.as_deref(),
            client.use_game_disk,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        spec.target_iqn = client
            .target_iqn
            .clone()
            .context("client target is missing")?;
        if let Some(writeback) = client.writeback.as_ref() {
            spec.dataset = writeback.clone();
        }
        spec.backstore = client
            .block_store
            .clone()
            .context("client normal backstore is missing")?;
        spec.game_disks = self.clients.game_selection(&client.id).await?;
        spec.chap = chap(client);
        Ok(spec)
    }
}

fn chap(client: &Client) -> Option<ChapCredentials> {
    if !client.chap_enabled {
        return None;
    }
    Some(ChapCredentials {
        username: client.chap_user.clone()?,
        password: client.chap_secret.clone()?,
    })
}

fn session_working_clone_path(source_image: &str, working_clone: &str) -> Result<(String, String)> {
    let parent = source_image
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .context("assigned image has no dataset parent")?;
    let (working_parent, name) = working_clone
        .rsplit_once('/')
        .unwrap_or((parent, working_clone));
    anyhow::ensure!(
        working_parent == parent && !name.is_empty(),
        "session working clone must be a child of the assigned image dataset"
    );
    Ok((format!("{parent}/{name}"), name.to_owned()))
}

#[cfg(test)]
mod tests;
