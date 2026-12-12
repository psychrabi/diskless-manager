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
}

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
                self.finish_storage(&session.client_id, &session, save)
                    .await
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
        let installation: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM installation_sessions WHERE client_id = ? AND closed_at IS NULL)")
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

    fn check_windows_candidate(
        &self,
        session: &SuperSession,
        revision: &crate::core::image::Image,
    ) -> Result<()> {
        use crate::infrastructure::{
            iscsi::IscsiTargetSpec, pxe::windows_iscsi_servicing::SERVICING_IQN_PREFIX,
        };
        self.storage.validate_unmounted(&revision.name)?;
        if let Ok(job) = Uuid::parse_str(&session.id) {
            let target = format!("{SERVICING_IQN_PREFIX}{job}");
            let backstore = format!("super_check_{}", job.simple());
            let spec = IscsiTargetSpec::new(&target, &backstore, &revision.path, 0);
            // Older saves can leave a servicing target behind. Only
            // matching candidate resources may be removed, never another target's LUNs.
            if self.iscsi.target_exists(&target)? {
                let state = self.iscsi.inspect_target(&spec)?;
                let actual = self.iscsi.list_target_luns(&target)?;
                anyhow::ensure!(
                    actual.len() == 1
                        && actual[0].backstore == backstore
                        && state.luns.len() == 1
                        && state.luns[0].backstore == backstore
                        && state.luns[0].block_device_matches,
                    "Windows safety target ownership mismatch; inspect retained Super recovery"
                );
                self.iscsi
                    .remove_target_with_backstores(&target, std::slice::from_ref(&backstore))?;
                self.iscsi.remove_target(&target)?;
            }
        }
        #[cfg(test)]
        if let Some(guard) = &self.volume_safety {
            return guard.check(&revision.name);
        }
        self.storage
            .verify_windows_super_candidate(&revision.name)?;
        self.storage.validate_unmounted(&revision.name)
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
        if !save {
            client = self.prior_assignment(&client, session).await?;
        }
        let owned = StorageService::super_session_backstores(
            client_id,
            &session.working_clone,
            session.installer_media_id.is_some(),
        );
        self.storage.remove_super_session_target(&target, &owned)?;

        if save {
            let image_parent = session
                .working_clone
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .context("working clone has no dataset parent")?;
            let revision_slug = format!("super-revision-{}", session.id.replace('-', ""));
            let revision_name = format!("{image_parent}/{revision_slug}");
            let revision = if let Some(image) = self.images.get_optional(&revision_name).await? {
                image
            } else {
                let working = self
                    .images
                    .get(&session.working_clone)
                    .await
                    .context("working clone is missing")?;
                let snapshot_name = format!("super-save-{}", session.id.replace('-', ""));
                self.ensure_snapshot(&working.id, &snapshot_name).await?;
                let clone = self
                    .images
                    .clone_image(&working.id, &snapshot_name, &revision_slug)
                    .await?;
                self.images
                    .update(
                        &clone.id,
                        crate::core::image::UpdateImageRequest {
                            name: None,
                            os_type: None,
                            description: None,
                            status: Some("preparing".into()),
                        },
                    )
                    .await?;
                clone
            };
            if revision.kind == ImageKind::Clone {
                self.images
                    .update(
                        &revision.id,
                        crate::core::image::UpdateImageRequest {
                            name: None,
                            os_type: None,
                            description: None,
                            status: Some("preparing".into()),
                        },
                    )
                    .await?;
                if revision.os_type == crate::core::image::OsType::Windows {
                    self.check_windows_candidate(session, &revision)
                        .context("Windows candidate safety verification failed")?;
                }
                self.ensure_snapshot(
                    &revision.id,
                    &format!("published-{}", session.id.replace('-', "")),
                )
                .await?;
                self.images.promote_clone(&revision.name).await?;
                self.images.publish_serviced_clone(&revision.id).await?;
            }
            let revision = self.images.get(&revision.id).await?;
            self.ensure_snapshot(
                &revision.id,
                &format!("published-{}", session.id.replace('-', "")),
            )
            .await?;
            client.master = revision.name.clone();
            client.snapshot = Some(format!(
                "{}@published-{}",
                revision.name,
                session.id.replace('-', "")
            ));
            let parent = client
                .writeback
                .as_deref()
                .and_then(|path| path.rsplit_once('/').map(|(parent, _)| parent))
                .unwrap_or("pool/clients");
            client.writeback = Some(format!("{parent}/super-{}", session.id.replace('-', "")));
            client.block_store = Some(format!("super_saved_{}", session.id.replace('-', "")));
        }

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
        if save {
            client.mode = BootMode::Normal;
            client.updated_at = Utc::now();
            self.clients
                .update(&client)
                .await
                .context("failed to persist saved image assignment")?;
        } else {
            client.mode = BootMode::Normal;
            client.updated_at = Utc::now();
            self.clients
                .update(&client)
                .await
                .context("failed to restore normal boot mode")?;
        }
        if let Some(working) = self.images.get_optional(&session.working_clone).await? {
            if save {
                self.remove_session_save_snapshot(&working.id, session)
                    .await?;
            }
            self.images
                .delete(&working.id)
                .await
                .context("failed to remove session-owned working clone")?;
        }
        if save {
            self.images
                .remove_promoted_super_snapshot(&client.master, &session.id.replace('-', ""))?;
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
        if let (true, StorageSource::Snapshot(release)) = (save, &normal.source) {
            let parent = normal
                .dataset
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .context("client writeback dataset has no parent")?;
            let replacement = format!("{parent}/release-writeback-{}", session.id.replace('-', ""));
            // Keep the old client disk intact. Reuse the same replacement
            // if a prior attempt created it before target setup failed.
            if self.storage.volume_exists(&replacement)?
                || (self.storage.volume_exists(&normal.dataset)?
                    && self.storage.clone_origin(&normal.dataset)?.as_deref() != Some(release))
            {
                normal.dataset = replacement;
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
        Ok(())
    }

    async fn remove_session_save_snapshot(
        &self,
        working_id: &str,
        session: &SuperSession,
    ) -> Result<()> {
        let snapshot_name = format!("super-save-{}", session.id.replace('-', ""));
        if let Some(snapshot) = self
            .images
            .snapshots(working_id)
            .await?
            .into_iter()
            .find(|snapshot| snapshot.name == snapshot_name)
        {
            self.images.delete(&snapshot.id).await?;
        }
        Ok(())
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
mod tests {
    use super::*;
    use crate::{
        core::image::{Image, ImageFormat, OsType},
        domain::client::{CreateClient, MacAddress, PxeMode},
        infrastructure::{
            image::{ImageBackend, ImageBackendInfo},
            iscsi::{IscsiLunBacking, IscsiLunState, IscsiTargetSpec, IscsiTargetState},
        },
        persistence::{
            repositories::{
                image::ImageRepository, InstallerMedia, InstallerMediaType,
                StructuralValidationState,
            },
            SuperSessionState,
        },
    };
    use chrono::Utc;
    use sha2::{Digest, Sha256};
    use std::{
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
    };

    #[derive(Default)]
    struct FakeImages {
        datasets: Mutex<HashSet<String>>,
        snapshots: Mutex<HashSet<String>>,
        origins: Mutex<HashMap<String, String>>,
        mounted: AtomicBool,
        rolled_back: Mutex<Vec<String>>,
        newer_snapshot: AtomicBool,
        fail_receive: AtomicBool,
        fail_create_snapshot: AtomicBool,
    }

    impl ImageBackend for FakeImages {
        fn validate_unmounted(&self, _: &str) -> Result<()> {
            if self.mounted.load(Ordering::SeqCst) {
                anyhow::bail!("injected mounted client volume")
            }
            Ok(())
        }
        fn settle_device_changes(&self) -> Result<()> {
            Ok(())
        }
        fn clone_origin(&self, name: &str) -> Result<Option<String>> {
            Ok(self.origins.lock().unwrap().get(name).cloned())
        }
        fn exists(&self, name: &str) -> Result<bool> {
            Ok(self.datasets.lock().unwrap().contains(name)
                || self.snapshots.lock().unwrap().contains(name))
        }
        fn create_volume(&self, name: &str, _: u64) -> Result<()> {
            self.datasets.lock().unwrap().insert(name.to_owned());
            Ok(())
        }
        fn destroy(&self, name: &str) -> Result<()> {
            self.datasets.lock().unwrap().remove(name);
            self.origins.lock().unwrap().remove(name);
            Ok(())
        }
        fn rename(&self, old: &str, new: &str) -> Result<()> {
            let mut snapshots = self.snapshots.lock().unwrap();
            if snapshots.remove(old) {
                snapshots.insert(new.into());
            } else {
                let mut datasets = self.datasets.lock().unwrap();
                if datasets.remove(old) {
                    datasets.insert(new.into());
                }
            }
            Ok(())
        }
        fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
            self.datasets.lock().unwrap().insert(destination.into());
            self.origins
                .lock()
                .unwrap()
                .insert(destination.into(), source.into());
            Ok(())
        }
        fn promote_clone(&self, name: &str) -> Result<()> {
            let mut origins = self.origins.lock().unwrap();
            if let Some(origin) = origins.remove(name) {
                let (source, snapshot) = origin.rsplit_once('@').unwrap();
                let moved = format!("{name}@{snapshot}");
                let mut snapshots = self.snapshots.lock().unwrap();
                if snapshots.remove(&origin) {
                    snapshots.insert(moved.clone());
                    origins.insert(source.to_owned(), moved);
                }
            }
            Ok(())
        }
        fn create_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
            if self.fail_create_snapshot.swap(false, Ordering::SeqCst) {
                anyhow::bail!("injected snapshot creation failure");
            }
            self.snapshots
                .lock()
                .unwrap()
                .insert(format!("{dataset}@{snapshot}"));
            Ok(())
        }
        fn receive_clone_release(
            &self,
            origin: &str,
            source: &str,
            destination: &str,
        ) -> Result<()> {
            anyhow::ensure!(
                !self.fail_receive.swap(false, Ordering::SeqCst),
                "injected incremental receive failure"
            );
            let (working, _) = source.rsplit_once('@').unwrap();
            anyhow::ensure!(self.clone_origin(working)?.as_deref() == Some(origin));
            anyhow::ensure!(self.exists(source)? && self.exists(origin)?);
            anyhow::ensure!(self.snapshots.lock().unwrap().insert(destination.into()));
            Ok(())
        }
        fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
            self.snapshots
                .lock()
                .unwrap()
                .remove(&format!("{dataset}@{snapshot}"));
            Ok(())
        }
        fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn rollback_latest_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
            let name = format!("{dataset}@{snapshot}");
            anyhow::ensure!(self.exists(&name)?, "checkpoint does not exist");
            anyhow::ensure!(
                !self.newer_snapshot.load(Ordering::SeqCst),
                "newer snapshot exists"
            );
            self.rolled_back.lock().unwrap().push(name);
            Ok(())
        }
        fn resize(&self, _: &str, _: u64) -> Result<()> {
            Ok(())
        }
        fn import_raw(&self, _: &Path, _: &str, _: u64) -> Result<()> {
            Ok(())
        }
        fn verify(&self, name: &str) -> Result<bool> {
            self.exists(name)
        }
        fn info(&self, _: &str) -> Result<ImageBackendInfo> {
            Ok(ImageBackendInfo {
                virtual_size: 50,
                actual_size: 50,
                format: ImageFormat::Raw,
                backing_file: None,
                snapshots: Vec::new(),
            })
        }
        fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn image_parent(&self) -> Result<String> {
            Ok("pool/images".into())
        }
    }

    #[derive(Default)]
    struct FakeIscsi {
        target: Mutex<Option<IscsiTargetSpec>>,
        fail_create_once: AtomicBool,
        extra_after_create: AtomicBool,
        active_session: AtomicBool,
        require_target_for_session_lookup: AtomicBool,
        seen_lun_counts: Mutex<Vec<usize>>,
    }
    impl IscsiProvisioner for FakeIscsi {
        fn active_session_peer_ips(&self, target: &str, _: &str) -> Result<Vec<std::net::IpAddr>> {
            anyhow::ensure!(
                !self
                    .require_target_for_session_lookup
                    .load(Ordering::SeqCst)
                    || self.target_exists(target)?,
                "named iSCSI ACL session state unavailable"
            );
            Ok(if self.active_session.load(Ordering::SeqCst) {
                vec!["192.0.2.99".parse().unwrap()]
            } else {
                vec![]
            })
        }
        fn create_target(&self, spec: &IscsiTargetSpec) -> Result<()> {
            if self.fail_create_once.swap(false, Ordering::SeqCst) {
                anyhow::bail!("injected target create failure");
            }
            self.seen_lun_counts.lock().unwrap().push(spec.luns.len());
            let mut created = spec.clone();
            if self.extra_after_create.swap(false, Ordering::SeqCst) {
                let mut extra = created.luns[1].clone();
                extra.lun = 2;
                extra.backstore = "stale_game_lun".into();
                created.luns.push(extra);
            }
            *self.target.lock().unwrap() = Some(created);
            Ok(())
        }
        fn remove_target(&self, _: &str) -> Result<()> {
            *self.target.lock().unwrap() = None;
            Ok(())
        }
        fn remove_target_with_backstores(&self, _: &str, _: &[String]) -> Result<()> {
            *self.target.lock().unwrap() = None;
            Ok(())
        }
        fn target_exists(&self, _: &str) -> Result<bool> {
            Ok(self.target.lock().unwrap().is_some())
        }
        fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
            Ok(())
        }
        fn list_target_luns(&self, _: &str) -> Result<Vec<IscsiLunState>> {
            Ok(self
                .target
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| {
                    s.luns
                        .iter()
                        .map(|l| IscsiLunState {
                            lun: l.lun,
                            backstore: l.backstore.clone(),
                            exists: true,
                            backstore_exists: true,
                            block_device_matches: true,
                        })
                        .collect()
                })
                .unwrap_or_default())
        }
        fn inspect_target(&self, spec: &IscsiTargetSpec) -> Result<IscsiTargetState> {
            let ready = self.target.lock().unwrap().as_ref().is_some_and(|current| {
                spec.luns.iter().all(|wanted| {
                    current.luns.iter().any(|actual| {
                        actual.lun == wanted.lun && actual.backstore == wanted.backstore
                    })
                })
            });
            Ok(IscsiTargetState::from_luns(
                spec.target_iqn.clone(),
                ready,
                spec.luns
                    .iter()
                    .map(|lun| IscsiLunState {
                        lun: lun.lun,
                        backstore: lun.backstore.clone(),
                        exists: ready,
                        backstore_exists: ready,
                        block_device_matches: ready,
                    })
                    .collect(),
                ready,
            ))
        }
        fn verify_named_file_lun_mappings(&self, spec: &IscsiTargetSpec) -> Result<()> {
            if spec
                .luns
                .iter()
                .any(|lun| lun.backing == IscsiLunBacking::File)
            {
                anyhow::ensure!(
                    spec.initiator_iqn.is_some(),
                    "named file LUN mapping is missing"
                );
                let target = self.target.lock().unwrap();
                let actual = target.as_ref().context("target missing")?;
                anyhow::ensure!(
                    actual.initiator_iqn == spec.initiator_iqn,
                    "named file LUN mapping is missing"
                );
            }
            Ok(())
        }
        fn reconcile(&self, spec: &IscsiTargetSpec) -> Result<()> {
            self.create_target(spec)
        }
    }

    async fn fixture() -> (
        SuperClientService,
        ClientRepository,
        SuperSessionRepository,
        Arc<FakeImages>,
        Arc<FakeIscsi>,
        Client,
        tempfile::TempDir,
    ) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let clients = ClientRepository::new(pool.clone());
        let media = InstallerMediaRepository::new(pool.clone());
        let sessions = SuperSessionRepository::new(pool.clone());
        let images_backend = Arc::new(FakeImages::default());
        images_backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/master".into());
        images_backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/client-writeback".into());
        images_backend
            .origins
            .lock()
            .unwrap()
            .insert("pool/client-writeback".into(), "pool/master@v1".into());
        images_backend
            .snapshots
            .lock()
            .unwrap()
            .insert("pool/master@v1".into());
        let image_repo = ImageRepository::new(pool.clone());
        let images = ImageService::with_backend(image_repo.clone(), images_backend.clone());
        let master = Image {
            id: "master-id".into(),
            name: "pool/master".into(),
            kind: ImageKind::Master,
            os_type: OsType::Linux,
            size_gb: 50,
            path: PathBuf::from("/dev/zvol/pool/master"),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        image_repo.insert(&master).await.unwrap();
        let snapshot = Image {
            id: "snap-id".into(),
            name: "v1".into(),
            kind: ImageKind::Snapshot,
            os_type: OsType::Linux,
            size_gb: 50,
            path: PathBuf::from("/dev/zvol/pool/master"),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: Some(master.id.clone()),
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        image_repo.insert(&snapshot).await.unwrap();
        let working = Image {
            id: "working-id".into(),
            name: "pool/super-working-session1".into(),
            kind: ImageKind::Clone,
            os_type: OsType::Linux,
            size_gb: 50,
            path: PathBuf::from("/dev/zvol/pool/super-working-session1"),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: Some(master.id.clone()),
            source_snapshot: Some("v1".into()),
            checksum: None,
            is_default: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        image_repo.insert(&working).await.unwrap();
        images_backend
            .datasets
            .lock()
            .unwrap()
            .insert(working.name.clone());
        images_backend
            .origins
            .lock()
            .unwrap()
            .insert(working.name.clone(), "pool/master@v1".into());
        let mut client = Client::create(CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "client-a".into(),
            mac: "02:00:00:00:00:01".into(),
            ip: "192.0.2.1".into(),
            master: "pool/master".into(),
            snapshot: Some("pool/master@v1".into()),
            block_store: Some("block_client_a".into()),
            block_device: Some("/dev/zvol/pool/client-writeback".into()),
            target_iqn: Some("iqn.test:client-a".into()),
            pxe_mode: PxeMode::default(),
            keep_writeback: true,
            use_game_disk: false,
            game_disks: vec![],
            chap_enabled: false,
        })
        .unwrap();
        client.status = ClientStatus::Offline;
        client.writeback = Some("pool/client-writeback".into());
        clients.insert(&client).await.unwrap();
        let now = Utc::now();
        let media_root = tempfile::tempdir().unwrap();
        let media_dir = media_root.path().join("installer-media");
        tokio::fs::create_dir_all(&media_dir).await.unwrap();
        let iso_bytes = b"synthetic installer media";
        let media_path = media_dir.join("media-1.iso");
        tokio::fs::write(&media_path, iso_bytes).await.unwrap();
        let iso = InstallerMedia {
            id: "media-1".into(),
            display_name: "Installer ISO".into(),
            media_type: InstallerMediaType::WindowsIso,
            managed_path: media_path,
            byte_size: iso_bytes.len() as u64,
            checksum: format!("{:x}", Sha256::digest(iso_bytes)),
            validation_state: StructuralValidationState::Valid,
            is_default: true,
            created_at: now,
            updated_at: now,
        };
        media.insert(&iso).await.unwrap();
        let iscsi = Arc::new(FakeIscsi::default());
        *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
            "iqn.test:client-a",
            "block_client_a",
            "/dev/zvol/pool/client-writeback",
            0,
        ));
        let storage = Arc::new(
            StorageService::new(images_backend.clone(), iscsi.clone()).with_test_game_masters(
                vec![crate::application::storage_service::GameMaster {
                    dataset: "pool/game-games".into(),
                    disk_type: "game".into(),
                    size_bytes: Some(50 * 1024 * 1024 * 1024),
                }],
            ),
        );
        let media_service =
            InstallerMediaService::new(media_root.path(), 1_000_000, media, sessions.clone());
        let runtime_config = RuntimeConfig::default();
        crate::config::set_config(
            &runtime_config,
            &crate::types::AppConfig {
                settings: serde_json::json!({"zpool_name": "pool"}),
                ..crate::types::AppConfig::default()
            },
        );
        let mut settings = Settings::default();
        settings.http.root_dir = media_root.path().to_string_lossy().into_owned();
        let service = SuperClientService::new(SuperClientServiceDeps {
            clients: clients.clone(),
            media: InstallerMediaRepository::new(pool),
            sessions: sessions.clone(),
            images,
            storage,
            iscsi: iscsi.clone(),
            config: runtime_config,
            settings,
            media_service,
            mutation_locks: ClientMutationLocks::default(),
        });
        (
            service,
            clients,
            sessions,
            images_backend,
            iscsi,
            client,
            media_root,
        )
    }

    #[test]
    fn working_clone_paths_are_normalized_and_confined_to_the_source_dataset_parent() {
        assert_eq!(
            super::session_working_clone_path("pool/images/windows", "super-session-1").unwrap(),
            (
                "pool/images/super-session-1".into(),
                "super-session-1".into()
            )
        );
        assert!(super::session_working_clone_path(
            "pool/images/windows",
            "pool/other/super-session-1"
        )
        .is_err());
    }

    fn active_session(client: &Client, state: SuperSessionState) -> SuperSession {
        let now = Utc::now();
        SuperSession {
            id: "session-1".into(),
            client_id: client.id.to_string(),
            prior_image_id: "master-id".into(),
            prior_snapshot: client.snapshot.clone(),
            working_origin_snapshot: Some("pool/master@v1".into()),
            working_clone: "pool/super-working-session1".into(),
            installer_media_id: Some("media-1".into()),
            verification_only: false,
            state,
            resume_state: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn restarted_service(service: &SuperClientService) -> SuperClientService {
        SuperClientService::new(SuperClientServiceDeps {
            clients: service.clients.clone(),
            media: service.media.clone(),
            sessions: service.sessions.clone(),
            images: service.images.clone(),
            storage: service.storage.clone(),
            iscsi: service.iscsi.clone(),
            config: service.config.clone(),
            settings: service.settings.clone(),
            media_service: service.media_service.clone(),
            mutation_locks: service.mutation_locks.clone(),
        })
    }

    #[tokio::test]
    async fn entry_refuses_to_replace_a_client_target_with_unowned_luns() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
        let mut existing = iscsi.target.lock().unwrap().clone().unwrap();
        existing
            .luns
            .push(crate::infrastructure::iscsi::IscsiLunSpec::new(
                1,
                "foreign_backstore",
                "/dev/zvol/foreign-volume",
            ));
        *iscsi.target.lock().unwrap() = Some(existing.clone());

        let result = service.enter(client.id.as_str(), true, true).await;

        assert!(result.is_err());
        assert_eq!(*iscsi.target.lock().unwrap(), Some(existing));
        assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
        assert!(sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn entry_refuses_storage_identifiers_shared_with_another_client() {
        let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
        let other = Client::create(CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "client-b".into(),
            mac: "02:00:00:00:00:02".into(),
            ip: "192.0.2.2".into(),
            master: "pool/master".into(),
            snapshot: Some("pool/master@v1".into()),
            block_store: Some(client.block_store.clone().unwrap()),
            block_device: Some("/dev/zvol/pool/other-writeback".into()),
            target_iqn: client.target_iqn.clone(),
            pxe_mode: PxeMode::default(),
            keep_writeback: true,
            use_game_disk: false,
            game_disks: vec![],
            chap_enabled: false,
        })
        .unwrap();
        clients.insert(&other).await.unwrap();
        let target_before = iscsi.target.lock().unwrap().clone();

        let result = service.enter(client.id.as_str(), true, true).await;

        assert!(result.is_err());
        assert_eq!(*iscsi.target.lock().unwrap(), target_before);
        assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
        assert!(sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn completed_session_keeps_custom_menu_across_restart() {
        let (service, clients, _, _, _, client, media_root) = fixture().await;
        let relative = crate::infrastructure::pxe::client_mac_script_path(client.mac.as_str());
        let menu = media_root.path().join(relative);
        tokio::fs::create_dir_all(menu.parent().unwrap())
            .await
            .unwrap();
        let original = "#!ipxe\necho diagnostic recovery menu\n";
        tokio::fs::write(&menu, original).await.unwrap();

        service.enter(client.id.as_str(), true, true).await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), original);
        service
            .finish_locked(client.id.as_str(), false, None)
            .await
            .unwrap();
        restarted_service(&service)
            .recover_incomplete()
            .await
            .unwrap();

        assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), original);
        assert!(clients
            .boot_menu_backup(client.id.as_str())
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn completed_session_cannot_resume_storage_mutation() {
        assert!(!SuperSessionState::Completed.allows(SuperSessionState::Active));
        assert!(SuperSessionState::Active.allows(SuperSessionState::Saving));
    }

    #[tokio::test]
    async fn verification_session_requires_explicit_confirmation_before_storage_changes() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;

        assert!(service
            .enter(client.id.as_str(), true, false)
            .await
            .is_err());
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
        assert_eq!(
            iscsi.seen_lun_counts.lock().unwrap().len(),
            0,
            "unconfirmed verification must not create a target"
        );
    }

    #[tokio::test]
    async fn legacy_exit_failure_is_recovered_after_service_restart() {
        let (service, clients, sessions, _disks, iscsi, mut client, _media_root) = fixture().await;
        client.mode = BootMode::Super;
        client.snapshot = None;
        client.writeback = None;
        clients.update(&client).await.unwrap();
        *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
            "iqn.test:client-a",
            "block_client_a",
            "/dev/zvol/pool/master",
            0,
        ));
        iscsi.fail_create_once.store(true, Ordering::SeqCst);

        assert!(service
            .exit_legacy(client.id.as_str(), "pool/master@v1")
            .await
            .is_err());
        let recovery_state: String =
            sqlx::query_scalar("SELECT state FROM legacy_super_exits WHERE client_id = ?")
                .bind(client.id.as_str())
                .fetch_one(sessions.pool())
                .await
                .unwrap();
        assert_eq!(recovery_state, "recovery_required");

        restarted_service(&service)
            .recover_incomplete()
            .await
            .unwrap();
        let recovered = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(recovered.mode, BootMode::Normal);
        assert_eq!(recovered.snapshot.as_deref(), Some("pool/master@v1"));
        let assigned_dataset = service.normal_spec(&recovered).await.unwrap().dataset;
        assert_eq!(
            recovered.writeback.as_deref(),
            Some(assigned_dataset.as_str())
        );
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM legacy_super_exits")
            .fetch_one(sessions.pool())
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn legacy_exit_accepts_ready_saved_status_when_client_is_offline() {
        let (service, clients, _sessions, _disks, iscsi, mut client, _media_root) = fixture().await;
        client.mode = BootMode::Super;
        client.snapshot = None;
        client.writeback = None;
        client.status = ClientStatus::Ready;
        clients.update(&client).await.unwrap();
        *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
            "iqn.test:client-a",
            "block_client_a",
            "/dev/zvol/pool/master",
            0,
        ));

        let exited = service
            .exit_legacy(client.id.as_str(), "pool/master@v1")
            .await
            .expect("offline Ready client should be allowed to exit legacy Super mode");

        assert_eq!(exited.mode, BootMode::Normal);
        assert_eq!(exited.snapshot.as_deref(), Some("pool/master@v1"));
    }

    #[tokio::test]
    async fn legacy_exit_recovery_repairs_a_missing_target_after_assignment_commit() {
        let (service, clients, sessions, _disks, iscsi, client, _media_root) = fixture().await;
        *iscsi.target.lock().unwrap() = None;
        sqlx::query("INSERT INTO legacy_super_exits(client_id, prior_master, prior_snapshot, selected_snapshot, state, created_at, updated_at) VALUES (?, ?, ?, ?, 'pending', ?, ?)")
            .bind(client.id.as_str())
            .bind(&client.master)
            .bind(&client.snapshot)
            .bind("pool/master@v1")
            .bind(Utc::now().to_rfc3339())
            .bind(Utc::now().to_rfc3339())
            .execute(sessions.pool())
            .await
            .unwrap();

        service.recover_incomplete().await.unwrap();

        let state = service
            .storage
            .reconcile_client_storage(&service.normal_spec(&client).await.unwrap())
            .unwrap();
        assert!(state.zfs_present && state.iscsi_present);
        assert!(iscsi.target.lock().unwrap().is_some());
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM legacy_super_exits")
            .fetch_one(sessions.pool())
            .await
            .unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(
            clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
            BootMode::Normal
        );
    }

    #[tokio::test]
    async fn legacy_exit_refuses_active_session_and_pending_storage_recovery_before_journaling() {
        let (service, clients, sessions, disks, iscsi, mut client, _media_root) = fixture().await;
        client.mode = BootMode::Super;
        client.snapshot = None;
        client.writeback = None;
        clients.update(&client).await.unwrap();
        *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
            "iqn.test:client-a",
            "block_client_a",
            "/dev/zvol/pool/master",
            0,
        ));
        iscsi.active_session.store(true, Ordering::SeqCst);

        assert!(service
            .exit_legacy(client.id.as_str(), "pool/master@v1")
            .await
            .unwrap_err()
            .to_string()
            .contains("active iSCSI"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM legacy_super_exits")
                .fetch_one(sessions.pool())
                .await
                .unwrap(),
            0
        );
        assert!(disks.exists("pool/client-writeback").unwrap());
        assert!(iscsi.target.lock().unwrap().is_some());

        iscsi.active_session.store(false, Ordering::SeqCst);
        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES (?, '', '{}')")
            .bind(client.id.as_str())
            .execute(sessions.pool())
            .await
            .unwrap();
        assert!(service
            .exit_legacy(client.id.as_str(), "pool/master@v1")
            .await
            .unwrap_err()
            .to_string()
            .contains("storage recovery is pending"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM legacy_super_exits")
                .fetch_one(sessions.pool())
                .await
                .unwrap(),
            0
        );
        assert!(disks.exists("pool/client-writeback").unwrap());
        assert!(iscsi.target.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn preparing_recovery_checks_for_active_iscsi_before_reusing_storage() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
        iscsi.active_session.store(true, Ordering::SeqCst);
        sessions
            .insert(&active_session(&client, SuperSessionState::Preparing))
            .await
            .unwrap();

        let error = service.recover_incomplete().await.unwrap_err().to_string();
        assert!(error.contains("active iSCSI session"), "{error}");
        let recovery = sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovery.state, SuperSessionState::RecoveryRequired);
    }

    #[tokio::test]
    async fn preparing_recovery_reuses_existing_working_clone_by_dataset_name() {
        let (service, _, sessions, backend, iscsi, client, _media_root) = fixture().await;
        let mut session = active_session(&client, SuperSessionState::Preparing);
        session.working_clone = "super-working-session1".into();
        sessions.insert(&session).await.unwrap();
        assert!(service
            .images
            .get_optional("pool/super-working-session1")
            .await
            .unwrap()
            .is_some());
        assert!(backend
            .datasets
            .lock()
            .unwrap()
            .contains("pool/super-working-session1"));

        service.recover_incomplete().await.unwrap();

        let recovered = sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.state, SuperSessionState::Active);
        assert_eq!(recovered.working_clone, "pool/super-working-session1");
        let target = iscsi.target.lock().unwrap().clone().unwrap();
        assert_eq!(target.luns.len(), 2);
        assert!(target.luns[0].backstore.contains("super-working-session1"));
    }

    #[tokio::test]
    async fn preparing_recovery_checks_prior_volume_is_unmounted() {
        let (service, _, sessions, backend, _, client, _media_root) = fixture().await;
        backend.mounted.store(true, Ordering::SeqCst);
        sessions
            .insert(&active_session(&client, SuperSessionState::Preparing))
            .await
            .unwrap();

        let error = service.recover_incomplete().await.unwrap_err().to_string();
        assert!(
            error.contains("assigned client storage must be unmounted"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn preparing_recovery_refuses_to_replace_a_target_with_unowned_luns() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
        let mut target = iscsi.target.lock().unwrap().clone().unwrap();
        target
            .luns
            .push(crate::infrastructure::iscsi::IscsiLunSpec::new(
                1,
                "foreign_backstore",
                "/dev/zvol/foreign-volume",
            ));
        *iscsi.target.lock().unwrap() = Some(target.clone());
        sessions
            .insert(&active_session(&client, SuperSessionState::Preparing))
            .await
            .unwrap();

        let error = service.recover_incomplete().await.unwrap_err().to_string();

        assert!(
            error.contains("unexpected or missing LUN mappings"),
            "{error}"
        );
        assert_eq!(*iscsi.target.lock().unwrap(), Some(target));
        assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::RecoveryRequired
        );
    }

    #[tokio::test]
    async fn preparing_recovery_refuses_storage_shared_with_another_client() {
        let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
        let other = Client::create(CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "client-b".into(),
            mac: "02:00:00:00:00:02".into(),
            ip: "192.0.2.2".into(),
            master: "pool/master".into(),
            snapshot: Some("pool/master@v1".into()),
            block_store: client.block_store.clone(),
            block_device: Some("/dev/zvol/pool/other-writeback".into()),
            target_iqn: client.target_iqn.clone(),
            pxe_mode: PxeMode::default(),
            keep_writeback: true,
            use_game_disk: false,
            game_disks: vec![],
            chap_enabled: false,
        })
        .unwrap();
        clients.insert(&other).await.unwrap();
        let target = iscsi.target.lock().unwrap().clone();
        sessions
            .insert(&active_session(&client, SuperSessionState::Preparing))
            .await
            .unwrap();

        let error = service.recover_incomplete().await.unwrap_err().to_string();

        assert!(error.contains("shared with another client"), "{error}");
        assert_eq!(*iscsi.target.lock().unwrap(), target);
        assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn preparing_recovery_replaces_its_own_partial_super_target() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
        let session = active_session(&client, SuperSessionState::Preparing);
        let mut spec = service.normal_spec(&client).await.unwrap();
        spec.dataset = session.working_clone.clone();
        spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
        spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        let media = service.media.get("media-1").await.unwrap().unwrap();
        let mut partial =
            StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path))
                .unwrap();
        partial.luns.pop();
        *iscsi.target.lock().unwrap() = Some(partial);
        sessions.insert(&session).await.unwrap();

        service.recover_incomplete().await.unwrap();

        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::Active
        );
        assert_eq!(iscsi.target.lock().unwrap().as_ref().unwrap().luns.len(), 2);
        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().as_slice(), &[2]);
    }

    #[tokio::test]
    async fn disabled_completed_client_stays_denied_until_reenabled() {
        let (service, clients, _, _, _, client, media_root) = fixture().await;
        let menu = media_root
            .path()
            .join(crate::infrastructure::pxe::client_mac_script_path(
                client.mac.as_str(),
            ));
        tokio::fs::create_dir_all(menu.parent().unwrap())
            .await
            .unwrap();
        let original = "#!ipxe\necho original client menu\n";
        tokio::fs::write(&menu, original).await.unwrap();

        service.enter(client.id.as_str(), true, true).await.unwrap();
        service
            .finish_locked(client.id.as_str(), false, None)
            .await
            .unwrap();
        let mut disabled = clients.find_by_id(&client.id).await.unwrap().unwrap();
        disabled.enabled = false;
        clients.update(&disabled).await.unwrap();
        service
            .restore_custom_menu_backup(client.id.as_str())
            .await
            .unwrap();

        assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), original);
        assert!(clients
            .boot_menu_backup(client.id.as_str())
            .await
            .unwrap()
            .is_none());

        disabled.enabled = true;
        clients.update(&disabled).await.unwrap();
        service
            .restore_custom_menu_backup(client.id.as_str())
            .await
            .unwrap();

        assert_eq!(tokio::fs::read_to_string(menu).await.unwrap(), original);
        assert!(clients
            .boot_menu_backup(client.id.as_str())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn normal_entry_does_not_require_a_boot_verification_record() {
        let (service, clients, sessions, _, iscsi, client, media_root) = fixture().await;

        let menu = media_root
            .path()
            .join(crate::infrastructure::pxe::client_mac_script_path(
                &client.mac.to_string(),
            ));
        tokio::fs::create_dir_all(menu.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &menu,
            crate::infrastructure::pxe::render_client_script(
                &client.name,
                client.target_iqn.as_deref().unwrap(),
                80,
            ),
        )
        .await
        .unwrap();

        let normal_menu = tokio::fs::read_to_string(&menu).await.unwrap();
        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
        let target = iscsi.target.lock().unwrap().clone().unwrap();
        assert_eq!(session.state, SuperSessionState::Active);
        assert_eq!(
            session.working_clone,
            format!("pool/super-work-{}", session.id.replace('-', ""))
        );
        assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), normal_menu);
        assert_eq!(updated.mode, BootMode::Super);
        assert!(session.installer_media_id.is_none());
        assert_eq!(target.luns.len(), 1);
        assert_eq!(target.luns[0].lun, 0);
        assert_eq!(
            target.luns[0].block_device,
            PathBuf::from(format!("/dev/zvol/{}", session.working_clone))
        );
        assert_eq!(
            target.luns[0].backstore,
            format!("super_super-work-{}", session.id.replace('-', ""))
        );
        assert!(session.isolated_base().is_some());
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::Active
        );

        // The shared dispatcher reads the active Super-session state per boot.
        tokio::fs::write(
            &menu,
            crate::infrastructure::pxe::render_client_script(
                &client.name,
                client.target_iqn.as_deref().unwrap(),
                80,
            ),
        )
        .await
        .unwrap();
        service
            .restore_custom_menu_backup(client.id.as_str())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), normal_menu);

        // Disabling a client during an active session must fail closed.
        let mut disabled = updated;
        disabled.enabled = false;
        clients.update(&disabled).await.unwrap();
        service
            .restore_custom_menu_backup(client.id.as_str())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read_to_string(menu).await.unwrap(), normal_menu);
    }

    #[tokio::test]
    async fn writable_session_exports_an_uncataloged_clone_and_discard_leaves_master_alone() {
        let (service, _, sessions, backend, iscsi, client, _root) = fixture().await;
        let image_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
            .fetch_one(sessions.pool())
            .await
            .unwrap();
        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        let working = &session.working_clone;
        let origin = session.working_origin_snapshot.as_deref().unwrap();
        assert_eq!(
            backend.clone_origin(working).unwrap().as_deref(),
            Some(origin)
        );
        assert_eq!(
            iscsi.target.lock().unwrap().as_ref().unwrap().luns[0].block_device,
            PathBuf::from(format!("/dev/zvol/{working}"))
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM images")
                .fetch_one(sessions.pool())
                .await
                .unwrap(),
            image_count
        );

        service.discard(client.id.as_str()).await.unwrap();
        assert!(!backend.exists(working).unwrap());
        assert!(!backend.exists(origin).unwrap());
        assert!(backend.exists("pool/master@v1").unwrap());
        assert!(backend.rolled_back.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn non_persistent_client_can_enter_super_after_offline_cleanup() {
        let (service, clients, _, backend, iscsi, mut client, _root) = fixture().await;
        client.keep_writeback = false;
        clients.update(&client).await.unwrap();
        iscsi
            .remove_target(client.target_iqn.as_deref().unwrap())
            .unwrap();
        backend
            .destroy(client.writeback.as_deref().unwrap())
            .unwrap();
        iscsi
            .require_target_for_session_lookup
            .store(true, Ordering::SeqCst);

        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        assert_eq!(session.state, SuperSessionState::Active);
        assert_eq!(
            session.working_origin_snapshot,
            Some(format!(
                "pool/master@super-base-{}",
                session.id.replace('-', "")
            ))
        );
        assert!(!backend
            .exists(client.writeback.as_deref().unwrap())
            .unwrap());
    }

    #[tokio::test]
    async fn offline_provisioning_and_ready_clients_can_enter_and_discard_super() {
        for status in [ClientStatus::Provisioning, ClientStatus::Ready] {
            let (service, clients, sessions, _, iscsi, mut client, _root) = fixture().await;
            client.status = status;
            clients.update(&client).await.unwrap();

            iscsi.active_session.store(true, Ordering::SeqCst);
            let error = service
                .enter(client.id.as_str(), false, false)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("active iSCSI session"));
            iscsi.active_session.store(false, Ordering::SeqCst);

            sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES (?, '', '{}')")
                .bind(client.id.as_str())
                .execute(sessions.pool())
                .await
                .unwrap();
            let error = service
                .enter(client.id.as_str(), false, false)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("storage recovery is pending"));
            sqlx::query("DELETE FROM client_offline_resets WHERE client_id = ?")
                .bind(client.id.as_str())
                .execute(sessions.pool())
                .await
                .unwrap();

            let session = service
                .enter(client.id.as_str(), false, false)
                .await
                .unwrap();
            assert_eq!(session.state, SuperSessionState::Active);
            service.discard(client.id.as_str()).await.unwrap();
            let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
            assert_eq!(updated.mode, BootMode::Normal);
        }
    }

    #[tokio::test]
    async fn isolated_save_publishes_release_then_removes_working_storage() {
        let (service, clients, _, backend, iscsi, mut client, _root) = fixture().await;
        client.snapshot = None;
        client.writeback = None;
        client.block_device = Some("/dev/zvol/pool/master".into());
        clients.update(&client).await.unwrap();

        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        let (master, checkpoint) = session.isolated_base().unwrap();
        let original = format!("{master}@{checkpoint}");
        assert!(backend.exists(&original).unwrap());
        assert!(service
            .images
            .create_snapshot("master-id", "during-super")
            .await
            .is_err());

        assert!(backend.exists(&session.working_clone).unwrap());
        assert_eq!(
            iscsi.target.lock().unwrap().as_ref().unwrap().luns[0].block_device,
            PathBuf::from(format!("/dev/zvol/{}", session.working_clone))
        );
        assert!(service.save(client.id.as_str(), None).await.is_err());
        service
            .save(client.id.as_str(), Some("release-2".into()))
            .await
            .unwrap();

        assert!(!backend.exists(&session.working_clone).unwrap());
        assert!(backend.exists("pool/master@v1").unwrap());
        assert!(backend.exists("pool/master@release-2").unwrap());
        assert!(!backend.exists(&original).unwrap());
        assert!(backend.rolled_back.lock().unwrap().is_empty());
        assert_eq!(
            backend
                .origins
                .lock()
                .unwrap()
                .get("pool/CLIENT-A-disk")
                .cloned(),
            Some("pool/master@release-2".into())
        );

        let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(updated.master, "pool/master");
        assert_eq!(updated.snapshot.as_deref(), Some("pool/master@release-2"));
        assert_eq!(updated.writeback.as_deref(), Some("pool/CLIENT-A-disk"));
        assert_eq!(updated.mode, BootMode::Normal);
        let snapshots = service.images.snapshots("master-id").await.unwrap();
        assert!(snapshots
            .iter()
            .any(|snapshot| snapshot.name == "release-2"));
    }

    #[tokio::test]
    async fn super_save_preserves_an_existing_writeback_from_the_previous_snapshot() {
        let (service, clients, _, backend, iscsi, mut client, _root) = fixture().await;
        let dataset = "pool/CLIENT-A-disk";
        backend.clone_image("pool/master@v1", dataset).unwrap();
        client.writeback = Some(dataset.into());
        client.block_device = Some(format!("/dev/zvol/{dataset}"));
        clients.update(&client).await.unwrap();
        // An offline client can have its writeback on disk with no target.
        service
            .iscsi
            .remove_target(client.target_iqn.as_deref().unwrap())
            .unwrap();
        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        iscsi.fail_create_once.store(true, Ordering::SeqCst);
        assert!(service
            .save(client.id.as_str(), Some("release-2".into()))
            .await
            .is_err());
        service
            .save(client.id.as_str(), Some("release-2".into()))
            .await
            .unwrap();

        let saved = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(saved.master, client.master);
        assert_eq!(saved.snapshot.as_deref(), Some("pool/master@release-2"));
        assert_ne!(saved.writeback.as_deref(), Some(dataset));
        assert!(service
            .images
            .get_optional(saved.writeback.as_deref().unwrap())
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            backend.clone_origin(dataset).unwrap().as_deref(),
            Some("pool/master@v1")
        );
        assert_eq!(
            backend
                .clone_origin(saved.writeback.as_deref().unwrap())
                .unwrap()
                .as_deref(),
            saved.snapshot.as_deref()
        );
        assert!(!backend.exists(&session.working_clone).unwrap());
    }

    #[tokio::test]
    async fn windows_snapshot_supplies_two_isolated_normal_boot_disks() {
        let (service, clients, sessions, backend, first_target, first, _root) = fixture().await;
        sqlx::query("UPDATE images SET os_type = 'windows' WHERE id IN ('master-id', 'snap-id')")
            .execute(sessions.pool())
            .await
            .unwrap();
        let mut second = first.clone();
        second.id = ClientId::new();
        second.name = "client-b".into();
        second.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
        second.ip = "192.0.2.2".parse().unwrap();
        second.target_iqn = Some("iqn.test:client-b".into());
        second.block_store = Some("block_client_b".into());
        second.writeback = Some("pool/CLIENT-B-disk".into());
        second.block_device = Some("/dev/zvol/pool/CLIENT-B-disk".into());
        clients.insert(&second).await.unwrap();

        let first_spec = crate::core::reconciliation::storage_spec_for_client(
            &service.config,
            &service.storage,
            sessions.pool(),
            &first,
        )
        .await
        .unwrap()
        .unwrap();
        let second_spec = crate::core::reconciliation::storage_spec_for_client(
            &service.config,
            &service.storage,
            sessions.pool(),
            &second,
        )
        .await
        .unwrap()
        .unwrap();
        let second_target = Arc::new(FakeIscsi::default());
        let second_storage = StorageService::new(backend.clone(), second_target.clone());
        service
            .storage
            .ensure_client_storage_for_boot(&first_spec)
            .unwrap();
        second_storage
            .ensure_client_storage_for_boot(&second_spec)
            .unwrap();

        let first = first_target.target.lock().unwrap().clone().unwrap();
        let second = second_target.target.lock().unwrap().clone().unwrap();
        assert_ne!(first.target_iqn, second.target_iqn);
        assert_ne!(first.luns[0].backstore, second.luns[0].backstore);
        assert_ne!(first.luns[0].block_device, second.luns[0].block_device);
        for spec in [first_spec, second_spec] {
            assert_eq!(
                backend.clone_origin(&spec.dataset).unwrap().as_deref(),
                Some("pool/master@v1")
            );
        }
    }

    #[tokio::test]
    async fn preparing_recovery_reuses_a_checkpoint_created_before_target_publication() {
        let (service, _, sessions, backend, iscsi, client, _root) = fixture().await;
        let mut session = active_session(&client, SuperSessionState::Preparing);
        session.installer_media_id = None;
        let checkpoint = format!("pre-super-{}", session.id.replace('-', ""));
        session.working_origin_snapshot = Some(format!("pool/master@{checkpoint}"));
        sessions.insert(&session).await.unwrap();
        backend.create_snapshot("pool/master", &checkpoint).unwrap();
        iscsi
            .remove_target(client.target_iqn.as_deref().unwrap())
            .unwrap();
        // A second create would fail just as it does on ZFS when the name exists.
        backend.fail_create_snapshot.store(true, Ordering::SeqCst);
        service.recover_incomplete().await.unwrap();
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::Active
        );
        assert!(backend
            .exists(&format!("pool/master@{checkpoint}"))
            .unwrap());
    }

    #[tokio::test]
    async fn isolated_save_keeps_overlay_when_incremental_receive_fails() {
        let (service, clients, _, backend, _, mut client, _root) = fixture().await;
        client.snapshot = None;
        client.writeback = None;
        client.block_device = Some("/dev/zvol/pool/master".into());
        clients.update(&client).await.unwrap();

        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        let checkpoint = session.working_origin_snapshot.unwrap();
        backend.fail_receive.store(true, Ordering::SeqCst);

        assert!(service
            .save(client.id.as_str(), Some("release-2".into()))
            .await
            .is_err());

        // Retain the unpublished changes and base for a retry.
        assert!(backend.exists(&session.working_clone).unwrap());
        assert!(backend.exists(&checkpoint).unwrap());
        assert!(!backend.exists("pool/master@release-2").unwrap());

        service.save(client.id.as_str(), None).await.unwrap();
        assert!(backend.exists("pool/master@release-2").unwrap());
        assert!(!backend.exists(&checkpoint).unwrap());
        let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(updated.snapshot.as_deref(), Some("pool/master@release-2"));
    }

    #[tokio::test]
    async fn legacy_direct_discard_retains_checkpoint_when_rollback_is_unsafe() {
        let (service, clients, sessions, backend, _, client, _root) = fixture().await;
        let mut session = active_session(&client, SuperSessionState::Preparing);
        session.installer_media_id = None;
        session.working_origin_snapshot = Some(format!(
            "pool/master@pre-super-{}",
            session.id.replace('-', "")
        ));
        sessions.insert(&session).await.unwrap();
        service.recover_incomplete().await.unwrap();
        let checkpoint = session.working_origin_snapshot.unwrap();

        backend.newer_snapshot.store(true, Ordering::SeqCst);
        assert!(service.discard(client.id.as_str()).await.is_err());
        assert!(backend.exists(&checkpoint).unwrap());
        assert!(backend.rolled_back.lock().unwrap().is_empty());

        backend.newer_snapshot.store(false, Ordering::SeqCst);
        restarted_service(&service)
            .discard(client.id.as_str())
            .await
            .unwrap();
        assert!(!backend.exists(&checkpoint).unwrap());
        assert_eq!(*backend.rolled_back.lock().unwrap(), [checkpoint]);
        assert_eq!(
            clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
            BootMode::Normal
        );
    }

    #[tokio::test]
    async fn isolated_super_reserves_master_but_allows_snapshot_assignments() {
        let (service, clients, _, _, _, mut client, _root) = fixture().await;
        client.snapshot = None;
        client.writeback = None;
        client.block_device = Some("/dev/zvol/pool/master".into());
        clients.update(&client).await.unwrap();
        let mut other = client.clone();
        other.id = ClientId::new();
        other.name = "client-b".into();
        other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
        other.ip = "192.0.2.2".parse().unwrap();
        other.target_iqn = Some("iqn.test:client-b".into());
        other.block_store = Some("block_client_b".into());
        clients.insert(&other).await.unwrap();
        let error = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap_err();
        assert!(error.is::<crate::persistence::repositories::installer_media::SuperMasterShared>());
        other.snapshot = Some("pool/master@v1".into());
        clients.update(&other).await.unwrap();
        service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        clients.update(&other).await.unwrap();
        other.snapshot = None;
        assert!(clients.update(&other).await.is_err());
        service.discard(client.id.as_str()).await.unwrap();
        clients.update(&other).await.unwrap();
    }

    #[tokio::test]
    async fn image_reservation_blocks_other_clients_until_completion() {
        let (_, clients, sessions, _, _, client, _root) = fixture().await;
        let mut other = client.clone();
        other.id = ClientId::new();
        other.name = "client-b".into();
        other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
        other.ip = "192.0.2.2".parse().unwrap();
        other.target_iqn = Some("iqn.test:client-b".into());
        clients.insert(&other).await.unwrap();

        let first = active_session(&client, SuperSessionState::Preparing);
        let mut second = active_session(&other, SuperSessionState::Preparing);
        second.id = "session2".into();
        second.working_clone = "pool/super-working-session2".into();
        second.prior_snapshot = Some("pool/master@v2".into());
        second.working_origin_snapshot = second.prior_snapshot.clone();
        let (first_result, second_result) =
            tokio::join!(sessions.insert(&first), sessions.insert(&second));
        let first_reserved = first_result.is_ok();
        assert_ne!(first_reserved, second_result.is_ok());
        let (winner, loser, conflict) = if first_reserved {
            (&first, &second, second_result.unwrap_err())
        } else {
            (&second, &first, first_result.unwrap_err())
        };
        assert!(
            conflict.is::<crate::persistence::repositories::installer_media::SuperImageReserved>()
        );
        assert!(sessions
            .transition_state(
                &winner.id,
                SuperSessionState::Preparing,
                SuperSessionState::Completed
            )
            .await
            .unwrap());
        sessions.insert(loser).await.unwrap();
    }

    #[tokio::test]
    async fn normal_entry_does_not_require_installer_media() {
        let (service, _, _, _, iscsi, client, _media_root) = fixture().await;
        sqlx::query("UPDATE installer_media SET is_default = 0")
            .execute(service.sessions.pool())
            .await
            .unwrap();

        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();

        assert!(session.installer_media_id.is_none());
        let target = iscsi.target.lock().unwrap().clone().unwrap();
        assert_eq!(target.luns.len(), 1);
        assert_eq!(target.luns[0].lun, 0);
    }

    #[tokio::test]
    async fn clone_only_active_session_is_left_in_place_on_recovery() {
        let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
        client.mode = BootMode::Super;
        client.status = ClientStatus::Online;
        clients.update(&client).await.unwrap();
        let mut session = active_session(&client, SuperSessionState::Active);
        session.installer_media_id = None;
        let mut spec = service.normal_spec(&client).await.unwrap();
        spec.dataset = session.working_clone.clone();
        spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
        spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        *iscsi.target.lock().unwrap() =
            Some(StorageService::build_super_session_iscsi_spec(&spec, None).unwrap());
        iscsi.active_session.store(true, Ordering::SeqCst);
        sessions.insert(&session).await.unwrap();

        service.recover_incomplete().await.unwrap();

        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().len(), 0);
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::Active
        );
        assert_eq!(iscsi.target.lock().unwrap().as_ref().unwrap().luns.len(), 1);
    }

    #[tokio::test]
    async fn active_recovery_rejects_installer_lun_on_clone_only_session() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
        let mut session = active_session(&client, SuperSessionState::Active);
        session.installer_media_id = None;
        let mut spec = service.normal_spec(&client).await.unwrap();
        spec.dataset = session.working_clone.clone();
        spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
        spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        let media = service.media.get("media-1").await.unwrap().unwrap();
        *iscsi.target.lock().unwrap() = Some(
            StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path))
                .unwrap(),
        );
        sessions.insert(&session).await.unwrap();

        let error = service.recover_incomplete().await.unwrap_err();
        assert!(
            format!("{error:#}").contains("exactly the expected LUNs"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn clone_only_discard_restores_assignment_without_installer_cleanup() {
        let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        let mut session = active_session(&client, SuperSessionState::Active);
        session.installer_media_id = None;
        sessions.insert(&session).await.unwrap();

        service.discard(client.id.as_str()).await.unwrap();

        let restored = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(restored.master, client.master);
        assert_eq!(restored.snapshot, client.snapshot);
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
        let target = iscsi.target.lock().unwrap().clone().unwrap();
        assert_eq!(target.luns.len(), 1);
        let normal = service.normal_spec(&restored).await.unwrap();
        assert_eq!(target.luns[0].backstore, normal.backstore);
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .installer_media_id,
            None
        );
    }

    #[tokio::test]
    async fn entry_rejects_media_integrity_mismatch_before_persisting_session() {
        let (service, _, sessions, _, iscsi, client, media_root) = fixture().await;
        tokio::fs::write(
            media_root.path().join("installer-media/media-1.iso"),
            b"changed media",
        )
        .await
        .unwrap();

        assert!(service.enter(client.id.as_str(), true, true).await.is_err());
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn healthy_active_session_with_live_client_is_left_in_place_on_recovery() {
        let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
        client.status = ClientStatus::Online;
        clients.update(&client).await.unwrap();
        let mut spec = service.normal_spec(&client).await.unwrap();
        spec.dataset = "pool/super-working-session1".into();
        spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
        spec.backstore = StorageService::super_session_working_backstore(&spec.dataset);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        let media = service.media.get("media-1").await.unwrap().unwrap();
        *iscsi.target.lock().unwrap() = Some(
            StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path))
                .unwrap(),
        );
        iscsi.active_session.store(true, Ordering::SeqCst);
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();

        service.recover_incomplete().await.unwrap();
        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().len(), 0);
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::Active
        );
    }

    #[tokio::test]
    async fn active_recovery_rejects_extra_target_luns() {
        let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
        let mut spec = service.normal_spec(&client).await.unwrap();
        spec.dataset = "pool/super-working-session1".into();
        spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
        spec.backstore = StorageService::super_session_working_backstore(&spec.dataset);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        let media = service.media.get("media-1").await.unwrap().unwrap();
        let mut target =
            StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path))
                .unwrap();
        let mut extra = target.luns[1].clone();
        extra.lun = 2;
        extra.backstore = "stale_game_lun".into();
        target.luns.push(extra);
        *iscsi.target.lock().unwrap() = Some(target);
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();

        let result = service.recover_incomplete().await;
        assert!(
            result.is_err(),
            "active target with an extra LUN was accepted"
        );
    }

    #[tokio::test]
    async fn boot_verification_rejects_missing_named_file_lun_mapping() {
        let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
        client.mode = BootMode::Super;
        clients.update(&client).await.unwrap();
        let media = service.media.get("media-1").await.unwrap().unwrap();
        let mut session = active_session(&client, SuperSessionState::Active);
        session.verification_only = true;
        sessions.insert(&session).await.unwrap();

        let mut spec = service.normal_spec(&client).await.unwrap();
        spec.dataset = session.working_clone.clone();
        spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
        spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
        spec.use_game_disk = false;
        spec.game_disks.clear();
        let mut target =
            StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path.clone()))
                .unwrap();
        target.initiator_iqn = None;
        *iscsi.target.lock().unwrap() = Some(target);

        assert!(
            service
                .verify_boot_verification_target(&client, &session, &media)
                .await
                .is_err(),
            "verification must reject a missing named ACL mapping"
        );
    }

    #[tokio::test]
    async fn entry_rejects_extra_lun_after_target_creation_before_activation() {
        let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
        iscsi.extra_after_create.store(true, Ordering::SeqCst);

        let error = service
            .enter(client.id.as_str(), true, true)
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("exactly the expected LUNs"), "{error}");
        assert_eq!(
            clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
            BootMode::Normal
        );
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_entry_removes_only_its_generated_origin_snapshot() {
        let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
        client.snapshot = None;
        client.writeback = None;
        clients.update(&client).await.unwrap();
        iscsi.fail_create_once.store(true, Ordering::SeqCst);

        let error = service
            .enter(client.id.as_str(), true, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("activation failed"), "{error:#}");
        let session = sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap();
        let (dataset, snapshot_name) = session
            .working_origin_snapshot
            .as_deref()
            .unwrap()
            .split_once('@')
            .unwrap();
        assert_eq!(dataset, "pool/master");
        assert!(!service
            .images
            .snapshots(&session.prior_image_id)
            .await
            .unwrap()
            .iter()
            .any(|snapshot| snapshot.name == snapshot_name));
    }

    #[tokio::test]
    async fn discard_removes_generated_origin_snapshot() {
        let (service, clients, _, _, _, mut client, _media_root) = fixture().await;
        client.snapshot = None;
        client.writeback = None;
        clients.update(&client).await.unwrap();

        let session = service.enter(client.id.as_str(), true, true).await.unwrap();
        let snapshot_name = session
            .working_origin_snapshot
            .as_deref()
            .unwrap()
            .split_once('@')
            .unwrap()
            .1
            .to_owned();
        assert!(service
            .images
            .snapshots(&session.prior_image_id)
            .await
            .unwrap()
            .iter()
            .any(|snapshot| snapshot.name == snapshot_name));

        service.discard(client.id.as_str()).await.unwrap();
        assert!(!service
            .images
            .snapshots(&session.prior_image_id)
            .await
            .unwrap()
            .iter()
            .any(|snapshot| snapshot.name == snapshot_name));
    }

    pub(super) struct FakeVolumeSafety {
        fail: bool,
        calls: Mutex<Vec<String>>,
    }
    impl FakeVolumeSafety {
        pub(super) fn check(&self, candidate: &str) -> Result<()> {
            self.calls.lock().unwrap().push(candidate.to_owned());
            anyhow::ensure!(!self.fail, "injected offline verification failure");
            Ok(())
        }
    }

    #[tokio::test]
    async fn super_refuses_identity_and_unfinished_installation_owners() {
        let (service, _, sessions, _, _, client, _root) = fixture().await;
        sqlx::query("INSERT INTO installation_sessions(id,client_id,kind,recipe,media_checksum,prior_master,target_iqn,source_ip,firmware,token,state,created_at,updated_at) VALUES ('install',?,'manual','interactive','synthetic','pool/master','iqn.test:install','192.0.2.1','bios','synthetic','failed','now','now')")
            .bind(client.id.as_str()).execute(sessions.pool()).await.unwrap();
        let error = service
            .enter(client.id.as_str(), true, true)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("unfinished installation"));
        assert!(service
            .finish_locked(client.id.as_str(), true, None)
            .await
            .is_err());
        let pending = active_session(&client, SuperSessionState::Saving);
        assert!(service.recover_one(pending).await.is_err());
        sqlx::query("UPDATE installation_sessions SET state = 'completed', closed_at = 'now'")
            .execute(sessions.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO client_identity_caches(client_id,id,profile_key,source_revision,dataset,snapshot,replacement,state,created_at,updated_at) VALUES (?,'cache','profile','pool/master@v1','pool/cache','pool/cache@identity','pool/replacement','ready','now','now')")
            .bind(client.id.as_str()).execute(sessions.pool()).await.unwrap();
        let error = service
            .enter(client.id.as_str(), true, true)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("identity cache"));
        assert!(service
            .finish_locked(client.id.as_str(), false, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn windows_save_without_worker_retries_offline_verification_before_publication() {
        let (mut service, clients, sessions, backend, _, client, _root) = fixture().await;
        sqlx::query(
            "UPDATE images SET os_type = 'windows' WHERE name = 'pool/super-working-session1'",
        )
        .execute(sessions.pool())
        .await
        .unwrap();
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        let mut session = active_session(&client, SuperSessionState::Active);
        session.id = "12345678-1234-1234-1234-123456789abc".into();
        sessions.insert(&session).await.unwrap();
        let guard = Arc::new(FakeVolumeSafety {
            fail: true,
            calls: Mutex::new(Vec::new()),
        });
        service.volume_safety = Some(guard.clone());
        let error = service.save(client.id.as_str(), None).await.unwrap_err();
        assert!(format!("{error:#}").contains("injected offline verification failure"));
        assert_eq!(guard.calls.lock().unwrap().len(), 1);
        let candidate = service
            .images
            .get(&format!(
                "pool/super-revision-{}",
                session.id.replace('-', "")
            ))
            .await
            .unwrap();
        assert_eq!(candidate.status, "preparing");
        assert!(service
            .images
            .snapshots(&candidate.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            clients
                .find_by_id(&client.id)
                .await
                .unwrap()
                .unwrap()
                .master,
            client.master
        );
        let retry = Arc::new(FakeVolumeSafety {
            fail: false,
            calls: Mutex::new(Vec::new()),
        });
        service.volume_safety = Some(retry.clone());
        assert!(service.discard(client.id.as_str()).await.is_err());
        service.save(client.id.as_str(), None).await.unwrap();
        assert_eq!(
            retry.calls.lock().unwrap().as_slice(),
            guard.calls.lock().unwrap().as_slice()
        );
        assert_eq!(
            clients
                .find_by_id(&client.id)
                .await
                .unwrap()
                .unwrap()
                .master,
            candidate.name
        );
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn save_publishes_independent_revision_and_only_reassigns_its_client() {
        let (service, clients, sessions, backend, iscsi, client, media_root) = fixture().await;
        let mut other = client.clone();
        other.id = ClientId::new();
        other.name = "client-b".into();
        other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
        other.ip = "192.0.2.2".parse().unwrap();
        other.target_iqn = Some("iqn.test:client-b".into());
        clients.insert(&other).await.unwrap();
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        backend.origins.lock().unwrap().insert(
            "pool/super-working-session1".into(),
            "pool/master@v1".into(),
        );
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        let menu = media_root
            .path()
            .join(crate::infrastructure::pxe::client_mac_script_path(
                &client.mac.to_string(),
            ));
        tokio::fs::create_dir_all(menu.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &menu,
            crate::infrastructure::pxe::render_super_boot_denied(),
        )
        .await
        .unwrap();
        service.save(client.id.as_str(), None).await.unwrap();
        let retained = tokio::fs::read_to_string(menu).await.unwrap();
        assert!(retained.contains("Super-session boot denied"));
        let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
        let unchanged = clients.find_by_id(&other.id).await.unwrap().unwrap();
        assert!(updated.master.contains("super-revision-session1"));
        assert!(!backend
            .exists(&format!("{}@super-save-session1", updated.master))
            .unwrap());

        assert_ne!(updated.writeback, client.writeback);
        let expected_device = format!("/dev/zvol/{}", updated.writeback.as_deref().unwrap());
        assert_eq!(
            updated.block_device.as_deref(),
            Some(expected_device.as_str())
        );
        sqlx::query("UPDATE clients SET block_device = '/dev/zvol/stale' WHERE id IN (?, ?)")
            .bind(client.id.as_str())
            .bind(other.id.as_str())
            .execute(sessions.pool())
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/0038_repair_super_save_block_device.sql"
        ))
        .execute(sessions.pool())
        .await
        .unwrap();
        let repaired = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(
            repaired.block_device.as_deref(),
            Some(expected_device.as_str())
        );
        let unrelated = clients.find_by_id(&other.id).await.unwrap().unwrap();
        assert_eq!(unrelated.block_device.as_deref(), Some("/dev/zvol/stale"));
        assert_eq!(unchanged.master, other.master);
        assert_eq!(unchanged.writeback, other.writeback);
        assert_eq!(backend.origins.lock().unwrap().get(&updated.master), None);
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().last(), Some(&1));
    }

    #[tokio::test]
    async fn deleting_an_old_super_revision_removes_only_its_internal_save_snapshot() {
        let (service, clients, sessions, backend, _, client, _root) = fixture().await;
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        service.save(client.id.as_str(), None).await.unwrap();

        let revision = service
            .images
            .get("pool/super-revision-session1")
            .await
            .unwrap();
        let published = service.images.snapshots(&revision.id).await.unwrap();
        assert_eq!(published.len(), 1);
        service.images.delete(&published[0].id).await.unwrap();
        backend
            .create_snapshot(&revision.name, "super-save-session1")
            .unwrap();
        let internal = format!("{}@super-save-session1", revision.name);

        let error = service.images.delete(&revision.id).await.unwrap_err();
        assert!(format!("{error:#}").contains("while clients are assigned"));
        assert!(backend.exists(&internal).unwrap());

        clients.update(&client).await.unwrap();
        service.images.delete(&revision.id).await.unwrap();
        assert!(!backend.exists(&internal).unwrap());
        assert!(!backend.exists(&revision.name).unwrap());
    }

    #[tokio::test]
    async fn discard_restores_prior_assignment_and_isolates_another_client() {
        let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
        let mut other = client.clone();
        other.id = ClientId::new();
        other.name = "client-b".into();
        other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
        other.ip = "192.0.2.2".parse().unwrap();
        other.target_iqn = Some("iqn.test:client-b".into());
        clients.insert(&other).await.unwrap();
        let mut diverged = client.clone();
        diverged.master = "pool/changed-during-session".into();
        diverged.snapshot = Some("pool/changed-during-session@later".into());
        clients.update(&diverged).await.unwrap();
        clients
            .set_game_selection(&client.id, &["pool/game-games".into()])
            .await
            .unwrap();
        let game_clone = crate::application::storage_service::game_clone_dataset(
            client.id.as_str(),
            "pool/game-games",
        );
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        backend.datasets.lock().unwrap().insert(game_clone.clone());
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        service.discard(client.id.as_str()).await.unwrap();
        let restored = clients.find_by_id(&client.id).await.unwrap().unwrap();
        let unchanged = clients.find_by_id(&other.id).await.unwrap().unwrap();
        assert_eq!(restored.master, client.master);
        assert_eq!(restored.snapshot, client.snapshot);
        assert_eq!(restored.writeback, client.writeback);
        assert!(service
            .images
            .snapshots("master-id")
            .await
            .unwrap()
            .iter()
            .any(|snapshot| snapshot.name == "v1"));
        assert_eq!(unchanged.master, other.master);
        assert_eq!(unchanged.writeback, other.writeback);
        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().last(), Some(&1));
        assert!(!restored.use_game_disk);
        assert_eq!(
            clients.game_selection(&client.id).await.unwrap(),
            vec!["pool/game-games"]
        );
        assert!(backend.datasets.lock().unwrap().contains(&game_clone));
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn discard_restores_selected_game_lun_when_game_disk_is_enabled() {
        let (service, clients, sessions, backend, iscsi, mut client, media_root) = fixture().await;
        client.use_game_disk = true;
        clients.update(&client).await.unwrap();
        clients
            .set_game_selection(&client.id, &["pool/game-games".into()])
            .await
            .unwrap();
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        let menu = media_root
            .path()
            .join(crate::infrastructure::pxe::client_mac_script_path(
                &client.mac.to_string(),
            ));
        tokio::fs::create_dir_all(menu.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &menu,
            crate::infrastructure::pxe::render_super_boot_denied(),
        )
        .await
        .unwrap();

        service.discard(client.id.as_str()).await.unwrap();
        let retained = tokio::fs::read_to_string(menu).await.unwrap();
        assert!(retained.contains("Super-session boot denied"));
        assert_eq!(iscsi.seen_lun_counts.lock().unwrap().last(), Some(&2));
        assert!(backend.datasets.lock().unwrap().contains(
            &crate::application::storage_service::game_clone_dataset(
                client.id.as_str(),
                "pool/game-games"
            )
        ));
    }

    #[tokio::test]
    async fn save_target_failure_is_retried_from_durable_saving_state() {
        let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        backend.origins.lock().unwrap().insert(
            "pool/super-working-session1".into(),
            "pool/master@v1".into(),
        );
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        iscsi.fail_create_once.store(true, Ordering::SeqCst);

        assert!(service.save(client.id.as_str(), None).await.is_err());
        let recovery = sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovery.state, SuperSessionState::RecoveryRequired);
        assert_eq!(recovery.resume_state, Some(SuperSessionState::Saving));
        restarted_service(&service)
            .recover_incomplete()
            .await
            .unwrap();
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
        assert!(clients
            .find_by_id(&client.id)
            .await
            .unwrap()
            .unwrap()
            .master
            .contains("super-revision-session1"));
    }

    #[tokio::test]
    async fn target_failure_retains_recovery_record_and_retry_completes_discard() {
        let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        iscsi.fail_create_once.store(true, Ordering::SeqCst);
        assert!(service.discard(client.id.as_str()).await.is_err());
        let recovery = sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovery.state, SuperSessionState::RecoveryRequired);
        assert_eq!(recovery.resume_state, Some(SuperSessionState::Discarding));
        restarted_service(&service)
            .recover_incomplete()
            .await
            .unwrap();
        assert!(sessions.list_incomplete().await.unwrap().is_empty());
        assert_eq!(
            clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
            BootMode::Normal
        );
    }

    #[tokio::test]
    async fn reports_when_failure_cannot_be_marked_for_recovery() {
        let (service, _clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
        backend
            .datasets
            .lock()
            .unwrap()
            .insert("pool/super-working-session1".into());
        backend.origins.lock().unwrap().insert(
            "pool/super-working-session1".into(),
            "pool/master@v1".into(),
        );
        sessions
            .insert(&active_session(&client, SuperSessionState::Active))
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER reject_super_recovery BEFORE UPDATE OF state ON super_sessions WHEN NEW.state = 'recovery_required' BEGIN SELECT RAISE(ABORT, 'forced recovery journal failure'); END")
            .execute(sessions.pool())
            .await
            .unwrap();
        iscsi.fail_create_once.store(true, Ordering::SeqCst);

        let error = service.save(client.id.as_str(), None).await.unwrap_err();
        let detail = format!("{error:#}");
        assert!(
            detail.contains("could not persist recovery state"),
            "{detail}"
        );
        assert!(
            detail.contains("forced recovery journal failure"),
            "{detail}"
        );
        assert_eq!(
            sessions
                .get_for_client(client.id.as_str())
                .await
                .unwrap()
                .unwrap()
                .state,
            SuperSessionState::Saving,
            "the durable in-progress state remains retryable"
        );
    }
}
