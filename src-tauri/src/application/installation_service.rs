//! Client-bound installation sessions. Partitioning is performed only by scoped, identity-gated boot payloads.
use crate::{
    application::{image_service::Publication, saved_network_cards},
    core::image::CreateImageRequest,
    domain::{Client, InstallerProfile, WindowsProfile},
    infrastructure::iscsi::{ChapCredentials, IscsiLunSpec, IscsiTargetSpec},
    infrastructure::pxe::{
        installation::{self, RenderContext},
        windows_client_tools,
        windows_editions::windows_editions,
    },
    persistence::repositories::installation::{InstallationRepository, InstallationSession},
    state::AppState,
};
use anyhow::{ensure, Context, Result};
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{net::IpAddr, path::PathBuf};
use uuid::Uuid;

mod windows_profiles;
mod winpe_assets;

pub(crate) use windows_profiles::WindowsProfiles;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInstallation {
    pub recipe: String,
    #[serde(default)]
    pub capture_windows: bool,
    pub raw_capture_source: Option<String>,
    #[serde(default)]
    pub raw_capture_sparse: bool,
    #[serde(default)]
    pub media_id: String,
    /// Edition to install from Windows media: its image number in
    /// `install.wim`. The first one if absent.
    pub windows_image_index: Option<u32>,
    pub image_name: Option<String>,
    pub size_gb: Option<u64>,
    pub source_image_id: Option<String>,
    pub source_snapshot: Option<String>,
    pub super_client_id: Option<String>,
    #[serde(default)]
    pub super_client_tools: bool,
    #[serde(default)]
    pub super_verify_only: bool,
    /// Adaptation only: the snapshot the result adds to the source image.
    #[serde(default)]
    pub publish_snapshot: Option<String>,
    #[serde(default)]
    pub regression_clients: Vec<String>,
    /// Windows only: saved network cards the image is also prepared for.
    #[serde(default)]
    pub saved_network_cards: Vec<i64>,
    #[serde(default)]
    pub assign_on_ready: bool,
    pub confirm_erase: bool,
    pub username: Option<String>,
    pub password_hash: Option<String>,
    #[serde(default)]
    pub profile: Option<InstallerProfile>,
    /// A new Windows installation only: answers to its first-run questions.
    #[serde(default)]
    pub windows_profile: Option<WindowsProfile>,
    /// Nobody sits at the client, so WinPE starts without its operator window.
    #[serde(skip)]
    pub unattended: bool,
    #[serde(skip)]
    pub shared_boot_nic_groups: Option<Vec<Vec<String>>>,
    #[serde(skip)]
    pub expected_boot_nic_instance: Option<String>,
    #[serde(skip)]
    pub shared_boot_driver_ids: Option<Vec<String>>,
    #[serde(skip)]
    pub shared_driver_revision_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallationReport {
    pub state: String,
    pub progress: i64,
    pub message: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdaptationInventory {
    #[serde(default)]
    pub boot_nic_ids: Vec<String>,
    #[serde(default)]
    pub boot_nic_mac: Option<String>,
    #[serde(default)]
    pub boot_nic_instance_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct AdaptationBootScope {
    #[serde(default)]
    shared_boot_nic_groups: Option<Vec<Vec<String>>>,
    #[serde(default)]
    expected_boot_nic_instance: Option<String>,
    #[serde(default)]
    shared_boot_driver_ids: Option<Vec<String>>,
    #[serde(default)]
    shared_driver_revision_id: Option<String>,
}

struct ResolvedAdaptationBootScope {
    boot_nic_groups: Vec<Vec<String>>,
    shared_driver_ids: Option<Vec<String>>,
    boot_nic_instances: Vec<String>,
}

fn adaptation_boot_scope(
    session_config: &str,
    current_boot_nic_ids: &[String],
    reported_instance: Option<&str>,
) -> Result<ResolvedAdaptationBootScope> {
    let scope: AdaptationBootScope =
        serde_json::from_str(session_config).context("installation adaptation scope is invalid")?;
    // A managed revision is cached for one PCI location. Never publish a
    // different adapter under the inventory used to compute that revision.
    let instance = crate::infrastructure::pxe::nic_inventory::validate_boot_nic_instance_id(
        reported_instance,
    )?;
    if let Some(expected) = scope.expected_boot_nic_instance {
        ensure!(
            instance.is_some_and(|id| id.eq_ignore_ascii_case(&expected)),
            "iSCSI Boot NIC instance changed since preparation; refresh the client's WinPE inventory"
        );
    }
    let boot_nic_instances = instance.into_iter().map(str::to_owned).collect::<Vec<_>>();
    if let Some(instance) = instance {
        crate::infrastructure::pxe::driver_selection::validate_boot_pci_instance(
            instance,
            current_boot_nic_ids,
        )?;
    }
    match (scope.shared_boot_nic_groups, scope.shared_boot_driver_ids) {
        (Some(groups), Some(driver_ids)) => {
            ensure!(!groups.is_empty(), "shared Windows Boot NIC scope is empty");
            ensure!(
                !driver_ids.is_empty(),
                "shared Windows driver scope is empty"
            );
            let mut groups = groups
                .iter()
                .map(|group| {
                    crate::infrastructure::pxe::normalize_hardware_ids(group)
                        .map_err(anyhow::Error::msg)
                })
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                groups.iter().all(|group| !group.is_empty()),
                "shared Windows Boot NIC scope contains an empty group"
            );
            groups.push(current_boot_nic_ids.to_vec());
            Ok(ResolvedAdaptationBootScope {
                boot_nic_groups: groups,
                shared_driver_ids: Some(driver_ids),
                boot_nic_instances,
            })
        }
        (None, None) => Ok(ResolvedAdaptationBootScope {
            boot_nic_groups: vec![current_boot_nic_ids.to_vec()],
            shared_driver_ids: None,
            boot_nic_instances,
        }),
        _ => anyhow::bail!("shared Windows adaptation scope is incomplete"),
    }
}

fn shared_driver_revision_id(session_config: &str) -> Result<Option<String>> {
    let scope: AdaptationBootScope =
        serde_json::from_str(session_config).context("installation adaptation scope is invalid")?;
    Ok(scope.shared_driver_revision_id)
}

/// Snapshot an automatically assigned image gets when it has none to boot from.
const PUBLISHED_SNAPSHOT: &str = "installed";
/// Time for the client monitor to notice, after a server restart, that a client is off.
const FIRST_BOOT_STATUS_DELAY: Duration = Duration::minutes(2);

fn serviced_snapshot_name(revision_id: &str) -> Result<String> {
    let compact_id = revision_id.replace('-', "");
    ensure!(
        compact_id.len() >= 12,
        "shared Windows revision ID is invalid"
    );
    Ok(format!("serviced-{compact_id}"))
}

/// An adaptation adds what it built to its source image: the snapshot it
/// started from and the one it adds.
pub(crate) struct IntoSource {
    pub(crate) source_id: String,
    pub(crate) origin: String,
    pub(crate) release: String,
}

fn card_bundle_id(session_id: &str, card: i64) -> String {
    format!("{session_id}-card{card}")
}

/// How WinPE adds one saved card: its driver, boot arming and registry entries.
/// A card without a catalog driver uses the one Windows brings along.
fn saved_card_manifest(
    plugin: &crate::infrastructure::pxe::NetworkDriverInjectionPlugin,
    catalog: &[crate::infrastructure::pxe::NetworkDriverPackage],
    session_id: &str,
    card: saved_network_cards::CardIdentity,
) -> Result<(i64, serde_json::Value)> {
    let target = crate::infrastructure::pxe::ImageDriverTarget {
        architecture: Some("amd64".to_owned()),
        boot_nic_ids: card.nic.hardware_ids.clone(),
        ..Default::default()
    };
    let packages = crate::infrastructure::pxe::select_compatible_for_image(catalog, &target)
        .into_iter()
        .map(|selected| selected.driver_id)
        .collect::<Vec<_>>();
    let mut boot_arm = crate::infrastructure::pxe::boot_arm_config_for_client(
        catalog,
        &packages,
        &[card.nic.hardware_ids],
        std::slice::from_ref(&card.nic.instance_id),
        crate::infrastructure::pxe::BootNicIdentitySource::LiveWinPe,
    )?;
    boot_arm.boot_driver_inf_sha256 = Some(card.nic.inf_sha256.clone());
    let bundle = if packages.is_empty() {
        None
    } else {
        Some(plugin.build_session_bundle(&card_bundle_id(session_id, card.id), &packages)?)
    };
    Ok((
        card.id,
        json!({
            "name": card.nic.name,
            "instance_id": card.nic.instance_id,
            "inf_sha256": card.nic.inf_sha256,
            "registry": card.nic.registry,
            "boot_arm": boot_arm,
            "driver_bundle_sha256": bundle.as_ref().map(|bundle| &bundle.sha256),
            "driver_bundle_bytes": bundle.as_ref().map(|bundle| bundle.bytes),
        }),
    ))
}

/// `None` for sessions that publish their draft as an image of its own.
pub(crate) fn publication_target(config_json: &str) -> Result<Option<IntoSource>> {
    let config: serde_json::Value =
        serde_json::from_str(config_json).context("installation configuration is invalid")?;
    let text = |key: &str| config[key].as_str().map(str::to_owned);
    Ok(text("publish_snapshot").and_then(|release| {
        Some(IntoSource {
            source_id: text("source_image_id")?,
            origin: text("source_snapshot")?,
            release,
        })
    }))
}

/// The WinPE image may bake an old servicer; the server is the source of truth.
/// Return `(bytes, lowercase sha256)` for the current helper under the boot root.
fn servicer_metadata(root: &std::path::Path, name: &str) -> Option<(u64, String)> {
    let path = root.join("tools/windows-servicer").join(name);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    Some((bytes.len() as u64, format!("{:x}", Sha256::digest(&bytes))))
}
#[derive(Clone)]
pub struct InstallationService {
    state: AppState,
    pub repository: InstallationRepository,
}
impl InstallationService {
    pub fn new(state: AppState) -> Self {
        Self {
            repository: InstallationRepository::new(state.db_pool.clone()),
            state,
        }
    }
    pub fn resume_saving(&self, id: String) {
        let service = self.clone();
        tokio::spawn(async move {
            if service.save_after_installer(&id).await.is_err() {
                tracing::error!(session_id = %id, "failed to resume installation save");
            }
        });
    }
    pub fn resume_published_cleanup(&self, id: String) {
        let service = self.clone();
        tokio::spawn(async move {
            if let Err(error) = service.cleanup_published(&id).await {
                tracing::warn!(session_id = %id, %error, "published image cleanup remains pending");
                if let Err(record_error) =
                    service.repository.record_published_cleanup_error(&id).await
                {
                    tracing::warn!(session_id = %id, %record_error, "failed to record published image cleanup error");
                }
            }
        });
    }
    pub async fn sweep_deadlines(&self) -> Result<()> {
        for session in self.repository.expired_sessions().await? {
            let (state, message) = match session.state.as_str() {
                "verifying" => ("verification_failed", "Normal boot verification deadline expired"),
                "waiting" => ("cancelled", "Installer boot window expired; session credentials were revoked"),
                _ => ("recovery_required", "Installation phase deadline expired; verify the client is powered off before cleanup"),
            };
            {
                // Expiring a session mutates client storage ownership, so the
                // sweep holds the client's mutation lock for the transition.
                // close_recovery takes the lock itself for the cancelled path.
                let _guard = self
                    .state
                    .client_mutations
                    .lock_client_and_resource(&session.client_id, "verified-image-factory")
                    .await;
                // One failed session must not stop the sweep. A concurrent change
                // leaves the session for the next sweep or for its new owner.
                if let Err(error) = self
                    .repository
                    .transition(&session, state, session.progress, message)
                    .await
                {
                    tracing::warn!(
                        session_id = %session.id,
                        from = %session.state,
                        to = state,
                        error = %format_args!("{error:#}"),
                        "failed to expire installation session"
                    );
                    continue;
                }
            }
            if state == "cancelled" {
                if let Err(error) = self.close_recovery(&session.id).await {
                    tracing::warn!(session_id = %session.id, %error, "expired installer cleanup remains pending");
                }
            }
        }
        // Normally its own task ends such a session. This one waits for it, and
        // takes over if a storage query failed in between.
        for id in self.repository.expired_first_boots().await? {
            self.resume_saving(id);
        }
        // Covers every other way a session can stop needing its password.
        self.state
            .application
            .windows_profiles
            .forget_finished(&self.repository)
            .await
    }
    async fn cleanup_published(&self, id: &str) -> Result<()> {
        let initial = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        let _guard = self
            .state
            .client_mutations
            .lock_client_and_resource(&initial.client_id, "verified-image-factory")
            .await;
        let mut session = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        ensure!(
            session.state == "published" && session.closed_at.is_none(),
            "published cleanup is not pending"
        );
        let deadline = Utc::now() + Duration::minutes(30);
        let target = session.verification_target_iqn.clone();
        // The verification client logs in to the verification target and to
        // the session's installer target. Both must be idle before their
        // VOLUMEs are snapshotted or reassigned, or the assignment fails
        // while the client is still shutting down.
        let mut targets = vec![session.target_iqn.clone()];
        targets.extend(target.clone());
        loop {
            let mut active = false;
            for target_check in &targets {
                let target_check = target_check.clone();
                active |= tokio::task::spawn_blocking(move || {
                    crate::infrastructure::iscsi::target_has_active_sessions(&target_check)
                })
                .await??;
            }
            let client = self.client(&session.verification_clients()?.0).await?;
            if !active && !client.is_online() {
                break;
            }
            ensure!(
                Utc::now() < deadline,
                "client has not powered off after verification; cleanup remains pending"
            );
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        // The session's installer target is not reused after publication, and
        // leaving it behind holds the published VOLUME and the installer-media
        // backstore open. Remove it with its backstores before snapshots and
        // assignment, exactly like the cancelled/close path does.
        let session_target = session.target_iqn.clone();
        let storage = self.state.application.storage.clone();
        tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&session_target))
            .await?
            .context("failed to remove published installer target")?;
        if let Some(target_to_remove) = target {
            let storage = self.state.application.storage.clone();
            tokio::task::spawn_blocking(move || {
                storage.remove_owned_session_target(&target_to_remove)
            })
            .await?
            .context("failed to remove published verification target")?;
        }
        if let Some(candidate) = session.verification_image_id.as_deref() {
            self.state
                .application
                .images
                .delete_published_cleanup_image(&session.id, candidate, "verifying")
                .await
                .with_context(|| {
                    format!("failed to delete verification candidate image {candidate}")
                })?;
        }
        if let (Some(draft), Some(snapshot)) = (
            session.draft_image_id.as_deref(),
            session.verification_snapshot.as_deref(),
        ) {
            self.state
                .application
                .images
                .delete_session_snapshot(draft, snapshot)
                .await
                .with_context(|| {
                    format!("failed to delete verification snapshot {snapshot} for draft {draft}")
                })?;
        }
        if session.super_owner()?.is_some() {
            self.remove_adaptation_bundle(&session.id).await;
            return self.repository.finish_published_cleanup(&session).await;
        }
        self.save_network_cards(&session).await;
        self.publish_into_source(&mut session).await?;
        if let Some(revision_id) = shared_driver_revision_id(&session.config_json)? {
            let image_id = session
                .published_image_id
                .as_deref()
                .context("published shared Windows revision has no image")?;
            let snapshot_name = serviced_snapshot_name(&revision_id)?;
            let snapshots = self.state.application.images.snapshots(image_id).await?;
            if !snapshots
                .iter()
                .any(|snapshot| snapshot.name == snapshot_name && snapshot.status == "ready")
            {
                self.state
                    .application
                    .images
                    .create_snapshot(image_id, &snapshot_name)
                    .await?;
            }
            crate::application::windows_servicing::publish_managed_revision(
                &self.state.db_pool,
                &revision_id,
                image_id,
            )
            .await?;
        }
        self.remove_adaptation_bundle(&session.id).await;
        self.repository
            .finish_published_cleanup(&session)
            .await
            .context("failed to finalize published cleanup")?;
        if !session.assign_on_ready {
            return Ok(());
        }
        // The closed session no longer reserves the client; this task still
        // holds its mutation lock.
        let error = self.assign_published_image(&session).await.err();
        if let Some(error) = &error {
            tracing::warn!(session_id = %session.id, error = %format_args!("{error:#}"), "published image assignment failed");
        }
        self.repository
            .record_assignment(&session.id, error.map(|error| error.to_string()).as_deref())
            .await
            .context("failed to record the published image assignment")
    }
    /// Keep the cards this session prepared the image for, so that other images
    /// can get them without the PC. Missing one never blocks a publication.
    async fn save_network_cards(&self, session: &InstallationSession) {
        // A server build only adds its own virtual card, which every build has.
        if session.recipe != "windows" || session.unattended() {
            return;
        }
        let Some(draft_id) = session.draft_image_id.as_deref() else {
            return;
        };
        let saved = async {
            let draft = self.state.application.images.get(draft_id).await?;
            let source = session.image_name.as_deref().unwrap_or(&draft.name);
            saved_network_cards::save_from_draft(&self.state, &draft.name, source).await
        }
        .await;
        if let Err(error) = saved {
            tracing::warn!(session_id = %session.id, error = %format_args!("{error:#}"), "could not save the network cards of the image");
        }
    }

    /// Make the disk of a verified first boot the image, and only then publish it.
    ///
    /// The draft was saved before that boot and still holds the answer file
    /// with the account password. Every step is recorded, and the image stays a
    /// private draft until the old draft is gone, so a stopped server or a failed
    /// step never exposes it. The caller holds the client's mutation lock.
    async fn finish_first_boot(&self, id: &str) -> Result<()> {
        let result = async {
            let session = self
                .repository
                .get(id)
                .await?
                .context("installation session does not exist")?;
            if session.first_boot_state.is_none() {
                // Finished while this task waited for the lock.
                return Ok(());
            }
            if session.first_boot_state.as_deref() == Some("shutting_down")
                && !self
                    .detach_first_boot(&session, FIRST_BOOT_STATUS_DELAY)
                    .await?
            {
                return Ok(());
            }
            self.take_over_first_boot(id).await
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(session_id = %id, error = %format_args!("{error:#}"), "the first boot is not published yet");
            self.repository
                .record_save_error(id, "The verified Windows disk could not replace the draft yet, so the image stays private. Retry continues where it stopped.")
                .await?;
        }
        result
    }

    /// Wait for Windows to shut down by itself and remove its targets. Returns
    /// false after recording a failure when it is still running at the deadline.
    /// A client found off later still passes: the offline check of the disk, not
    /// the deadline, keeps an unclean one from being published. `status_delay` allows for a client status that is
    /// older than this server process.
    async fn detach_first_boot(
        &self,
        session: &InstallationSession,
        status_delay: Duration,
    ) -> Result<bool> {
        let deadline = session
            .phase_deadline
            .as_deref()
            .context("shutdown deadline is missing")?
            .parse::<chrono::DateTime<Utc>>()?
            .max(Utc::now() + status_delay);
        let mut targets = vec![session.target_iqn.clone()];
        targets.extend(session.verification_target_iqn.clone());
        loop {
            let mut active = false;
            for target in targets.clone() {
                active |= tokio::task::spawn_blocking(move || {
                    crate::infrastructure::iscsi::target_has_active_sessions(&target)
                })
                .await??;
            }
            if !active && !self.client(&session.client_id).await?.is_online() {
                break;
            }
            if Utc::now() >= deadline {
                // Recorded before the build machine is switched off.
                self.repository
                    .fail_first_boot(session, "Windows did not shut down after its first boot, so its disk is not published. Power the client off, then retry: the first boot starts again from the saved draft.")
                    .await?;
                return Ok(false);
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        for target in targets {
            let storage = self.state.application.storage.clone();
            tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&target))
                .await?
                .context("failed to remove a target of the first boot")?;
        }
        Ok(true)
    }

    /// The steps of [`Self::finish_first_boot`] after the client is detached.
    async fn take_over_first_boot(&self, id: &str) -> Result<()> {
        let images = &self.state.application.images;
        let load = || async {
            self.repository
                .get(id)
                .await?
                .context("installation session does not exist")
        };
        let mut session = load().await?;
        let draft_id = session
            .draft_image_id
            .clone()
            .context("draft image is missing")?;
        let draft = images.get(&draft_id).await?;
        let origin = session
            .verification_snapshot
            .clone()
            .context("verification snapshot is missing")?;
        if session.first_boot_state.as_deref() == Some("shutting_down") {
            let candidate = session
                .verification_image_id
                .as_deref()
                .context("the verified Windows disk is missing")?;
            let candidate = images.get(candidate).await?;
            if let Err(error) = images.verify_first_boot(&candidate.name).await {
                tracing::warn!(session_id = %id, error = %format_args!("{error:#}"), "the disk of the first boot cannot be published");
                let message = if error
                    .is::<crate::infrastructure::pxe::windows_first_boot::AnswerFileLeftAlone>(
                ) {
                    "Windows has or used an answer file in a place that the cleanup does not touch, probably from the installation media. It could hold the account password, so the disk is not published. Retrying this draft fails again: clear the recovery and start a new installation from different media."
                } else {
                    "The disk of the first boot was not shut down cleanly, still holds its answer file, or could not be checked, so it is not published. Retry starts the first boot again from the saved draft."
                };
                return self.repository.fail_first_boot(&session, message).await;
            }
            let (retired, guid) = images
                .plan_retirement(&draft.name, PUBLISHED_SNAPSHOT)
                .await?;
            self.repository
                .begin_first_boot_adoption(id, &retired, &guid)
                .await?;
            session = load().await?;
        }
        let (retired, guid) = session
            .retired_volume
            .clone()
            .zip(session.retired_volume_guid.clone())
            .context("the identity of the replaced draft is missing")?;
        if session.first_boot_state.as_deref() == Some("adopting") {
            // Without a candidate, an earlier attempt completed the adoption.
            if let Some(candidate_id) = session.verification_image_id.as_deref() {
                let candidate = images.get(candidate_id).await?;
                if let Publication::Refused(reason) = images
                    .publish_replacing(
                        &draft_id,
                        &origin,
                        &candidate.name,
                        PUBLISHED_SNAPSHOT,
                        Some(&guid),
                    )
                    .await?
                {
                    let unchanged = images
                        .is_clone_of(&candidate.name, &format!("{}@{origin}", draft.name))
                        .await?
                        && !images.retired_volume_remains(&retired, &guid).await?;
                    ensure!(
                        unchanged,
                        "the image could not take over the verified Windows disk: {reason}"
                    );
                    tracing::warn!(session_id = %id, "the draft could not take over the verified disk: {reason}");
                    return self
                        .repository
                        .fail_first_boot(&session, "The image could not take over the verified Windows disk. Retry starts the first boot again from the saved draft.")
                        .await;
                }
                images
                    .delete_published_cleanup_image(id, candidate_id, "verifying")
                    .await?;
            }
            self.repository.record_first_boot_adopted(id).await?;
        }
        images
            .discard_replaced_draft(&draft, &origin, &retired, &guid)
            .await?;
        images
            .publish_first_boot(id, &draft_id, PUBLISHED_SNAPSHOT)
            .await?;
        self.resume_published_cleanup(id.to_owned());
        Ok(())
    }

    /// Add a verified adaptation to its source image and drop the draft. When
    /// the source can no longer take it, the draft is published as an image
    /// instead, so verified work is never lost. Safe to retry.
    async fn publish_into_source(&self, session: &mut InstallationSession) -> Result<()> {
        let Some(into) = publication_target(&session.config_json)? else {
            return Ok(());
        };
        let (Some(published), Some(draft_id)) = (
            session.published_image_id.clone(),
            session.draft_image_id.clone(),
        ) else {
            return Ok(());
        };
        if published == draft_id {
            return Ok(());
        }
        let images = &self.state.application.images;
        let draft = images.get(&draft_id).await?;
        let already_published = serde_json::from_str::<serde_json::Value>(&session.config_json)?
            .get("adaptation_published")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let publication = if already_published {
            Publication::Added
        } else {
            images
                .publish_into_source(&into.source_id, &into.origin, &draft.name, &into.release)
                .await?
        };
        match publication {
            Publication::Added => {
                if !already_published {
                    self.repository
                        .record_published_adaptation(&session.id, &draft_id)
                        .await?;
                }
                images
                    .remove_staged_snapshot(&draft.name, &into.release)
                    .await?;
                images
                    .delete_published_cleanup_image(&session.id, &draft_id, "draft")
                    .await?;
                session.draft_image_id = None;
            }
            Publication::Refused(reason) => {
                tracing::warn!(session_id = %session.id, "the source image cannot take the adaptation, publishing '{}' instead: {reason}", draft.name);
                if draft.status == "draft" {
                    images
                        .publish_draft(&draft_id, "Published after verified normal boot".into())
                        .await?;
                }
                self.repository
                    .publish_draft_instead(&session.id, &draft_id, &draft.name)
                    .await?;
                session.published_image_id = Some(draft_id);
            }
        }
        Ok(())
    }

    /// Bundles live outside the Apache-served boot root so they stay token-scoped.
    fn driver_bundle_root(&self) -> std::path::PathBuf {
        if self.state.data_dir.as_os_str().is_empty() {
            std::env::temp_dir().join("diskless-manager-installer-bundles")
        } else {
            self.state.data_dir.join("installer-bundles")
        }
    }
    /// Booted clients reach the scoped installer API on the enrollment
    /// listener, not on the Apache vhost that serves kernel and initrd files.
    pub(crate) fn installer_api_base(settings: &crate::core::config::Settings) -> String {
        format!(
            "http://{}:{}",
            settings.http.server_ip,
            crate::infrastructure::pxe::ENROLL_PORT
        )
    }
    /// Cleanup failure bookkeeping must never replace the error it describes.
    async fn record_cleanup_failure(&self, id: &str, message: &str) {
        if let Err(error) = self.repository.record_cleanup_failure(id, message).await {
            tracing::warn!(session_id = %id, %error, "failed to record installation cleanup failure");
        }
    }
    /// Driver bundles are disposable; failure to remove one must not block cleanup.
    async fn remove_adaptation_bundle(&self, id: &str) {
        let root = self.state.settings.read().await.http.root_dir.clone();
        let bundle_root = self.driver_bundle_root();
        let session_id = id.to_owned();
        if let Ok(Err(error)) = tokio::task::spawn_blocking(move || {
            crate::infrastructure::pxe::NetworkDriverInjectionPlugin::new(root)
                .with_bundle_directory(bundle_root)
                .remove_session_bundle(&session_id)
        })
        .await
        {
            tracing::warn!(session_id = %id, %error, "failed to remove installation driver bundle");
        }
    }
    /// Assign the published image like an administrator would, after the
    /// verification client is off. Failure is recorded on the session but never
    /// unpublishes or removes the image. Clients boot a private clone of a
    /// snapshot; an image assigned without one is refused at boot.
    async fn assign_published_image(&self, session: &InstallationSession) -> Result<()> {
        let image_id = session
            .published_image_id
            .as_deref()
            .context("published image is missing")?;
        let images = &self.state.application.images;
        let image = images.get(image_id).await?;
        ensure!(
            image.status == "ready",
            "published image is not ready for assignment"
        );
        let client = self.client(&session.client_id).await?;
        self.ensure_offline(&client).await?;
        self.ensure_assigned_volume_unmounted(&client).await?;
        let snapshot = match (
            shared_driver_revision_id(&session.config_json)?,
            publication_target(&session.config_json)?,
        ) {
            (Some(revision), _) => serviced_snapshot_name(&revision)?,
            (None, Some(into)) => into.release,
            (None, None) => PUBLISHED_SNAPSHOT.to_owned(),
        };
        if !images
            .snapshots(image_id)
            .await?
            .iter()
            .any(|existing| existing.name == snapshot && existing.status == "ready")
        {
            images.create_snapshot(image_id, &snapshot).await?;
        }
        crate::api::handlers::clients::apply_assignment_locked(
            &self.state,
            &session.client_id,
            crate::core::client::UpdateClientRequest {
                snapshot: Some(format!("{}@{snapshot}", image.name)),
                master: Some(image.name),
                ..Default::default()
            },
        )
        .await?;
        // This image was made for this client. A group would otherwise put its
        // own image back at the next boot.
        crate::application::client_groups::keep_own_image(&self.state.db_pool, &session.client_id)
            .await
            .context("the image is assigned, but the client still follows its group's image")
    }
    /// The owned task retains mutation guards if an HTTP timeout drops the waiting request.
    pub async fn create(
        &self,
        client: String,
        request: CreateInstallation,
    ) -> Result<InstallationSession> {
        let service = self.clone();
        tokio::spawn(async move { service.prepare(&client, request).await }).await?
    }

    /// Render the answer files for a request without creating a session,
    /// touching storage, or requiring the client to be offline.
    pub async fn preview(
        &self,
        client_id: &str,
        request: CreateInstallation,
    ) -> Result<serde_json::Value> {
        validate_request(&request)?;
        let client = self.client(client_id).await?;
        if let Some(profile) = &request.windows_profile {
            return Ok(json!({ "files": { "unattend.xml": profile.answer_file_preview() } }));
        }
        let settings = self.state.settings.read().await.clone();
        let session = InstallationSession {
            id: "preview".into(),
            client_id: client.id.as_str().to_owned(),
            recipe: request.recipe.clone(),
            target_iqn: format!("{}:preview", settings.iscsi.target_prefix),
            config_json: json!({
                "username": request.username,
                "password_hash": request.password_hash,
                "profile": request.profile,
            })
            .to_string(),
            token: "preview".into(),
            expected_bytes: Some(0),
            ..Default::default()
        };
        let assets: &[&str] = match request.recipe.as_str() {
            "ubuntu" => &["user-data", "meta-data"],
            "rhel" | "fedora" => &["ks.cfg"],
            "debian" => &["preseed.cfg"],
            _ => anyhow::bail!(
                "preview is available only for unattended Linux recipes and Windows profiles"
            ),
        };
        let mut files = serde_json::Map::new();
        for asset in assets {
            files.insert(
                (*asset).to_owned(),
                serde_json::Value::String(self.text(&session, &client, asset).await?),
            );
        }
        Ok(json!({ "files": files }))
    }

    async fn prepare(&self, id: &str, request: CreateInstallation) -> Result<InstallationSession> {
        validate_request(&request)?;
        saved_network_cards::identities(&self.state.db_pool, &request.saved_network_cards).await?;
        ensure!(
            request.regression_clients.is_empty()
                || (request.recipe == "windows"
                    && (request.source_image_id.is_some() || request.super_client_id.is_some())
                    && !request.assign_on_ready
                    && request.regression_clients.len() <= 8
                    && request.regression_clients.iter().collect::<std::collections::HashSet<_>>().len()
                        == request.regression_clients.len()),
            "select up to eight distinct regression clients for a Windows adaptation without automatic assignment"
        );
        let _guard = self
            .state
            .client_mutations
            .lock_clients_and_resource(
                std::iter::once(id)
                    .chain(request.regression_clients.iter().map(String::as_str))
                    .chain(request.super_client_id.as_deref()),
                "verified-image-factory",
            )
            .await;
        let client = self.client(id).await?;
        self.validate_client(&client, request.super_client_id.as_deref())
            .await?;
        let super_session = if let Some(owner) = request.super_client_id.as_deref() {
            ensure!(
                self.repository.active(owner).await?.is_none(),
                "Super working disk is already reserved"
            );
            let session = self
                .state
                .application
                .super_sessions
                .get_for_client(owner)
                .await?
                .context("maintenance client has no Super session")?;
            ensure!(
                session.state == crate::persistence::SuperSessionState::Active
                    && !session.verification_only
                    && session.isolated_base().is_some(),
                "maintenance requires an active writable Super working clone"
            );
            Some(session)
        } else {
            None
        };
        let super_image = if let Some(session) = &super_session {
            let image = self
                .state
                .application
                .images
                .get(&session.prior_image_id)
                .await?;
            ensure!(
                image.os_type == crate::core::image::OsType::Windows,
                "Super maintenance requires a Windows image"
            );
            Some(image)
        } else {
            None
        };
        ensure!(
            self.repository.active(id).await?.is_none(),
            "client has an unfinished installation session; close recovery before retrying"
        );
        self.ensure_offline(&client).await?;
        // Factory preparation only uses the draft volume and its own target.
        if request.recipe == "interactive" {
            self.ensure_assigned_volume_unmounted(&client).await?;
        }
        for regression_id in &request.regression_clients {
            ensure!(regression_id != id, "select a different regression client");
            let regression = self.client(regression_id).await?;
            self.validate_client(&regression, request.super_client_id.as_deref())
                .await?;
            ensure!(
                regression.pxe_mode.as_str() == "uefi",
                "Windows regression verification requires a UEFI client"
            );
            ensure!(
                self.repository.active(regression_id).await?.is_none(),
                "regression client already has an installation session"
            );
            self.ensure_offline(&regression).await?;
        }
        let source = match (&request.source_image_id, &request.source_snapshot) {
            (Some(image), Some(snapshot)) => Some(
                self.state
                    .application
                    .images
                    .adaptation_source(image, snapshot)
                    .await?,
            ),
            _ => None,
        };
        // Before the media check, which reads the whole ISO.
        let release = match &source {
            Some(source) => {
                let release = match request.shared_driver_revision_id.as_deref() {
                    Some(revision) => serviced_snapshot_name(revision)?,
                    None => request
                        .publish_snapshot
                        .clone()
                        .context("adaptation needs a name for the new snapshot")?,
                };
                self.state
                    .application
                    .images
                    .ensure_publishable(
                        &source.id,
                        request
                            .source_snapshot
                            .as_deref()
                            .context("adaptation snapshot is missing")?,
                        &release,
                    )
                    .await?;
                Some(release)
            }
            None => None,
        };
        let media = if request.capture_windows || request.super_verify_only {
            None
        } else {
            let media_id = if request.media_id.is_empty() {
                client
                    .installer_media_id
                    .as_deref()
                    .context("select installer media")?
            } else {
                request.media_id.as_str()
            };
            Some(
                self.state
                    .installer_media_service()
                    .await
                    .verify_integrity(media_id)
                    .await?,
            )
        };
        if request.super_verify_only {
            ensure!(
                client.pxe_mode.as_str() == "uefi",
                "Windows verification requires a UEFI client"
            );
        } else if request.raw_capture_source.is_some() {
            self.prerequisites("ubuntu", &client, media.as_ref(), false)
                .await?;
            self.prerequisites("windows", &client, None, false).await?;
        } else {
            self.prerequisites(
                &request.recipe,
                &client,
                media.as_ref(),
                source.is_some() || super_session.is_some(),
            )
            .await?;
        }
        if let (Some(index), Some(media)) = (request.windows_image_index, &media) {
            let iso = media.managed_path.clone();
            let editions = tokio::task::spawn_blocking(move || windows_editions(&iso)).await??;
            ensure!(
                editions.iter().any(|edition| edition.index == index),
                "the Windows ISO has no edition number {index}"
            );
        }
        let assigned = self
            .state
            .application
            .images
            .get_optional(&client.master)
            .await?;
        let size_gb = request
            .size_gb
            .or_else(|| {
                source
                    .as_ref()
                    .or(super_image.as_ref())
                    .map(|image| image.size_gb)
            })
            .or_else(|| assigned.as_ref().map(|image| image.size_gb))
            .context("size_gb is required when the client has no assigned image")?;
        ensure!(size_gb >= 8, "draft image must be at least 8 GiB");
        // An adaptation works on a private draft named after what it adds, which
        // stays as an image only if the source can no longer take the result.
        let image_name = match (&source, &release) {
            (Some(source), Some(release)) => {
                let leaf = source.name.rsplit('/').next().unwrap_or(&source.name);
                format!("{leaf}-{release}")
            }
            _ if request.recipe == "interactive" => {
                format!("manual-{}", Uuid::new_v4().simple())
            }
            _ => request
                .image_name
                .clone()
                .unwrap_or_else(|| format!("factory-{}", Uuid::new_v4().simple())),
        };
        let shown_name = match (&source, &release) {
            (Some(source), Some(release)) => format!("{}@{release}", source.name),
            _ => image_name.clone(),
        };
        let os_type = if request.recipe == "windows" {
            "windows".to_owned()
        } else {
            assigned
                .as_ref()
                .map(|image| image.os_type.to_string())
                .filter(|_| request.recipe == "interactive")
                .unwrap_or_else(|| "linux".to_owned())
        };
        let now = Utc::now();
        let id_value = Uuid::new_v4().to_string();
        let short = id_value.replace('-', "");
        let short = &short[..12];
        let prefix = self.state.settings.read().await.iscsi.target_prefix.clone();
        let target_iqn = format!("{prefix}:install.{short}");
        let chap = if client.chap_enabled {
            Some(ChapCredentials {
                username: client
                    .chap_user
                    .clone()
                    .context("client CHAP username is missing")?,
                password: client
                    .chap_secret
                    .clone()
                    .context("client CHAP secret is missing")?,
            })
        } else {
            None
        };
        let kind = if request.recipe == "interactive" {
            "manual"
        } else {
            "factory"
        };
        ensure!(
            kind != "manual" || !request.assign_on_ready,
            "manual sessions cannot publish or assign images"
        );
        let session = InstallationSession {
            id: id_value.clone(),
            client_id: id.to_owned(),
            kind: kind.to_owned(),
            recipe: request.recipe.clone(),
            media_id: media.as_ref().map(|media| media.id.clone()),
            media_checksum: media.as_ref().map(|media| media.checksum.clone()),
            image_name: Some(shown_name),
            size_gb: Some(i64::try_from(size_gb)?),
            prior_master: Some(client.master.clone()),
            prior_snapshot: client.snapshot.clone(),
            target_iqn: target_iqn.clone(),
            source_ip: client.ip.to_string(),
            firmware: client.pxe_mode.as_str().to_owned(),
            assign_on_ready: request.assign_on_ready,
            token: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
            config_json: json!({"username":request.username,"password_hash":request.password_hash,
                "profile":request.profile.as_ref(),
                "windows_profile":request.windows_profile.as_ref(),
                "windows_image_index":request.windows_image_index,
                "capture_windows":request.capture_windows, "raw_capture_source":request.raw_capture_source, "raw_capture_sparse":request.raw_capture_sparse, "adapt_existing":source.is_some() || super_session.is_some(), "super_client_id":request.super_client_id, "super_verify_only":request.super_verify_only, "super_session_id":super_session.as_ref().map(|s| &s.id), "super_image_id":super_image.as_ref().map(|image| &image.id), "source_image_id":source.as_ref().map(|image| &image.id),
                "source_image_name":source.as_ref().map(|image| &image.name), "source_snapshot":request.source_snapshot,
                "publish_snapshot":release,
                "regression_clients":request.regression_clients,
                "saved_network_cards":request.saved_network_cards,
                "unattended":request.unattended,
                "shared_boot_nic_groups":request.shared_boot_nic_groups,
                "expected_boot_nic_instance":request.expected_boot_nic_instance,
                "shared_boot_driver_ids":request.shared_boot_driver_ids,
                "shared_driver_revision_id":request.shared_driver_revision_id})
                .to_string(),
            state: "preparing".to_owned(),
            progress: 0,
            error: None,
            assignment_state: if request.assign_on_ready {
                "pending"
            } else {
                "not_requested"
            }
            .into(),
            cleanup_state: "pending".into(),
            phase_deadline: Some((now + Duration::minutes(10)).to_rfc3339()),
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
            expires_at: (now
                + if kind == "manual" {
                    Duration::hours(24)
                } else {
                    Duration::minutes(10)
                })
            .to_rfc3339(),
            ..Default::default()
        };
        self.repository.insert(&session).await?;
        let draft_result = if let (Some(session), Some(mut image)) = (&super_session, super_image) {
            let service = self.state.super_client_service().await;
            let working_clone = session.working_clone.clone();
            let session = session.clone();
            let backend = self.state.application.image_backend.clone();
            let settings = self.state.settings.read().await.clone();
            let install_tools = request.super_client_tools;
            let operation = tokio::runtime::Handle::current();
            let frozen = tokio::task::spawn_blocking(move || {
                let tools = install_tools
                    .then(|| {
                        windows_client_tools::ClientToolsSource::locate(std::path::Path::new(
                            &settings.http.root_dir,
                        ))
                    })
                    .transpose()?;
                operation.block_on(service.detach_for_winpe(&session))?;
                if let Some(tools) = tools {
                    windows_client_tools::install(
                        backend.as_ref(),
                        &session.working_clone,
                        &tools,
                        &Self::installer_api_base(&settings),
                        windows_client_tools::ClientToolsOptions {
                            set_computer_name: false,
                            static_address_gateway: None,
                        },
                    )?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            match frozen {
                Err(error) => Err(error),
                Ok(()) => {
                    // The installation record owns a catalog reference only. Super owns the volume.
                    image.id = id_value.clone();
                    image.name = working_clone;
                    image.path = PathBuf::from(format!("/dev/zvol/{}", image.name));
                    image.status = "draft".into();
                    image.kind = crate::core::image::ImageKind::Clone;
                    image.parent_id = None;
                    image.source_snapshot = None;
                    image.checksum = None;
                    image.is_default = false;
                    let repository = crate::persistence::repositories::image::ImageRepository::new(
                        self.state.db_pool.clone(),
                    );
                    repository.insert(&image).await.map(|()| image)
                }
            }
        } else if let Some(source) = source.as_ref() {
            self.state
                .application
                .images
                .create_adaptation_draft(
                    &source.id,
                    request
                        .source_snapshot
                        .as_deref()
                        .context("adaptation snapshot is missing")?,
                    &image_name,
                )
                .await
        } else {
            self.state
                .application
                .images
                .create_draft(CreateImageRequest {
                    name: image_name,
                    os_type,
                    size_gb,
                    format: None,
                    description: Some(format!("Installation session {}", id_value)),
                })
                .await
        };
        let draft = match draft_result {
            Ok(draft) => draft,
            Err(error) => {
                self.repository
                    .fail_preparation(&id_value, &error.to_string(), super_session.is_none())
                    .await?;
                return Err(error).context("failed to create the session draft image");
            }
        };
        let requested_bytes = size_gb
            .checked_mul(1024 * 1024 * 1024)
            .and_then(|bytes| i64::try_from(bytes).ok())
            .context("draft image size is too large")?;
        self.repository
            .set_draft(&id_value, &draft.id, requested_bytes)
            .await?;
        let bytes = match self.disk_bytes(&draft.id).await {
            Ok(bytes) => bytes,
            Err(error) => {
                self.repository
                    .fail_preparation(
                        &id_value,
                        "Draft storage could not be verified; recovery retains the draft",
                        false,
                    )
                    .await?;
                return Err(error).context("failed to verify session draft storage");
            }
        };
        if let Err(error) = self
            .repository
            .set_expected_bytes(&id_value, &draft.id, i64::try_from(bytes)?)
            .await
        {
            self.repository
                .fail_preparation(
                    &id_value,
                    "Draft size metadata could not be recorded; recovery retains the draft",
                    false,
                )
                .await?;
            return Err(error).context("failed to record session draft size");
        }
        if request.super_verify_only {
            let session = self
                .repository
                .get(&id_value)
                .await?
                .context("prepared installation session disappeared")?;
            self.repository
                .transition(
                    &session,
                    "saving",
                    88,
                    "Super working disk is offline and ready to freeze for verification",
                )
                .await?;
            self.resume_saving(id_value.clone());
            return self
                .repository
                .get(&id_value)
                .await?
                .context("verification session disappeared");
        }
        let mut luns = vec![IscsiLunSpec::new(
            0,
            format!("install_{short}"),
            &draft.path,
        )];
        if let Some(media) = media.filter(|_| request.raw_capture_source.is_none()) {
            luns.push(IscsiLunSpec::readonly_file(
                1,
                format!("install_media_{short}"),
                media.managed_path,
            ));
        }
        let mut target = IscsiTargetSpec::with_luns(&target_iqn, luns)?;
        target.initiator_iqn = Some(crate::infrastructure::pxe::client_initiator_iqn(
            &client.name,
        ));
        target.chap = chap;
        let storage = self.state.application.storage.clone();
        let existing_target_iqn = target_iqn.clone();
        let target_preexisted = tokio::task::spawn_blocking(move || {
            storage.session_target_exists(&existing_target_iqn)
        })
        .await??;
        let storage = self.state.application.storage.clone();
        let owned_target = target.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || storage.create_owned_session_target(&owned_target))
                .await?
        {
            let storage = self.state.application.storage.clone();
            let target_cleanup = if target_preexisted {
                Ok(())
            } else {
                tokio::task::spawn_blocking(move || {
                    storage.remove_owned_session_target(&target_iqn)
                })
                .await?
            };
            let cleanup = super_session.is_none()
                && target_cleanup.is_ok()
                && self
                    .state
                    .application
                    .images
                    .delete_session_image(&draft.id, "draft")
                    .await
                    .is_ok();
            self.repository
                .fail_preparation(
                    &id_value,
                    "Session target creation failed; preparation rollback was attempted",
                    cleanup,
                )
                .await?;
            return Err(error).context("failed to create verified installer target");
        }
        if let Some(profile) = request.windows_profile {
            self.state
                .application
                .windows_profiles
                .remember(&id_value, profile);
        }
        let state = if kind == "manual" {
            "manual"
        } else {
            "waiting"
        };
        let session = self
            .repository
            .get(&id_value)
            .await?
            .context("prepared installation session disappeared")?;
        self.repository
            .transition(
                &session,
                state,
                if kind == "manual" { 0 } else { 5 },
                "Installer target is ready",
            )
            .await?;
        self.repository
            .get(&id_value)
            .await?
            .context("created installation session disappeared")
    }
    async fn client(&self, id: &str) -> Result<Client> {
        self.state
            .application
            .clients
            .get_by_string(id)
            .await?
            .context("client does not exist")
    }
    async fn validate_client(&self, c: &Client, super_owner: Option<&str>) -> Result<()> {
        ensure!(c.enabled, "client must be enabled");
        ensure!(
            c.chap_user.as_ref().map_or(true, |v| safe_word(v))
                && c.chap_secret.as_ref().map_or(true, |v| safe_word(v)),
            "invalid client CHAP credentials"
        );
        let pending:i64=sqlx::query_scalar("SELECT COUNT(*) FROM client_offline_resets WHERE client_id=? AND operation IS NOT NULL").bind(c.id.as_str()).fetch_one(&self.state.db_pool).await?;
        ensure!(pending == 0, "client has pending storage recovery");
        let legacy_exit: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM legacy_super_exits WHERE client_id=?")
                .bind(c.id.as_str())
                .fetch_one(&self.state.db_pool)
                .await?;
        ensure!(legacy_exit == 0, "client has pending legacy Super recovery");
        let identity_cache: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM client_identity_caches WHERE client_id=?")
                .bind(c.id.as_str())
                .fetch_one(&self.state.db_pool)
                .await?;
        ensure!(
            identity_cache == 0,
            "remove or restore the client identity cache before starting image factory"
        );
        if let Some(s) = self
            .state
            .application
            .super_sessions
            .get_for_client(c.id.as_str())
            .await?
        {
            ensure!(
                s.state == crate::persistence::SuperSessionState::Completed
                    || (super_owner == Some(c.id.as_str())
                        && s.state == crate::persistence::SuperSessionState::Active
                        && !s.verification_only),
                "client has an unfinished Super session"
            );
        }
        Ok(())
    }
    async fn ensure_offline(&self, c: &Client) -> Result<()> {
        ensure!(
            !c.is_online(),
            "client must be powered off before preparing or closing installation"
        );
        let iqn = c.target_iqn.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if let Some(iqn) = iqn.as_deref().filter(|iqn| !iqn.trim().is_empty()) {
                ensure!(
                    !crate::infrastructure::iscsi::target_has_active_sessions(iqn)?,
                    "client has active iSCSI sessions; power it off first"
                );
            }
            Ok(())
        })
        .await?
    }
    async fn ensure_assigned_volume_unmounted(&self, c: &Client) -> Result<()> {
        let storage = self.state.application.storage.clone();
        let dataset = if c
            .snapshot
            .as_deref()
            .is_some_and(|snapshot| !snapshot.trim().is_empty())
        {
            c.writeback
                .as_deref()
                .filter(|dataset| !dataset.trim().is_empty())
                .unwrap_or(&c.master)
                .to_owned()
        } else {
            c.master.clone()
        };
        if dataset.trim().is_empty() || dataset == "pending" {
            return Ok(());
        }
        tokio::task::spawn_blocking(move || storage.validate_unmounted(&dataset)).await?
    }
    /// The managed volume's virtual size is exactly what LIO exports for the LUN, so it
    /// identifies the installation disk without depending on a local device node.
    async fn disk_bytes(&self, image_id: &str) -> Result<u64> {
        let bytes = self
            .state
            .application
            .images
            .get_info(image_id)
            .await?
            .virtual_size;
        ensure!(
            bytes >= 8 * 1024 * 1024 * 1024,
            "installation disk must be at least 8 GiB"
        );
        Ok(bytes)
    }
    async fn prerequisites(
        &self,
        recipe: &str,
        c: &Client,
        media: Option<&crate::persistence::InstallerMedia>,
        adapt_existing: bool,
    ) -> Result<()> {
        use crate::persistence::InstallerMediaType;
        if recipe == "interactive" {
            return Ok(());
        }
        ensure!(
            c.pxe_mode == crate::domain::PxeMode::Uefi,
            "unattended recipes support UEFI amd64 only; use interactive mode for BIOS"
        );
        if recipe == "windows" {
            let root =
                PathBuf::from(&self.state.settings.read().await.http.root_dir).join("boot/winpe");
            winpe_assets::validate(&root).await?;
            if let Some(media) = media {
                ensure!(
                    media.media_type == InstallerMediaType::WindowsIso,
                    "Windows unattended requires cataloged Windows ISO media"
                );
                if !adapt_existing {
                    installation::member_size(&media.managed_path, "sources/install.wim").await?;
                }
            }
        } else {
            let media = media.context("installation media missing")?;
            ensure!(
                media.media_type == InstallerMediaType::LinuxIso,
                "Linux unattended requires cataloged Linux ISO media"
            );
            for asset in ["vmlinuz", "initrd"] {
                installation::member_size(
                    &media.managed_path,
                    &installation::media_member(recipe, asset)
                        .context("unsupported Linux recipe")?,
                )
                .await?;
            }
            if recipe == "debian" {
                let info = installation::member_text(&media.managed_path, ".disk/info").await?;
                ensure!(
                    info.contains("Debian GNU/Linux") && info.contains("amd64"),
                    "Debian recipe supports official amd64 installation media only"
                );
                for member in ["install.amd/vmlinuz", "install.amd/initrd.gz"] {
                    installation::member_size(&media.managed_path, member).await?;
                }
            }
            if recipe == "ubuntu" {
                let info = installation::member_text(&media.managed_path, ".disk/info").await?;
                ensure!(
                    info.contains("Ubuntu-Server 24.04") && info.contains("amd64"),
                    "Ubuntu recipe supports Ubuntu Server 24.04 amd64 live-server ISO only"
                );
            }
            if matches!(recipe, "rhel" | "fedora") {
                let info = installation::member_text(&media.managed_path, ".treeinfo").await?;
                let values = info
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.trim(), v.trim()))
                    .collect::<Vec<_>>();
                ensure!(
                    values.contains(&("arch", "x86_64")),
                    "RHEL and Fedora recipes require x86_64 installation media"
                );
                let version = values
                    .iter()
                    .find_map(|(key, value)| (*key == "version").then_some(*value));
                if recipe == "rhel" {
                    ensure!(
                        version.is_some_and(|v| v.starts_with("9.") || v == "9"),
                        "RHEL recipe supports RHEL 9 x86_64 full DVD installation media only"
                    );
                } else {
                    ensure!(
                        version
                            .and_then(|v| v.split('.').next())
                            .and_then(|v| v.parse::<u32>().ok())
                            .is_some_and(|v| v >= 40),
                        "Fedora recipe supports Fedora 40 or newer x86_64 installation media"
                    );
                }
                for member in [".treeinfo", "images/install.img", "repodata/repomd.xml"] {
                    installation::member_size(&media.managed_path, member).await?;
                }
            }
        }
        Ok(())
    }
    /// Called under the caller's existing readiness/mutation guard, after target readiness.
    /// A pending recovery denies boot; returning None means no durable session owns the client.
    pub async fn boot_for_client(&self, id: &str) -> Result<Option<String>> {
        let Some(s) = self.repository.active(id).await? else {
            return Ok(None);
        };
        if matches!(s.state.as_str(), "published" | "completed") {
            return Ok(None);
        }
        if s.state == "saving" {
            return Ok(Some("#!ipxe\necho Image save is in progress. The server will retry this boot shortly.\nsleep 10\nreboot\n".to_owned()));
        }
        if s.state == "verifying" {
            if s.verification_clients()?.0 != id {
                return Ok(Some(
                    "#!ipxe\necho Another client is scheduled for verification.\nshell\n"
                        .to_owned(),
                ));
            }
            let client = self.client(id).await?;
            let settings = self.state.settings.read().await;
            let server = settings.dhcp.next_server_ip.parse::<IpAddr>()?;
            let chap = if client.chap_enabled {
                format!(
                    "set username {}\nset password {}\n",
                    client.chap_user.as_deref().unwrap_or(""),
                    client.chap_secret.as_deref().unwrap_or("")
                )
            } else {
                String::new()
            };
            let target = s
                .verification_target_iqn
                .as_deref()
                .context("verification target is missing")?;
            return Ok(Some(format!(
                "#!ipxe\ndhcp\nset initiator-iqn {}\n{}set keep-san 1\nsanboot iscsi:{}:::0:{}\n",
                crate::infrastructure::pxe::client_initiator_iqn(&client.name),
                chap,
                server,
                target
            )));
        }
        if matches!(
            s.state.as_str(),
            "failed" | "cancelled" | "verification_failed" | "recovery_required"
        ) {
            return Ok(Some("#!ipxe\necho This installation session is stopped. An administrator must retry or close recovery.\nshell\n".to_owned()));
        }
        if s.client_id != id {
            return Ok(Some(
                "#!ipxe\necho This client is reserved for a later verification boot.\nshell\n"
                    .to_owned(),
            ));
        }
        self.validate_session(&s, None).await?;
        let c = self.client(id).await?;
        let script = self.text(&s, &c, "boot").await?;
        if s.state == "waiting" {
            self.repository
                .transition(&s, "installing", 10, "Scoped installer boot dispatched")
                .await?;
        }
        Ok(Some(script))
    }
    async fn validate_session(&self, s: &InstallationSession, ip: Option<IpAddr>) -> Result<()> {
        ensure!(
            matches!(
                s.state.as_str(),
                "waiting" | "installing" | "adapting" | "manual"
            ),
            "installation is stopped; administrator recovery is required"
        );
        ensure!(
            chrono::DateTime::parse_from_rfc3339(&s.expires_at)? > Utc::now(),
            "installation boot credential expired; close recovery before retrying"
        );
        if let Some(ip) = ip {
            ensure!(
                s.source_ip.parse::<IpAddr>()? == ip,
                "installation source address does not match assigned client"
            );
        }
        let c = self.client(&s.client_id).await?;
        self.validate_client(&c, s.super_owner()?.as_deref())
            .await?;
        ensure!(
            c.ip.to_string() == s.source_ip && c.pxe_mode.as_str() == s.firmware,
            "installation client boot identity changed; recovery required"
        );
        if let Some(media_id) = &s.media_id {
            let media = self
                .state
                .application
                .installer_media
                .get(media_id)
                .await?
                .context("installation media missing")?;
            ensure!(
                s.media_checksum.as_deref() == Some(media.checksum.as_str()),
                "installation media revision changed"
            );
        } else {
            ensure!(s.captures_windows(), "installation media missing");
        }
        ensure!(
            self.disk_bytes(
                s.draft_image_id
                    .as_deref()
                    .context("installation draft is missing")?
            )
            .await?
                == s.expected_bytes
                    .context("installation has no expected disk size")? as u64,
            "installation disk size changed"
        );
        Ok(())
    }
    /// Resolve the console against the current client and the boot session's address.
    pub async fn winpe_console(&self, id: &str) -> Result<(IpAddr, String)> {
        let session = self
            .repository
            .get(id)
            .await?
            .context("Installation session missing")?;
        ensure!(
            winpe_console_active(&session),
            "WinPE console is unavailable"
        );
        let client = self.client(&session.client_id).await?;
        let ip = session.source_ip.parse()?;
        ensure!(
            client.enabled
                && client.ip.to_string() == session.source_ip
                && client.pxe_mode.as_str() == session.firmware,
            "Installer client identity changed"
        );
        Ok((ip, installation::winpe_console_password(&session.token)))
    }

    /// Scope checks precede opening any file, rendering credentials, or accepting progress.
    pub async fn authorize(
        &self,
        id: &str,
        token: &str,
        ip: IpAddr,
    ) -> Result<InstallationSession> {
        let s = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        ensure!(
            constant_token_eq(&s.token, token),
            "invalid installation credential"
        );
        self.validate_session(&s, Some(ip)).await?;
        Ok(s)
    }
    pub async fn report(
        &self,
        id: &str,
        token: &str,
        ip: IpAddr,
        r: InstallationReport,
    ) -> Result<()> {
        let first = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        if first.state == "saving" && matches!(r.state.as_str(), "installed" | "installing")
            || first.state == "adapting" && r.state == "installing"
        {
            ensure!(
                constant_token_eq(&first.token, token) && first.source_ip.parse::<IpAddr>()? == ip,
                "invalid installation credential"
            );
            return Ok(());
        }
        let _guard = self
            .state
            .client_mutations
            .lock_client(&first.client_id)
            .await;
        let s = self.authorize(id, token, ip).await?;
        if r.state == "sparse_capture_started" {
            return self.repository.begin_sparse_capture(&s).await;
        }
        if r.state == "raw_captured" {
            if s.raw_capture_source().is_some()
                && !s.raw_capture_pending()
                && s.state == "installing"
            {
                return Ok(());
            }
            return self.repository.complete_raw_capture(&s).await;
        }
        ensure!(
            !s.raw_capture_pending() || matches!(r.state.as_str(), "installing" | "failed"),
            "complete the raw disk copy before preparing Windows"
        );
        if r.state == "installed" {
            ensure!(
                s.kind == "factory" && matches!(s.state.as_str(), "installing" | "adapting"),
                "installation is not ready to save"
            );
            self.repository
                .transition(
                    &s,
                    "saving",
                    s.progress.max(88),
                    "Installer acknowledged completed installation and adaptation",
                )
                .await?;
            self.state.application.windows_profiles.forget(id);
            let service = self.clone();
            let session_id = id.to_owned();
            tokio::spawn(async move {
                if service.save_after_installer(&session_id).await.is_err() {
                    tracing::error!(
                        session_id,
                        "failed to save installation draft for verification"
                    );
                }
            });
            return Ok(());
        }
        ensure!(
            matches!(r.state.as_str(), "installing" | "adapting" | "failed"),
            "unsupported installer report state"
        );
        // Client messages are untrusted and never logged or reflected as diagnostics outside this session.
        self.repository
            .transition(
                &s,
                &r.state,
                if r.state == "failed" {
                    r.progress.max(s.progress)
                } else {
                    r.progress
                },
                &r.message,
            )
            .await?;
        if r.state == "failed" {
            self.state.application.windows_profiles.forget(id);
        }
        Ok(())
    }

    async fn save_after_installer(&self, id: &str) -> Result<()> {
        let initial = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        let _guard = self
            .state
            .client_mutations
            .lock_client_and_resource(&initial.client_id, "verified-image-factory")
            .await;
        if initial.first_boot_state.is_some() {
            return self.finish_first_boot(id).await;
        }
        let result = self.save_after_installer_locked(id).await;
        if result.is_err() {
            self.repository.record_save_error(id, "Draft save or verification-target preparation failed; resources remain reserved").await?;
        }
        result
    }

    async fn save_after_installer_locked(&self, id: &str) -> Result<()> {
        let mut session = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        ensure!(
            session.state == "saving" && session.kind == "factory" && !session.legacy,
            "session is not an active factory save"
        );
        let deadline = session
            .phase_deadline
            .as_deref()
            .context("save deadline missing")?
            .parse::<chrono::DateTime<Utc>>()?;
        let draft_id = session
            .draft_image_id
            .as_deref()
            .context("draft image is missing")?;
        let draft = self.state.application.images.get(draft_id).await?;
        loop {
            ensure!(
                Utc::now() < deadline,
                "installer target did not disconnect before the save deadline"
            );
            let client = self.client(&session.client_id).await?;
            let target = session.target_iqn.clone();
            let active = tokio::task::spawn_blocking(move || {
                crate::infrastructure::iscsi::target_has_active_sessions(&target)
            })
            .await??;
            let storage = self.state.application.storage.clone();
            let dataset = draft.name.clone();
            let unmounted =
                tokio::task::spawn_blocking(move || storage.validate_unmounted(&dataset))
                    .await?
                    .is_ok();
            if !active && !client.is_online() && unmounted {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        let config: serde_json::Value = serde_json::from_str(&session.config_json)?;
        if config["verification_cleanup"].as_i64() == Some(1) {
            if let Some(target) = session.verification_target_iqn.clone() {
                loop {
                    let target = target.clone();
                    if !tokio::task::spawn_blocking(move || {
                        crate::infrastructure::iscsi::target_has_active_sessions(&target)
                    })
                    .await??
                    {
                        break;
                    }
                    ensure!(
                        Utc::now() < deadline,
                        "power off the verified client before continuing"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                let storage = self.state.application.storage.clone();
                tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&target))
                    .await??;
            }
            if let Some(candidate) = session.verification_image_id.as_deref() {
                self.state
                    .application
                    .images
                    .delete_session_image(candidate, "verifying")
                    .await?;
            }
            self.repository
                .finish_verification_cleanup(&session)
                .await?;
            session = self
                .repository
                .get(id)
                .await?
                .context("installation session disappeared during save")?;
        }
        if session.super_owner()?.is_some()
            || config["regression_clients"]
                .as_array()
                .is_some_and(|clients| !clients.is_empty())
        {
            // After WinPE is done, retire its writable export before freezing the candidate.
            let target = session.target_iqn.clone();
            let storage = self.state.application.storage.clone();
            tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&target))
                .await??;
        }
        let short = session.id.replace('-', "");
        let snapshot_name = if let Some(snapshot) = session.verification_snapshot.clone() {
            snapshot
        } else {
            let snapshot = format!("factory-{}-{}", &short[..12], session.attempt + 1);
            self.state
                .application
                .images
                .create_draft_snapshot(&draft.id, &snapshot)
                .await?;
            self.repository
                .record_verification_snapshot(&session, &snapshot)
                .await?;
            session = self
                .repository
                .get(id)
                .await?
                .context("installation session disappeared during save")?;
            snapshot
        };
        let candidate = if let Some(candidate_id) = session.verification_image_id.as_deref() {
            self.state.application.images.get(candidate_id).await?
        } else {
            let candidate_name = format!("verify-{}-{}", &short[..12], session.attempt);
            let candidate = self
                .state
                .application
                .images
                .create_verification_candidate(&draft.id, &snapshot_name, &candidate_name)
                .await?;
            self.repository
                .record_verification_candidate(&session, &candidate.id)
                .await?;
            session = self
                .repository
                .get(id)
                .await?
                .context("installation session disappeared during save")?;
            candidate
        };
        let client = self.client(&session.verification_clients()?.0).await?;
        if client.id.as_str() != session.client_id && session.verification_target_iqn.is_none() {
            self.ensure_offline(&client).await?;
        }
        let target_iqn = if let Some(target) = session.verification_target_iqn.clone() {
            target
        } else {
            let target = format!(
                "{}:verify.{}.{}",
                self.state.settings.read().await.iscsi.target_prefix,
                &short[..12],
                session.attempt
            );
            let storage = self.state.application.storage.clone();
            let check = target.clone();
            ensure!(
                !tokio::task::spawn_blocking(move || storage.session_target_exists(&check))
                    .await??,
                "verification target IQN is already in use"
            );
            self.repository
                .set_verification_target(&session, &target)
                .await?;
            session = self
                .repository
                .get(id)
                .await?
                .context("installation session disappeared during save")?;
            target
        };
        let chap = if client.chap_enabled {
            Some(ChapCredentials {
                username: client
                    .chap_user
                    .clone()
                    .context("client CHAP username is missing")?,
                password: client
                    .chap_secret
                    .clone()
                    .context("client CHAP secret is missing")?,
            })
        } else {
            None
        };
        let mut target = IscsiTargetSpec::with_luns(
            &target_iqn,
            vec![IscsiLunSpec::new(
                0,
                format!("verify_{}_{}", &short[..12], session.attempt),
                &candidate.path,
            )],
        )?;
        target.initiator_iqn = Some(crate::infrastructure::pxe::client_initiator_iqn(
            &client.name,
        ));
        target.chap = chap;
        let storage = self.state.application.storage.clone();
        let target_iqn_check = target_iqn.clone();
        let target_exists =
            tokio::task::spawn_blocking(move || storage.session_target_exists(&target_iqn_check))
                .await??;
        if !target_exists {
            let storage = self.state.application.storage.clone();
            tokio::task::spawn_blocking(move || storage.create_owned_session_target(&target))
                .await??;
        } else {
            let storage = self.state.application.storage.clone();
            tokio::task::spawn_blocking(move || storage.verify_owned_session_target(&target))
                .await??;
        }
        session = self
            .repository
            .get(id)
            .await?
            .context("installation session disappeared during save")?;
        self.repository
            .transition(
                &session,
                "verifying",
                90,
                &format!(
                    "Normal boot verification target is ready for {}",
                    client.name
                ),
            )
            .await
    }
    /// Drop this client's finished session history. A session the installer
    /// still owns stays: deleting it would discard the recovery record that
    /// releases its storage reservation.
    pub async fn clear_history(&self, client_id: &str) -> Result<u64> {
        self.repository.clear_history(client_id).await
    }
    pub async fn cancel(&self, id: &str) -> Result<()> {
        let s = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        let _guard = self.state.client_mutations.lock_client(&s.client_id).await;
        let s = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        if s.state == "verifying" {
            // Same end state as an expired verification, so the draft can still
            // be verified again and cleanup still requires the client offline.
            return self
                .repository
                .transition(
                    &s,
                    "verification_failed",
                    s.progress,
                    "Administrator stopped the boot verification",
                )
                .await;
        }
        self.repository.transition(&s,"cancelled",s.progress,"Boot credentials revoked; power off client before closing recovery. A running installer cannot be remotely stopped.").await?;
        self.state.application.windows_profiles.forget(id);
        Ok(())
    }
    pub async fn retry(&self, id: &str) -> Result<()> {
        let s = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        let _guard = self
            .state
            .client_mutations
            .lock_client_and_resource(&s.client_id, "verified-image-factory")
            .await;
        let s = self
            .repository
            .get(id)
            .await?
            .context("installation session does not exist")?;
        let client = self.client(&s.verification_clients()?.0).await?;
        self.ensure_offline(&client).await?;
        if s.legacy || s.kind != "factory" {
            self.ensure_assigned_volume_unmounted(&client).await?;
        }
        if s.first_boot_state.is_some() {
            // Continues where it stopped, with its own deadline.
        } else if s.state == "saving" {
            self.repository.refresh_save_deadline(id).await?;
        } else {
            ensure!(
                s.state == "verification_failed",
                "only save or verification failures can be retried"
            );
            if let Some(target) = s.verification_target_iqn.as_deref() {
                let target = target.to_owned();
                let storage = self.state.application.storage.clone();
                tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&target))
                    .await??;
            }
            if let Some(candidate) = s.verification_image_id.as_deref() {
                self.state
                    .application
                    .images
                    .delete_session_image(candidate, "verifying")
                    .await?;
            }
            self.repository.retry_verification(&s).await?;
        }
        self.resume_saving(id.to_owned());
        Ok(())
    }
    pub async fn close_recovery(&self, id: &str) -> Result<()> {
        let service = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let s = service.repository.get(&id).await?.context("installation session does not exist")?;
            if s.state == "published" && s.closed_at.is_none() {
                service.resume_published_cleanup(id);
                return Ok(());
            }
            let owner = s.super_owner()?;
            let _guard = service.state.client_mutations.lock_clients_and_resource(std::iter::once(s.client_id.as_str()).chain(owner.as_deref()), "verified-image-factory").await;
            let s = service.repository.get(&id).await?.context("installation session does not exist")?;
            ensure!(matches!(s.state.as_str(), "manual" | "failed" | "cancelled" | "verification_failed" | "recovery_required"), "installation must be stopped before cleanup");
            let c = service.client(&s.client_id).await?;
            service.ensure_offline(&c).await?;
            if s.legacy || s.kind != "factory" {
                service.ensure_assigned_volume_unmounted(&c).await?;
            }
            if s.legacy {
                return service.repository.transition(&s, "completed", 100, "Legacy session archived after offline recovery; no storage cleanup was performed").await;
            }
            if let Some(target) = s.verification_target_iqn.as_deref() {
                let target = target.to_owned();
                let storage = service.state.application.storage.clone();
                if let Err(error) = tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&target)).await? {
                    service.record_cleanup_failure(&s.id, "Verification target cleanup failed; resources remain reserved").await;
                    return Err(error).context("verification target cleanup failed");
                }
            }
            let target = s.target_iqn.clone();
            let storage = service.state.application.storage.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || storage.remove_owned_session_target(&target)).await? {
                service.record_cleanup_failure(&s.id, "Session target cleanup failed; resources remain reserved").await;
                return Err(error).context("session target cleanup failed");
            }
            if let Some(candidate) = s.verification_image_id.as_deref() {
                if let Err(error) = service.state.application.images.delete_session_image(candidate, "verifying").await {
                    service.record_cleanup_failure(&s.id, "Verification image cleanup failed; resources remain reserved").await;
                    return Err(error).context("verification image cleanup failed");
                }
            }
            if let (Some(draft), Some(snapshot)) = (s.draft_image_id.as_deref(), s.verification_snapshot.as_deref()) {
                if let Err(error) = service.state.application.images.delete_session_snapshot(draft, snapshot).await {
                    service.record_cleanup_failure(&s.id, "Draft snapshot cleanup failed; resources remain reserved").await;
                    return Err(error).context("draft snapshot cleanup failed");
                }
            }
            if let Some(owner) = s.super_owner()? {
                let super_service = service.state.super_client_service().await;
                let config: serde_json::Value = serde_json::from_str(&s.config_json)?;
                let super_id = config["super_session_id"].as_str().context("Super session identity is missing")?.to_owned();
                let runtime = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || runtime.block_on(super_service.resume_after_winpe(&owner, &super_id))).await??;
                service.repository.remove_super_draft_reference(&s).await?;
            } else if let Some(draft) = s.draft_image_id.as_deref() {
                let image = service.state.application.images.get(draft).await?;
                if image.status == "draft" {
                    if let Err(error) = service.state.application.images.delete_session_image(draft, "draft").await {
                        service.record_cleanup_failure(&s.id, "Draft cleanup failed; resources remain reserved").await;
                        return Err(error).context("draft image cleanup failed");
                    }
                }
            }
            service.remove_adaptation_bundle(&s.id).await;
            if let Some(revision_id) = shared_driver_revision_id(&s.config_json)? {
                crate::application::windows_servicing::abandon_managed_revision(
                    &service.state.db_pool,
                    &revision_id,
                )
                .await?;
            }
            service.repository.transition(&s,"completed",100,"Administrator verified client offline and closed session; disk and assignment retained").await
        }).await?
    }
    async fn text(&self, s: &InstallationSession, c: &Client, asset: &str) -> Result<String> {
        let settings = self.state.settings.read().await.clone();
        let server = settings
            .dhcp
            .next_server_ip
            .parse::<IpAddr>()
            .context("boot server address must be an IP address")?
            .to_string();
        let base = settings.http.boot_base_url();
        let api = Self::installer_api_base(&settings);
        let config: serde_json::Value = serde_json::from_str(&s.config_json)?;
        let profile = config
            .get("profile")
            .filter(|value| !value.is_null())
            .cloned()
            .map(serde_json::from_value::<InstallerProfile>)
            .transpose()
            .context("installation profile is invalid")?
            .unwrap_or_default();
        let context = RenderContext {
            session: s,
            client: c,
            base: &base,
            api: &api,
            server: &server,
            username: config["username"].as_str().unwrap_or(""),
            password_hash: config["password_hash"].as_str().unwrap_or(""),
            profile: Some(&profile),
        };
        Ok(match asset {
            "boot" => {
                // Existing deployments may still carry the WIM under its old
                // name; serve whichever file is present instead of failing the
                // boot after an upgrade.
                let winpe = PathBuf::from(&settings.http.root_dir).join("boot/winpe");
                let boot_wim = winpe_assets::boot_wim_name(&winpe)
                    .await
                    .unwrap_or("boot.wim");
                // A missing or unreadable UltraVNC release only drops the
                // optional console; the installer boots either way.
                let root = PathBuf::from(&settings.http.root_dir);
                let console = tokio::task::spawn_blocking(move || {
                    crate::infrastructure::pxe::ultravnc::installed(&root)
                })
                .await?
                .unwrap_or_else(|error| {
                    tracing::warn!(error = %format!("{error:#}"), "UltraVNC release is unreadable; booting WinPE without a console");
                    None
                });
                context.boot_with_wim(boot_wim, console.as_ref())
            }
            "raw-capture.sh" if s.raw_capture_pending() => context.raw_capture_script(),
            "disk-gate.sh" if s.raw_capture_pending() => context.linux_gate(),
            "user-data" if s.raw_capture_pending() => context.raw_capture_cloud_config(),
            "meta-data" if s.raw_capture_pending() => {
                format!("instance-id: raw-capture-{}\n", s.id)
            }
            "startnet.cmd" if s.recipe == "windows" && !s.raw_capture_pending() => {
                context.windows_startnet()
            }
            "install.ps1" if s.recipe == "windows" && !s.raw_capture_pending() => {
                context.windows_script()
            }
            // The only response that carries the account password.
            "unattend.xml" if s.recipe == "windows" && s.has_windows_profile() => self
                .state
                .application
                .windows_profiles
                .answer_file(&s.id)
                .context("the Windows profile is no longer available")?,
            "linux-finalize.sh"
                if matches!(s.recipe.as_str(), "ubuntu" | "rhel" | "fedora" | "debian") =>
            {
                context.linux_finalize()
            }
            "disk-gate.sh"
                if matches!(s.recipe.as_str(), "ubuntu" | "rhel" | "fedora" | "debian") =>
            {
                context.linux_gate()
            }
            "user-data" if s.recipe == "ubuntu" => context.ubuntu(),
            "meta-data" if s.recipe == "ubuntu" => {
                format!("instance-id: {}\nlocal-hostname: diskless-client\n", s.id)
            }
            "ks.cfg" if matches!(s.recipe.as_str(), "rhel" | "fedora") => context.kickstart(),
            "preseed.cfg" if s.recipe == "debian" => context.preseed(),
            _ => anyhow::bail!("unsupported installation payload"),
        })
    }
    /// Bounded WinPE adaptation manifest: the server selects cataloged driver
    /// packages for the observed boot NIC and returns only the session-scoped
    /// bundle, boot-arm, and reporter configuration.
    pub async fn adaptation_manifest(
        &self,
        id: &str,
        token: &str,
        ip: IpAddr,
        request: AdaptationInventory,
    ) -> Result<serde_json::Value> {
        let session = self.authorize(id, token, ip).await?;
        ensure!(
            session.kind == "factory"
                && session.recipe == "windows"
                && !session.raw_capture_pending(),
            "adaptation manifest is only available for Windows factory sessions"
        );
        ensure!(
            matches!(session.state.as_str(), "installing" | "adapting"),
            "installation is not ready for adaptation"
        );
        let reported_mac = request
            .boot_nic_mac
            .as_deref()
            .context("WinPE did not report the iSCSI Boot NIC MAC")?;
        let reported_mac = crate::domain::MacAddress::parse(reported_mac)
            .map_err(|error| anyhow::anyhow!("invalid iSCSI Boot NIC MAC: {error}"))?;
        let client = self
            .state
            .application
            .clients
            .get_by_string(&session.client_id)
            .await?
            .context("adaptation client no longer exists")?;
        ensure!(
            client.mac == reported_mac,
            "WinPE iSCSI Boot NIC MAC does not match the client bound to this adaptation"
        );
        ensure!(
            request.boot_nic_ids.len() <= 64,
            "too many boot NIC hardware IDs"
        );
        ensure!(
            request
                .boot_nic_mac
                .as_deref()
                .map_or(true, |mac| mac.len() <= 32
                    && !mac.chars().any(char::is_control)),
            "invalid boot NIC MAC address"
        );
        let boot_nic_ids =
            crate::infrastructure::pxe::normalize_hardware_ids(&request.boot_nic_ids)
                .map_err(anyhow::Error::msg)?;
        ensure!(
            !boot_nic_ids.is_empty(),
            "WinPE did not report hardware IDs for its iSCSI Boot NIC"
        );
        let ResolvedAdaptationBootScope {
            boot_nic_groups,
            shared_driver_ids,
            boot_nic_instances,
        } = adaptation_boot_scope(
            &session.config_json,
            &boot_nic_ids,
            request.boot_nic_instance_id.as_deref(),
        )?;
        let own_instance = request.boot_nic_instance_id.unwrap_or_default();
        let mut saved_cards =
            saved_network_cards::identities(&self.state.db_pool, &session.saved_network_cards()?)
                .await?;
        // The adapter WinPE runs on is prepared from its live state.
        saved_cards.retain(|card| !card.nic.instance_id.eq_ignore_ascii_case(&own_instance));
        let preserve_boot_nic_identities =
            session.super_owner()?.is_some() || session.verification_clients()?.1.is_some();
        let root = self.state.settings.read().await.http.root_dir.clone();
        let bundle_root = self.driver_bundle_root();
        let session_id = session.id.clone();
        let (packages, bundle, boot_arm, cards) = tokio::task::spawn_blocking(move || {
            let plugin = crate::infrastructure::pxe::NetworkDriverInjectionPlugin::new(root)
                .with_bundle_directory(bundle_root);
            let catalog = plugin.list()?;
            let package_ids = if let Some(package_ids) = shared_driver_ids {
                for group in &boot_nic_groups {
                    let required = crate::infrastructure::pxe::select_managed_image_driver_ids(
                        &catalog,
                        group,
                        &["amd64".to_owned()],
                        &[],
                    )
                    .map_err(anyhow::Error::msg)?;
                    ensure!(
                        required.iter().all(|id| package_ids.contains(id)),
                        "the prepared driver set no longer covers every Boot NIC"
                    );
                }
                for id in &package_ids {
                    ensure!(
                        catalog.iter().any(|package| &package.id == id),
                        "prepared driver package {id} is no longer available"
                    );
                }
                package_ids
            } else {
                let target = crate::infrastructure::pxe::ImageDriverTarget {
                    architecture: Some("amd64".to_owned()),
                    boot_nic_ids: boot_nic_groups.last().cloned().unwrap_or_default(),
                    ..Default::default()
                };
                crate::infrastructure::pxe::select_compatible_for_image(&catalog, &target)
                    .into_iter()
                    .map(|selected| selected.driver_id)
                    .collect::<Vec<_>>()
            };
            let mut boot_arm = crate::infrastructure::pxe::boot_arm_config_for_client(
                &catalog,
                &package_ids,
                &boot_nic_groups,
                &boot_nic_instances,
                crate::infrastructure::pxe::BootNicIdentitySource::LiveWinPe,
            )?;
            // Windows cannot read back paged-out memory while the network disk
            // is not reachable, and stops with a blue screen.
            boot_arm.clear_paging_files = true;
            let bundle = if package_ids.is_empty() {
                None
            } else {
                Some(plugin.build_session_bundle(&session_id, &package_ids)?)
            };
            let cards = saved_cards
                .into_iter()
                .map(|card| saved_card_manifest(&plugin, &catalog, &session_id, card))
                .collect::<Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>((package_ids, bundle, boot_arm, cards))
        })
        .await??;
        if packages.is_empty() {
            self.repository
                .record_event(
                    &session,
                    "No cataloged boot NIC driver matched; adaptation continues with in-box drivers",
                    "server",
                )
                .await?;
        }
        let settings = self.state.settings.read().await.clone();
        let base = Self::installer_api_base(&settings);
        let cards = cards
            .into_iter()
            .map(|(card, mut entry)| {
                if entry["driver_bundle_sha256"].is_string() {
                    entry["driver_bundle_url"] = json!(format!(
                        "{base}/api/installer/{id}/{token}/adaptation/cards/{card}/drivers.zip"
                    ));
                }
                entry
            })
            .collect::<Vec<_>>();
        let servicer_root = settings.http.root_dir.clone();
        let (servicer, gui) = tokio::task::spawn_blocking(move || {
            let root = std::path::Path::new(&servicer_root);
            (
                servicer_metadata(root, windows_client_tools::SERVICER),
                servicer_metadata(root, windows_client_tools::SERVICER_GUI),
            )
        })
        .await
        .context("Windows servicer metadata task failed")?;
        Ok(json!({
            "driver_bundle_url": bundle.as_ref().map(|_| format!("{base}/api/installer/{id}/{token}/adaptation/drivers.zip")),
            "driver_bundle_sha256": bundle.as_ref().map(|bundle| bundle.sha256.clone()),
            "driver_bundle_bytes": bundle.as_ref().map(|bundle| bundle.bytes),
            "driver_packages": packages,
            "servicer_url": servicer.as_ref().map(|_| format!("{base}/api/installer/{id}/{token}/servicer.exe")),
            "servicer_sha256": servicer.as_ref().map(|(_, sha256)| sha256.clone()),
            "servicer_bytes": servicer.as_ref().map(|(bytes, _)| *bytes),
            "servicer_gui_url": gui.as_ref().map(|_| format!("{base}/api/installer/{id}/{token}/servicer-gui.exe")),
            "servicer_gui_sha256": gui.as_ref().map(|(_, sha256)| sha256.clone()),
            "boot_arm": boot_arm,
            "preserve_boot_nic_identities": preserve_boot_nic_identities,
            "saved_cards": cards,
            "reporter": {
                "server_url": base,
                "export_package": false,
                "installation_verification": true
            }
        }))
    }

    /// Serve the exact bundle the manifest advertised for this session, or for
    /// one of its saved network cards.
    pub async fn adaptation_bundle(
        &self,
        id: &str,
        token: &str,
        ip: IpAddr,
        card: Option<i64>,
    ) -> Result<axum::body::Body> {
        let session = self.authorize(id, token, ip).await?;
        ensure!(
            session.kind == "factory" && session.recipe == "windows",
            "adaptation bundle is only available for Windows factory sessions"
        );
        ensure!(
            matches!(session.state.as_str(), "installing" | "adapting"),
            "installation is not ready for adaptation"
        );
        let root = self.state.settings.read().await.http.root_dir.clone();
        let bundle_root = self.driver_bundle_root();
        let bundle_id = match card {
            Some(card) => card_bundle_id(&session.id, card),
            None => session.id.clone(),
        };
        let bundle = tokio::task::spawn_blocking(move || {
            crate::infrastructure::pxe::NetworkDriverInjectionPlugin::new(root)
                .with_bundle_directory(bundle_root)
                .existing_session_bundle(&bundle_id)
        })
        .await??
        .context("no driver bundle was selected for this installation")?;
        let file = tokio::fs::File::open(bundle.path).await?;
        let stream = futures::stream::try_unfold(file, |mut file| async move {
            use tokio::io::AsyncReadExt;
            let mut bytes = vec![0u8; 64 * 1024];
            let read = file.read(&mut bytes).await?;
            if read == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            bytes.truncate(read);
            Ok(Some((bytes, file)))
        });
        Ok(axum::body::Body::from_stream(stream))
    }
    /// Serve the exact servicer the manifest advertised. A WinPE image with an
    /// older baked helper must not silently service a clone with stale code.
    pub async fn servicer_binary(
        &self,
        id: &str,
        token: &str,
        ip: IpAddr,
        name: &'static str,
    ) -> Result<axum::body::Body> {
        let session = self.authorize(id, token, ip).await?;
        ensure!(
            session.kind == "factory" && session.recipe == "windows",
            "Windows servicer is only available for Windows factory sessions"
        );
        ensure!(
            matches!(session.state.as_str(), "installing" | "adapting"),
            "installation is not ready for the Windows servicer"
        );
        let root = self.state.settings.read().await.http.root_dir.clone();
        let path = std::path::Path::new(&root)
            .join("tools/windows-servicer")
            .join(name);
        let file = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("Windows servicer is not available at {}", path.display()))?;
        let stream = futures::stream::try_unfold(file, |mut file| async move {
            use tokio::io::AsyncReadExt;
            let mut bytes = vec![0u8; 64 * 1024];
            let read = file.read(&mut bytes).await?;
            if read == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            bytes.truncate(read);
            Ok(Some((bytes, file)))
        });
        Ok(axum::body::Body::from_stream(stream))
    }
    /// Installer payload and, when it is known up front, its exact size, so the
    /// client can tell a complete download from an interrupted one.
    pub async fn payload(
        &self,
        id: &str,
        token: &str,
        ip: IpAddr,
        asset: &str,
    ) -> Result<(axum::body::Body, Option<u64>)> {
        let s = self.authorize(id, token, ip).await?;
        let c = self.client(&s.client_id).await?;
        if asset == "media.iso" && (s.recipe == "ubuntu" || s.raw_capture_pending()) {
            let media = self
                .state
                .application
                .installer_media
                .get(
                    s.media_id
                        .as_deref()
                        .context("installation media missing")?,
                )
                .await?
                .context("installation media missing")?;
            let file = tokio::fs::File::open(media.managed_path).await?;
            let size = file.metadata().await?.len();
            let stream = futures::stream::try_unfold(file, |mut file| async move {
                use tokio::io::AsyncReadExt;
                let mut bytes = vec![0u8; 64 * 1024];
                let n = file.read(&mut bytes).await?;
                if n == 0 {
                    return Ok::<_, std::io::Error>(None);
                }
                bytes.truncate(n);
                Ok(Some((bytes, file)))
            });
            return Ok((axum::body::Body::from_stream(stream), Some(size)));
        }
        let media_recipe = if s.raw_capture_pending() {
            "ubuntu"
        } else {
            &s.recipe
        };
        if let Some(member) = installation::media_member(media_recipe, asset)
            .filter(|_| s.raw_capture_source().is_none() || s.raw_capture_pending())
        {
            let media = self
                .state
                .application
                .installer_media
                .get(
                    s.media_id
                        .as_deref()
                        .context("installation media missing")?,
                )
                .await?
                .context("installation media missing")?;
            let (body, size) = installation::member_body(&media.managed_path, &member).await?;
            return Ok((body, Some(size)));
        }
        Ok((
            axum::body::Body::from(self.text(&s, &c, asset).await?),
            None,
        ))
    }
}
pub(crate) fn winpe_console_active(session: &InstallationSession) -> bool {
    session.recipe == "windows"
        && !session.raw_capture_pending()
        && !session.legacy
        && session.closed_at.is_none()
        && matches!(session.state.as_str(), "installing" | "adapting")
        && chrono::DateTime::parse_from_rfc3339(&session.expires_at)
            .is_ok_and(|deadline| deadline > Utc::now())
}

#[cfg(test)]
#[test]
fn winpe_console_is_only_available_during_a_current_windows_install() {
    let mut session = InstallationSession {
        recipe: "windows".into(),
        state: "installing".into(),
        expires_at: (Utc::now() + Duration::hours(1)).to_rfc3339(),
        ..InstallationSession::default()
    };
    assert!(winpe_console_active(&session));
    session.state = "adapting".into();
    assert!(winpe_console_active(&session));
    session.state = "cancelled".into();
    assert!(!winpe_console_active(&session));
    session.state = "installing".into();
    session.recipe = "ubuntu".into();
    assert!(!winpe_console_active(&session));
    session.recipe = "windows".into();
    session.expires_at = (Utc::now() - Duration::hours(1)).to_rfc3339();
    assert!(!winpe_console_active(&session));
}

fn safe_word(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 240
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".:_-".contains(&c))
}
fn constant_token_eq(a: &str, b: &str) -> bool {
    if a.len() != 64 || b.len() != 64 {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |diff, (x, y)| diff | (x ^ y))
        == 0
}
fn validate_request(r: &CreateInstallation) -> Result<()> {
    ensure!(
        !r.raw_capture_sparse || r.raw_capture_source.is_some(),
        "sparse NTFS copying requires whole-disk capture"
    );
    if let Some(source) = r.raw_capture_source.as_deref() {
        ensure!(
            r.recipe == "windows" && !r.capture_windows && !r.media_id.is_empty()
                && r.source_image_id.is_none() && r.source_snapshot.is_none()
                && r.username.is_none() && r.password_hash.is_none() && r.size_gb.is_some(),
            "raw capture requires Ubuntu live media, an explicit draft size, and no other intake method"
        );
        ensure!(
            (1..=200).contains(&source.len())
                && !source.starts_with('.')
                && !source.contains("-part")
                && source.bytes().all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'_' | b'-' | b'.' | b':')),
            "raw capture requires the whole-disk name from /dev/disk/by-id"
        );
    }
    ensure!(
        r.windows_image_index.is_none()
            || (r.recipe == "windows"
                && !r.capture_windows
                && r.raw_capture_source.is_none()
                && r.source_image_id.is_none()
                && r.super_client_id.is_none()),
        "a Windows edition can be chosen only for a new Windows installation"
    );
    if let Some(profile) = &r.windows_profile {
        ensure!(
            r.recipe == "windows"
                && !r.capture_windows
                && r.raw_capture_source.is_none()
                && r.source_image_id.is_none()
                && r.source_snapshot.is_none()
                && r.super_client_id.is_none(),
            "a Windows profile can be used only for a new Windows installation"
        );
        profile.validate()?;
    }
    if r.capture_windows {
        ensure!(
            r.recipe == "windows" && r.media_id.is_empty()
                && r.source_image_id.is_none() && r.source_snapshot.is_none()
                && r.username.is_none() && r.password_hash.is_none(),
            "capture requires a Windows session without installer media, an adaptation source, or unattended credentials"
        );
        ensure!(
            r.size_gb.is_some(),
            "capture requires an explicit draft size"
        );
    }
    match (&r.source_image_id, &r.source_snapshot) {
        (None, None) => {}
        (Some(image), Some(snapshot)) => {
            ensure!(
                !image.trim().is_empty() && !snapshot.trim().is_empty(),
                "adaptation source and snapshot must be nonempty"
            );
            ensure!(
                r.recipe == "windows",
                "adaptation supports only the windows recipe"
            );
            ensure!(
                r.size_gb.is_none(),
                "adaptation does not accept a size override"
            );
            ensure!(
                r.image_name.is_none(),
                "adaptation adds a snapshot to its source image and takes no image name"
            );
            // A driver revision names its own snapshot.
            if r.shared_driver_revision_id.is_none() {
                ensure!(
                    r.publish_snapshot.as_deref().is_some_and(|name| {
                        crate::validation::validate_snapshot_name(name).is_ok()
                    }),
                    "adaptation requires a valid name for the new snapshot"
                );
            }
        }
        _ => anyhow::bail!("adaptation requires both source_image_id and source_snapshot"),
    }
    ensure!(
        !r.super_client_tools || r.super_client_id.is_some(),
        "Super client tools require a Super working disk"
    );
    ensure!(
        !r.super_verify_only || (r.super_client_id.is_some() && !r.super_client_tools && r.media_id.is_empty()),
        "Direct verification requires an existing Super working disk without installer media or tool changes"
    );
    if let Some(owner) = &r.super_client_id {
        ensure!(
            !owner.is_empty()
                && r.recipe == "windows"
                && r.source_image_id.is_none()
                && r.size_gb.is_none()
                && r.image_name.is_none()
                && !r.assign_on_ready
                && !r.capture_windows
                && r.raw_capture_source.is_none(),
            "Super maintenance requires a Windows adaptation on the existing working disk"
        );
    }
    ensure!(
        r.publish_snapshot.is_none() || r.source_image_id.is_some(),
        "only an adaptation adds a snapshot to an existing image"
    );
    ensure!(
        r.saved_network_cards.is_empty()
            || (r.recipe == "windows"
                && !r.super_verify_only
                && r.saved_network_cards.len() <= saved_network_cards::MAX_CARDS
                && r.saved_network_cards
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == r.saved_network_cards.len()),
        "choose up to {} different saved network cards, for a Windows installation or adaptation",
        saved_network_cards::MAX_CARDS
    );
    ensure!(
        r.confirm_erase,
        "explicit disk erase confirmation is required"
    );
    if let Some(size_gb) = r.size_gb {
        ensure!(size_gb >= 8, "draft image must be at least 8 GiB");
    }
    if let Some(name) = r.image_name.as_deref() {
        crate::validation::validate_zfs_name(name)?;
    }
    if r.recipe == "interactive" {
        ensure!(
            !r.assign_on_ready,
            "manual sessions cannot publish or assign images"
        );
        ensure!(
            r.username.is_none() && r.password_hash.is_none(),
            "manual sessions do not accept unattended credentials"
        );
        ensure!(
            r.profile.is_none(),
            "manual sessions do not accept installer profiles"
        );
        ensure!(
            r.image_name.is_none(),
            "manual sessions do not accept a published image name"
        );
        return Ok(());
    }
    ensure!(
        matches!(
            r.recipe.as_str(),
            "interactive" | "windows" | "ubuntu" | "rhel" | "fedora" | "debian"
        ),
        "unsupported installation recipe"
    );
    match (&r.profile, r.recipe.as_str()) {
        (Some(profile), "ubuntu" | "rhel" | "fedora" | "debian") => profile.validate()?,
        (Some(_), _) => {
            anyhow::bail!("installer profiles are supported only for unattended Linux recipes")
        }
        (None, _) => {}
    }
    ensure!(
        r.source_image_id.is_some()
            || r.super_client_id.is_some()
            || r.image_name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty()),
        "factory recipe requires an image name"
    );
    if matches!(r.recipe.as_str(), "ubuntu" | "rhel" | "fedora" | "debian") {
        let user = r
            .username
            .as_deref()
            .context("Linux recipe requires username")?;
        ensure!(
            !user.is_empty()
                && user.len() <= 32
                && user.bytes().enumerate().all(|(i, v)| v.is_ascii_lowercase()
                    || v == b'_'
                    || (i > 0 && (v.is_ascii_digit() || v == b'-'))),
            "invalid Linux username"
        );
        let hash = r
            .password_hash
            .as_deref()
            .context("Linux recipe requires a SHA-512 crypt password hash")?;
        ensure!(
            hash.starts_with("$6$")
                && hash.len() >= 90
                && hash.len() <= 200
                && hash
                    .bytes()
                    .all(|v| v.is_ascii_alphanumeric() || b"$./".contains(&v)),
            "password_hash must be a SHA-512 crypt hash, never a plaintext password"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::image_service::publication_tests::FakeZfs, infrastructure::image::ImageBackend,
    };

    #[test]
    fn revision_requires_the_inventory_pci_location_even_for_identical_nics() {
        let ids = vec![r"PCI\VEN_8086&DEV_15F3".to_owned()];
        let instance = r"PCI\VEN_8086&DEV_15F3\4&1234&0&10";
        let config = json!({"expected_boot_nic_instance":instance}).to_string();
        assert!(adaptation_boot_scope(&config, &ids, None).is_err());
        assert!(
            adaptation_boot_scope(&config, &ids, Some(r"PCI\VEN_8086&DEV_15F3\4&1234&0&11"))
                .is_err()
        );
        assert!(adaptation_boot_scope(&config, &ids, Some(&instance.to_lowercase())).is_ok());
        assert!(adaptation_boot_scope("{}", &ids, None).is_ok());
    }

    #[test]
    fn nexboot_adaptation_keeps_the_shared_nic_and_driver_scope() {
        let current = vec!["PCI\\VEN_1234&DEV_0001".to_string()];
        let config = serde_json::json!({
            "shared_boot_nic_groups": [
                ["PCI\\VEN_1234&DEV_0001"],
                ["PCI\\VEN_5678&DEV_0002"]
            ],
            "shared_boot_driver_ids": ["driver-a", "driver-b"]
        });
        let scope = adaptation_boot_scope(&config.to_string(), &current, None).unwrap();
        assert_eq!(scope.boot_nic_groups.len(), 3);
        assert_eq!(scope.boot_nic_groups[1], ["PCI\\VEN_5678&DEV_0002"]);
        assert_eq!(scope.boot_nic_groups[2], current);
        assert_eq!(scope.shared_driver_ids.unwrap(), ["driver-a", "driver-b"]);

        assert!(adaptation_boot_scope(
            r#"{"shared_boot_nic_groups":[["PCI\\VEN_1234&DEV_0001"]]}"#,
            &current,
            None
        )
        .is_err());
    }

    async fn test_state() -> AppState {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::raw_sql(
            "INSERT INTO clients (id,name,mac,ip,master,enabled,created_at,updated_at)\n             VALUES ('client-a','Client A','02:00:00:00:00:01','192.0.2.10','pool/master',1,'now','now');\n             INSERT INTO images (id,name,os_type,size_gb,path,created_at,updated_at)\n             VALUES ('image-a','pool/master','windows',20,'/dev/zvol/pool/master','now','now');\n             INSERT INTO installer_media (id,display_name,media_type,managed_path,byte_size,checksum,validation_state,is_default,created_at,updated_at)\n             VALUES ('media-a','Media','windows_iso','/managed/media.iso',2048,'sha','valid',0,'now','now');",
        )
        .execute(&pool)
        .await
        .unwrap();
        AppState::for_tests(pool)
    }

    async fn session_row(state: &AppState, session_state: &str, expires_at: &str) {
        sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,media_checksum,draft_image_id,size_gb,expected_bytes,prior_master,target_iqn,source_ip,firmware,token,config_json,state,progress,phase_deadline,created_at,updated_at) VALUES ('session-a','client-a','factory','windows','media-a','sha','image-a',20,1073741824,'pool/master','iqn.test:install','192.0.2.10','uefi','token','{}',?,0,?,'now','now')")
            .bind(session_state)
            .bind(expires_at)
            .execute(&state.db_pool)
            .await
            .unwrap();
    }

    #[test]
    fn an_edition_is_accepted_only_for_a_new_windows_installation() {
        let clean = json!({"recipe":"windows", "media_id":"windows-iso", "image_name":"image",
            "size_gb":64, "windows_image_index":6, "confirm_erase":true});
        validate_request(&serde_json::from_value(clean.clone()).unwrap()).unwrap();
        for changes in [
            json!({"recipe":"interactive", "image_name":null}),
            json!({"capture_windows":true, "media_id":""}),
            json!({"raw_capture_source":"nvme-eui.0025380000000000"}),
            json!({"source_image_id":"image", "source_snapshot":"gold",
                "publish_snapshot":"next", "image_name":null, "size_gb":null}),
            json!({"super_client_id":"owner", "image_name":null, "size_gb":null}),
        ] {
            let mut invalid = clean.clone();
            for (key, value) in changes.as_object().unwrap() {
                invalid[key] = value.clone();
            }
            let error = validate_request(&serde_json::from_value(invalid).unwrap()).unwrap_err();
            assert!(error.to_string().contains("edition"), "{changes}: {error}");
        }
    }

    #[test]
    fn direct_super_verification_accepts_no_media_or_release_name() {
        let clean = json!({"recipe":"windows", "super_client_id":"owner",
            "super_verify_only":true, "confirm_erase":true});
        let request = serde_json::from_value(clean.clone()).unwrap();
        validate_request(&request).unwrap();
        for (key, value) in [
            ("super_client_id", serde_json::Value::Null),
            ("media_id", json!("windows-iso")),
            ("super_client_tools", json!(true)),
        ] {
            let mut invalid = clean.clone();
            invalid[key] = value;
            assert!(validate_request(&serde_json::from_value(invalid).unwrap()).is_err());
        }
    }

    #[tokio::test]
    async fn stopped_or_expired_sessions_deny_boot_instead_of_falling_back_to_the_generic_menu() {
        let state = test_state().await;
        session_row(&state, "failed", "2999-01-01T00:00:00Z").await;
        let script = InstallationService::new(state.clone())
            .boot_for_client("client-a")
            .await
            .unwrap()
            .expect("stopped sessions must return a denial script");
        assert!(script.contains("administrator must retry or close recovery"));
        sqlx::query(
            "UPDATE installation_sessions SET state='waiting', phase_deadline='2000-01-01T00:00:00Z'",
        )
        .execute(&state.db_pool)
        .await
        .unwrap();
        let error = InstallationService::new(state)
            .boot_for_client("client-a")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("expired"));
    }

    #[tokio::test]
    async fn expired_destructive_phase_revokes_credentials_and_keeps_recovery_reserved() {
        let state = test_state().await;
        session_row(&state, "installing", "2000-01-01T00:00:00Z").await;
        InstallationService::new(state.clone())
            .sweep_deadlines()
            .await
            .unwrap();
        let session = InstallationRepository::new(state.db_pool.clone())
            .get("session-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.state, "recovery_required");
        assert!(session.closed_at.is_none());
        assert!(session.token.is_empty());
    }

    #[tokio::test]
    async fn cancelling_a_verification_stops_it_and_keeps_the_draft_for_retry() {
        let state = test_state().await;
        session_row(&state, "verifying", "2999-01-01T00:00:00Z").await;
        let service = InstallationService::new(state.clone());
        service.cancel("session-a").await.unwrap();
        let session = InstallationRepository::new(state.db_pool.clone())
            .get("session-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.state, "verification_failed");
        assert_eq!(session.draft_image_id.as_deref(), Some("image-a"));
        assert!(session.closed_at.is_none());
        let boot = service.boot_for_client("client-a").await.unwrap().unwrap();
        assert!(!boot.contains("sanboot"), "{boot}");
    }

    #[tokio::test]
    async fn a_session_that_cannot_expire_does_not_stop_the_sweep() {
        let state = test_state().await;
        session_row(&state, "installing", "2000-01-01T00:00:00Z").await;
        sqlx::raw_sql(
            "INSERT INTO clients (id,name,mac,ip,master,enabled,created_at,updated_at)
             VALUES ('client-b','Client B','02:00:00:00:00:02','192.0.2.11','pool/master',1,'now','now');
             INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,media_checksum,draft_image_id,size_gb,expected_bytes,prior_master,target_iqn,source_ip,firmware,token,config_json,state,progress,phase_deadline,created_at,updated_at)
             SELECT 'session-b','client-b',kind,recipe,media_id,media_checksum,draft_image_id,size_gb,expected_bytes,prior_master,'iqn.test:install-b','192.0.2.11',firmware,'token-b',config_json,state,progress,phase_deadline,created_at,updated_at
             FROM installation_sessions WHERE id='session-a';
             CREATE TRIGGER refuse_session_a BEFORE UPDATE ON installation_sessions
             WHEN OLD.id='session-a' BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
        )
        .execute(&state.db_pool)
        .await
        .unwrap();
        InstallationService::new(state.clone())
            .sweep_deadlines()
            .await
            .unwrap();
        let repository = InstallationRepository::new(state.db_pool.clone());
        let stuck = repository.get("session-a").await.unwrap().unwrap();
        let expired = repository.get("session-b").await.unwrap().unwrap();
        assert_eq!(stuck.state, "installing");
        assert_eq!(expired.state, "recovery_required");
        assert!(expired.token.is_empty());
    }

    #[test]
    fn requests_require_erasure_confirmation_and_do_not_accept_plaintext_or_yaml_injection() {
        let mut r = CreateInstallation {
            recipe: "ubuntu".into(),
            capture_windows: false,
            raw_capture_source: None,
            raw_capture_sparse: false,
            media_id: "media-a".into(),
            windows_image_index: None,
            image_name: Some("factory-image".into()),
            size_gb: Some(20),
            source_image_id: None,
            publish_snapshot: None,
            super_client_id: None,
            super_client_tools: false,
            super_verify_only: false,
            regression_clients: Vec::new(),
            saved_network_cards: Vec::new(),
            unattended: false,
            source_snapshot: None,
            assign_on_ready: false,
            confirm_erase: true,
            username: Some("operator".into()),
            password_hash: Some(format!("$6$salt${}", "a".repeat(86))),
            profile: None,
            windows_profile: None,
            shared_boot_nic_groups: None,
            expected_boot_nic_instance: None,
            shared_boot_driver_ids: None,
            shared_driver_revision_id: None,
        };
        assert!(validate_request(&r).is_ok());
        r.confirm_erase = false;
        assert!(validate_request(&r).is_err());
        r.confirm_erase = true;
        r.password_hash = Some("plaintext-password".into());
        assert!(validate_request(&r).is_err());
        r.password_hash = Some(format!("$6$salt${}", "a".repeat(86)));
        r.username = Some("operator\n  storage: {}".into());
        assert!(validate_request(&r).is_err());
        r.recipe = "unknown".into();
        assert!(validate_request(&r).is_err());
    }

    #[test]
    fn installer_profiles_are_limited_to_supported_recipes() {
        let request = |recipe: &str, profile: serde_json::Value| {
            let hash = "$6$salt$".to_owned() + &"a".repeat(86);
            serde_json::from_value::<CreateInstallation>(json!({
                "recipe": recipe,
                "media_id": "media-a",
                "image_name": "factory-image",
                "confirm_erase": true,
                "username": "operator",
                "password_hash": hash,
                "profile": profile,
            }))
            .unwrap()
        };
        assert!(validate_request(&request("ubuntu", json!({"hostname":"lab-pc"}))).is_ok());
        assert!(validate_request(&request("rhel", json!({"hostname":"lab-pc"}))).is_ok());
        assert!(validate_request(&request("fedora", json!({"hostname":"lab-pc"}))).is_ok());
        assert!(validate_request(&request("debian", json!({"hostname":"lab-pc"}))).is_ok());
        assert!(validate_request(&request("ubuntu", json!({"hostname":"Bad Host"}))).is_err());
        assert!(validate_request(&request("windows", json!({"hostname":"lab-pc"}))).is_err());
        assert!(validate_request(&request("interactive", json!({"hostname":"lab-pc"}))).is_err());
    }

    #[tokio::test]
    async fn preview_renders_linux_profiles_without_creating_a_session() {
        let state = test_state().await;
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE clients SET created_at=?, updated_at=? WHERE id='client-a'")
            .bind(&now)
            .bind(&now)
            .execute(&state.db_pool)
            .await
            .unwrap();
        let hash = "$6$salt$".to_owned() + &"a".repeat(86);
        let request = |recipe: &str| -> CreateInstallation {
            serde_json::from_value(json!({
                "recipe": recipe,
                "media_id": "media-a",
                "image_name": "preview-image",
                "confirm_erase": true,
                "username": "operator",
                "password_hash": hash,
                "profile": {
                    "hostname": "preview-pc",
                    "packages": ["htop"],
                    "post_install_commands": ["echo ok"]
                }
            }))
            .unwrap()
        };
        let service = InstallationService::new(state.clone());
        for (recipe, file) in [
            ("rhel", "ks.cfg"),
            ("fedora", "ks.cfg"),
            ("debian", "preseed.cfg"),
        ] {
            let preview = service.preview("client-a", request(recipe)).await.unwrap();
            let content = preview["files"][file].as_str().unwrap();
            assert!(content.contains("preview-pc"), "{recipe}: {content}");
        }
        let preview = service
            .preview("client-a", request("ubuntu"))
            .await
            .unwrap();
        let user_data = preview["files"]["user-data"].as_str().unwrap();
        assert!(user_data.contains("hostname: preview-pc"));
        assert!(user_data.contains("packages: [open-iscsi, curl, htop]"));
        assert!(user_data.contains("sh /run/diskless-gate.sh"));
        assert!(user_data.contains("curtin in-target -- sh -c"));
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM installation_sessions")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(sessions, 0);
    }
    #[test]
    fn bounded_unguessable_tokens_compare_without_prefix_acceptance() {
        let token = "a".repeat(64);
        assert!(constant_token_eq(&token, &token));
        assert!(!constant_token_eq(&token, &"a".repeat(63)));
        assert!(!constant_token_eq(&token, &format!("{}b", "a".repeat(63))));
        assert!(!constant_token_eq("", ""));
    }

    #[test]
    fn adaptation_requests_need_both_sources_windows_and_no_size_override() {
        let base = json!({"recipe":"windows", "publish_snapshot":"adapted", "confirm_erase":true,
            "source_image_id":"master", "source_snapshot":"stable"});
        let request: CreateInstallation = serde_json::from_value(base.clone()).unwrap();
        assert!(validate_request(&request).is_ok());
        for (field, value) in [
            ("source_image_id", serde_json::Value::Null),
            ("source_snapshot", serde_json::Value::Null),
            ("source_image_id", json!(" ")),
            ("source_snapshot", json!("")),
            ("recipe", json!("interactive")),
            ("recipe", json!("ubuntu")),
            ("size_gb", json!(50)),
            ("image_name", json!("separate-image")),
            ("publish_snapshot", serde_json::Value::Null),
            ("publish_snapshot", json!("../escape")),
        ] {
            let mut invalid = base.clone();
            invalid[field] = value;
            let request = serde_json::from_value(invalid).unwrap();
            assert!(validate_request(&request).is_err(), "{field}");
        }
    }

    #[tokio::test]
    async fn adaptation_needs_dedicated_winpe_and_windows_iso_but_not_install_wim() {
        let state = test_state().await;
        let root = tempfile::tempdir().unwrap();
        state.settings.write().await.http.root_dir = root.path().to_string_lossy().into_owned();
        sqlx::query("UPDATE clients SET created_at = ?, updated_at = ?")
            .bind(Utc::now().to_rfc3339())
            .bind(Utc::now().to_rfc3339())
            .execute(&state.db_pool)
            .await
            .unwrap();
        let service = InstallationService::new(state);
        let mut client = service.client("client-a").await.unwrap();
        client.pxe_mode = crate::domain::PxeMode::Uefi;
        let mut media = crate::persistence::InstallerMedia {
            id: "media-a".into(),
            display_name: "Windows".into(),
            media_type: crate::persistence::InstallerMediaType::WindowsIso,
            managed_path: root.path().join("missing.iso"),
            byte_size: 1,
            checksum: "synthetic".into(),
            validation_state: crate::persistence::StructuralValidationState::Valid,
            is_default: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        assert!(service
            .prerequisites("windows", &client, Some(&media), true)
            .await
            .is_err());
        let winpe = root.path().join("boot/winpe");
        tokio::fs::create_dir_all(&winpe).await.unwrap();
        for asset in ["wimboot", "boot.sdi"] {
            tokio::fs::write(winpe.join(asset), b"synthetic")
                .await
                .unwrap();
        }
        let mut bcd = Vec::new();
        for c in "\\Boot\\boot.wim\\Boot\\boot.sdi".chars() {
            bcd.extend_from_slice(&[c as u8, 0]);
        }
        bcd.resize(128, 0);
        tokio::fs::write(winpe.join("BCD"), &bcd).await.unwrap();
        let mut wim = b"MSWIM\0".to_vec();
        wim.resize(1024 * 1024 + 64, 0);
        tokio::fs::write(winpe.join("boot.wim"), &wim)
            .await
            .unwrap();
        tokio::fs::write(
            winpe.join("installer-v1.json"),
            br#"{"architecture":"amd64","powershell":true,"storage_wmi":true}"#,
        )
        .await
        .unwrap();
        service
            .prerequisites("windows", &client, Some(&media), true)
            .await
            .unwrap();
        assert!(service
            .prerequisites("windows", &client, Some(&media), false)
            .await
            .is_err());
        media.media_type = crate::persistence::InstallerMediaType::WinPe;
        assert!(service
            .prerequisites("windows", &client, Some(&media), true)
            .await
            .is_err());
    }

    /// A published adaptation whose draft still has to reach its source image.
    async fn published_adaptation() -> (InstallationService, InstallationSession) {
        let (service, session, _) = published_adaptation_on().await;
        (service, session)
    }

    async fn published_adaptation_on() -> (
        InstallationService,
        InstallationSession,
        std::sync::Arc<FakeZfs>,
    ) {
        let mut state = test_state().await;
        let mut application = crate::application::ApplicationServices::new(state.db_pool.clone());
        let (images, zfs) =
            crate::application::image_service::publication_tests::fixture(state.db_pool.clone())
                .await;
        application.images = images;
        state.application = std::sync::Arc::new(application);
        session_row(&state, "verifying", "2999-01-01T00:00:00Z").await;
        // Listing the catalog parses every image, so the shared row needs real times.
        sqlx::query("UPDATE images SET created_at = '2026-01-01T00:00:00Z', updated_at = '2026-01-01T00:00:00Z' WHERE id = 'image-a'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE installation_sessions SET state = 'published', draft_image_id = 'draft', published_image_id = 'source', image_name = 'pool/windows@update', config_json = ?")
            .bind(r#"{"source_image_id":"source","source_snapshot":"installed","publish_snapshot":"update"}"#)
            .execute(&state.db_pool)
            .await
            .unwrap();
        let service = InstallationService::new(state);
        let session = service.repository.get("session-a").await.unwrap().unwrap();
        (service, session, zfs)
    }

    #[tokio::test]
    async fn a_verified_adaptation_becomes_a_snapshot_of_its_source() {
        let (service, mut session) = published_adaptation().await;

        service.publish_into_source(&mut session).await.unwrap();

        let images = &service.state.application.images;
        assert!(images.get("draft").await.is_err(), "the draft is removed");
        assert!(images
            .snapshots("source")
            .await
            .unwrap()
            .iter()
            .any(|snapshot| snapshot.name == "update"));
        let stored = service.repository.get("session-a").await.unwrap().unwrap();
        assert_eq!(stored.published_image_id.as_deref(), Some("source"));
        assert_eq!(stored.draft_image_id, None);
    }

    #[tokio::test]
    async fn an_adaptation_the_source_cannot_take_is_published_as_an_image() {
        let (service, mut session) = published_adaptation().await;
        let images = service.state.application.images.clone();
        images.create_snapshot("source", "meanwhile").await.unwrap();

        service.publish_into_source(&mut session).await.unwrap();
        // Cleanup that runs again leaves the published image alone.
        service.publish_into_source(&mut session).await.unwrap();

        assert_eq!(images.get("draft").await.unwrap().status, "ready");
        let stored = service.repository.get("session-a").await.unwrap().unwrap();
        assert_eq!(stored.published_image_id.as_deref(), Some("draft"));
        assert_eq!(stored.image_name.as_deref(), Some("pool/draft"));
        assert_eq!(session.published_image_id.as_deref(), Some("draft"));
    }

    const PROFILE_PASSWORD: &str = "synthetic<&>password";

    fn windows_request(changes: serde_json::Value) -> CreateInstallation {
        let mut request = json!({"recipe":"windows", "media_id":"windows-iso",
            "image_name":"image", "size_gb":64, "confirm_erase":true,
            "windows_profile": {"username":"lab", "password":PROFILE_PASSWORD,
                "locale":"en-US", "input_locale":"en-US", "timezone":"UTC"}});
        for (key, value) in changes.as_object().unwrap() {
            request[key] = value.clone();
        }
        serde_json::from_value(request).unwrap()
    }

    #[test]
    fn a_windows_profile_is_accepted_only_for_a_new_windows_installation() {
        validate_request(&windows_request(json!({}))).unwrap();
        for changes in [
            json!({"recipe":"interactive", "image_name":null}),
            json!({"recipe":"ubuntu"}),
            json!({"recipe":"rhel"}),
            json!({"capture_windows":true, "media_id":""}),
            json!({"raw_capture_source":"nvme-eui.0025380000000000"}),
            json!({"source_image_id":"image", "source_snapshot":"gold",
                "publish_snapshot":"next", "image_name":null, "size_gb":null}),
            json!({"super_client_id":"owner", "image_name":null, "size_gb":null}),
            json!({"super_client_id":"owner", "super_verify_only":true, "media_id":"",
                "image_name":null, "size_gb":null}),
        ] {
            let error = validate_request(&windows_request(changes.clone())).unwrap_err();
            assert!(
                error.to_string().contains("only for a new Windows"),
                "{changes}: {error}"
            );
        }
        let mut invalid = windows_request(json!({}));
        invalid.windows_profile.as_mut().unwrap().locale = "english".into();
        assert!(validate_request(&invalid).is_err());
    }

    #[tokio::test]
    async fn a_windows_preview_hides_the_password() {
        let state = test_state().await;
        sqlx::query("UPDATE clients SET created_at=?1, updated_at=?1")
            .bind(Utc::now().to_rfc3339())
            .execute(&state.db_pool)
            .await
            .unwrap();
        let service = InstallationService::new(state);
        let preview = service
            .preview("client-a", windows_request(json!({})))
            .await
            .unwrap();
        let file = preview["files"]["unattend.xml"].as_str().unwrap();
        assert!(file.contains("<Value>[password hidden]</Value>"));
        assert!(!preview.to_string().contains("synthetic"));
        assert!(service
            .preview("client-a", windows_request(json!({"windows_profile":null})))
            .await
            .is_err());
    }

    /// An installing session with a profile, whose draft `pool/windows` was
    /// saved as snapshot `installed`.
    async fn profile_session() -> InstallationService {
        profile_session_on().await.0
    }

    async fn profile_session_on() -> (InstallationService, std::sync::Arc<FakeZfs>) {
        let (service, _, zfs) = published_adaptation_on().await;
        let token = "a".repeat(64);
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE clients SET created_at=?1, updated_at=?1, pxe_mode='uefi'")
            .bind(&now)
            .execute(&service.state.db_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE installer_media SET created_at=?1, updated_at=?1")
            .bind(&now)
            .execute(&service.state.db_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE installation_sessions SET state='installing', token=?, updated_at=?, draft_image_id='source', published_image_id=NULL, expected_bytes=21474836480, config_json=?")
            .bind(&token)
            .bind(&now)
            .bind(json!({"windows_profile": windows_request(json!({})).windows_profile}).to_string())
            .execute(&service.state.db_pool)
            .await
            .unwrap();
        service.state.application.windows_profiles.remember(
            "session-a",
            windows_request(json!({})).windows_profile.unwrap(),
        );
        (service, zfs)
    }

    async fn answer_file(service: &InstallationService) -> Result<String> {
        let (body, _) = service
            .payload(
                "session-a",
                &"a".repeat(64),
                "192.0.2.10".parse().unwrap(),
                "unattend.xml",
            )
            .await?;
        let bytes = axum::body::to_bytes(body, 64 * 1024).await?;
        Ok(String::from_utf8(bytes.to_vec())?)
    }

    fn holds_password(service: &InstallationService) -> bool {
        service
            .state
            .application
            .windows_profiles
            .answer_file("session-a")
            .is_some()
    }

    #[tokio::test]
    async fn only_the_running_installer_can_read_the_answer_file() {
        let service = profile_session().await;
        let file = answer_file(&service).await.unwrap();
        assert!(file.contains("<Value>synthetic&lt;&amp;&gt;password</Value>"));
        // WinPE may restart and ask again.
        answer_file(&service).await.unwrap();
        for (token, ip) in [
            ("b".repeat(64), "192.0.2.10"),
            ("a".repeat(64), "192.0.2.99"),
        ] {
            assert!(service
                .payload("session-a", &token, ip.parse().unwrap(), "unattend.xml")
                .await
                .is_err());
        }

        let session = service.repository.get("session-a").await.unwrap().unwrap();
        assert!(session.has_windows_profile());
        assert!(!session.config_json.contains("synthetic"));
        let listed = serde_json::to_string(&session).unwrap();
        assert!(!listed.contains("synthetic"), "{listed}");

        service
            .state
            .application
            .windows_profiles
            .forget("session-a");
        let error = answer_file(&service).await.unwrap_err();
        assert!(error.to_string().contains("no longer available"));
    }

    #[tokio::test]
    async fn the_password_is_forgotten_when_the_installer_stops() {
        let service = profile_session().await;
        service.cancel("session-a").await.unwrap();
        assert!(!holds_password(&service), "cancel");

        for state in ["installing", "failed", "installed"] {
            let service = profile_session().await;
            service
                .report(
                    "session-a",
                    &"a".repeat(64),
                    "192.0.2.10".parse().unwrap(),
                    InstallationReport {
                        state: state.into(),
                        progress: 50,
                        message: "report".into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(holds_password(&service), state == "installing", "{state}");
        }

        let service = profile_session().await;
        service.sweep_deadlines().await.unwrap();
        assert!(holds_password(&service), "a running installer keeps it");
        sqlx::query("UPDATE installation_sessions SET phase_deadline='2000-01-01T00:00:00Z'")
            .execute(&service.state.db_pool)
            .await
            .unwrap();
        service.sweep_deadlines().await.unwrap();
        assert!(!holds_password(&service), "expiry");
    }

    /// `pool/windows` is the private draft, saved as `factory-1` before the
    /// first boot, and `pool/draft` the disk that is booting.
    async fn booting_first_time() -> (InstallationService, std::sync::Arc<FakeZfs>) {
        let (service, backend) = profile_session_on().await;
        let pool = &service.state.db_pool;
        let images = &service.state.application.images;
        images.create_snapshot("source", "factory-1").await.unwrap();
        sqlx::query("DELETE FROM images WHERE id = 'installed'")
            .execute(pool)
            .await
            .unwrap();
        backend
            .destroy_snapshot("pool/windows", "installed")
            .unwrap();
        backend
            .clone_image("pool/windows@factory-1", "pool/draft")
            .unwrap();
        sqlx::query("UPDATE images SET status=CASE WHEN id='source' THEN 'draft' ELSE 'verifying' END WHERE id IN ('source','draft') OR name='factory-1'")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE installation_sessions SET state='verifying', verification_image_id='draft', verification_snapshot='factory-1', verification_target_iqn='iqn.test:verify'")
            .execute(pool)
            .await
            .unwrap();
        (service, backend)
    }

    /// The boot was reported, and Windows is shutting down.
    async fn finished_first_boot() -> (InstallationService, std::sync::Arc<FakeZfs>) {
        let (service, backend) = booting_first_time().await;
        let session = stored(&service).await;
        service
            .repository
            .begin_first_boot_takeover(&session, &json!({"client_id":"client-a"}), "Booted")
            .await
            .unwrap();
        (service, backend)
    }

    async fn stored(service: &InstallationService) -> InstallationSession {
        service.repository.get("session-a").await.unwrap().unwrap()
    }

    async fn assert_private(service: &InstallationService, when: &str) {
        let images = &service.state.application.images;
        assert_eq!(
            images.get("source").await.unwrap().status,
            "draft",
            "{when}"
        );
        let listed = images.list().await.unwrap();
        assert!(
            listed
                .iter()
                .all(|image| image.id == "image-a" && image.parent_id.is_none()),
            "{when}: {:?}",
            listed.iter().map(|image| &image.name).collect::<Vec<_>>()
        );
        assert!(
            images.create_snapshot("source", "early").await.is_err(),
            "{when}"
        );
        let session = stored(service).await;
        assert_eq!(session.state, "saving", "{when}");
        assert_eq!(session.published_image_id, None, "{when}");
        assert!(session.closed_at.is_none(), "{when}");
    }

    async fn assert_published(service: &InstallationService, zfs: &FakeZfs, when: &str) {
        let images = &service.state.application.images;
        assert_eq!(
            images.get("source").await.unwrap().status,
            "ready",
            "{when}"
        );
        let snapshots = images.snapshots("source").await.unwrap();
        let snapshots: Vec<_> = snapshots
            .iter()
            .map(|s| (s.name.as_str(), s.status.as_str()))
            .collect();
        assert_eq!(snapshots, [(PUBLISHED_SNAPSHOT, "ready")], "{when}");
        for gone in [
            "pool/draft",
            "pool/windows-retired-installed",
            "pool/windows@factory-1",
        ] {
            assert!(!zfs.exists(gone).unwrap(), "{when}: {gone}");
        }
        assert_eq!(zfs.receives(), 1, "{when}");
        let session = stored(service).await;
        assert_eq!(session.state, "published", "{when}");
        assert_eq!(
            session.published_image_id.as_deref(),
            Some("source"),
            "{when}"
        );
        assert_eq!(session.first_boot_state, None, "{when}");
        assert_eq!(session.retired_volume, None, "{when}");
    }

    #[tokio::test]
    async fn a_first_boot_taken_over_after_any_interruption_is_published_once() {
        for done in 0..=7 {
            let when = format!("stopped after step {done}");
            let (service, zfs) = finished_first_boot().await;
            let images = &service.state.application.images;
            let (retired, guid) = images
                .plan_retirement("pool/windows", PUBLISHED_SNAPSHOT)
                .await
                .unwrap();
            zfs.keep_retired
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if done >= 1 {
                service
                    .repository
                    .begin_first_boot_adoption("session-a", &retired, &guid)
                    .await
                    .unwrap();
            }
            if done >= 2 {
                zfs.create_snapshot("pool/draft", PUBLISHED_SNAPSHOT)
                    .unwrap();
            }
            if done >= 3 {
                // Storage has changed, but its snapshot is not recorded yet.
                zfs.adopt_clone_release(
                    "pool/windows@factory-1",
                    "pool/draft@installed",
                    "pool/windows@installed",
                    Some(&guid),
                )
                .unwrap();
            }
            if done >= 4 {
                images
                    .publish_into_source("source", "factory-1", "pool/draft", PUBLISHED_SNAPSHOT)
                    .await
                    .unwrap();
            }
            if done >= 5 {
                images
                    .delete_published_cleanup_image("session-a", "draft", "verifying")
                    .await
                    .unwrap();
            }
            if done >= 6 {
                service
                    .repository
                    .record_first_boot_adopted("session-a")
                    .await
                    .unwrap();
            }
            zfs.keep_retired
                .store(false, std::sync::atomic::Ordering::SeqCst);
            if done >= 7 {
                let draft = images.get("source").await.unwrap();
                images
                    .discard_replaced_draft(&draft, "factory-1", &retired, &guid)
                    .await
                    .unwrap();
            }
            assert_private(&service, &when).await;

            // A restarted server only has what was recorded.
            let waiting = service.repository.saving_sessions().await.unwrap();
            assert_eq!(waiting.len(), 1, "{when}");
            assert_eq!(service.repository.recover_interrupted().await.unwrap(), 0);
            service.take_over_first_boot("session-a").await.unwrap();
            assert_published(&service, &zfs, &when).await;
        }
    }

    #[tokio::test]
    async fn a_replaced_draft_that_stays_behind_keeps_the_image_private() {
        let (service, zfs) = finished_first_boot().await;
        zfs.keep_retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for attempt in ["first", "second"] {
            assert!(service.take_over_first_boot("session-a").await.is_err());
            assert_private(&service, attempt).await;
            assert!(zfs.exists("pool/windows-retired-installed").unwrap());
            let session = stored(&service).await;
            assert_eq!(session.first_boot_state.as_deref(), Some("discarding"));
            assert_eq!(
                session.retired_volume.as_deref(),
                Some("pool/windows-retired-installed")
            );
        }
        // Its boot can no longer be repeated, cancelled or given up.
        assert!(service.cancel("session-a").await.is_err());
        let session = stored(&service).await;
        assert!(service
            .repository
            .fail_first_boot(&session, "late")
            .await
            .is_err());

        zfs.keep_retired
            .store(false, std::sync::atomic::Ordering::SeqCst);
        service.take_over_first_boot("session-a").await.unwrap();
        assert_published(&service, &zfs, "after the volume was released").await;
    }

    #[tokio::test]
    async fn a_volume_of_someone_else_is_never_destroyed() {
        // The name is taken before the takeover starts.
        let (service, zfs) = finished_first_boot().await;
        let retired = "pool/windows-retired-installed";
        zfs.create_volume(retired, 20).unwrap();
        assert!(service.take_over_first_boot("session-a").await.is_err());
        assert!(zfs.exists(retired).unwrap());
        assert!(zfs.exists("pool/draft").unwrap());
        assert_private(&service, "name taken").await;

        // Another volume took the name after the replaced draft was destroyed.
        for adopted in [false, true] {
            let (service, zfs) = finished_first_boot().await;
            service
                .repository
                .begin_first_boot_adoption("session-a", retired, "the draft")
                .await
                .unwrap();
            if adopted {
                let images = &service.state.application.images;
                images
                    .publish_into_source("source", "factory-1", "pool/draft", PUBLISHED_SNAPSHOT)
                    .await
                    .unwrap();
                images
                    .delete_published_cleanup_image("session-a", "draft", "verifying")
                    .await
                    .unwrap();
            }
            zfs.create_volume(retired, 20).unwrap();
            let error = service.take_over_first_boot("session-a").await.unwrap_err();
            assert!(error.to_string().contains("is not the volume"), "{error:#}");
            assert!(zfs.exists(retired).unwrap());
            assert_private(&service, "name reused").await;
        }
    }

    #[tokio::test]
    async fn a_volume_that_takes_the_name_after_the_check_is_not_destroyed() {
        let order = std::sync::atomic::Ordering::SeqCst;
        for recovering in [false, true] {
            let (service, zfs) = finished_first_boot().await;
            let retired = "pool/windows-retired-installed";
            if recovering {
                // The adoption stopped before it destroyed the replaced volume.
                zfs.keep_retired.store(true, order);
                let guid = zfs.volume_guid("pool/windows").unwrap();
                service
                    .repository
                    .begin_first_boot_adoption("session-a", retired, &guid)
                    .await
                    .unwrap();
                zfs.create_snapshot("pool/draft", PUBLISHED_SNAPSHOT)
                    .unwrap();
                zfs.adopt_clone_release(
                    "pool/windows@factory-1",
                    "pool/draft@installed",
                    "pool/windows@installed",
                    Some(&guid),
                )
                .unwrap();
                zfs.keep_retired.store(false, order);
            }
            zfs.swap_retired.store(true, order);

            let error = service.take_over_first_boot("session-a").await.unwrap_err();

            assert!(!zfs.swap_retired.load(order), "the name was swapped");
            assert!(error.to_string().contains("is not the volume"), "{error:#}");
            assert!(zfs.exists(retired).unwrap(), "recovering: {recovering}");
            assert_private(&service, "name swapped").await;
        }
    }

    struct NoTargets;
    impl crate::infrastructure::iscsi::IscsiProvisioner for NoTargets {
        fn create_target(&self, _: &IscsiTargetSpec) -> Result<()> {
            unimplemented!()
        }
        fn remove_target(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn remove_target_with_backstores(&self, _: &str, _: &[String]) -> Result<()> {
            Ok(())
        }
        fn target_exists(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
        fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
            unimplemented!()
        }
        fn list_target_luns(
            &self,
            _: &str,
        ) -> Result<Vec<crate::infrastructure::iscsi::IscsiLunState>> {
            Ok(Vec::new())
        }
        fn list_target_backstores(&self, _: &str) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn inspect_target(
            &self,
            _: &IscsiTargetSpec,
        ) -> Result<crate::infrastructure::iscsi::IscsiTargetState> {
            unimplemented!()
        }
        fn reconcile(&self, _: &IscsiTargetSpec) -> Result<()> {
            unimplemented!()
        }
    }

    /// The server was away past the deadline, and the client is off by now.
    #[tokio::test]
    async fn after_the_deadline_only_a_clean_disk_passes() {
        for clean in [false, true] {
            let (mut service, zfs) = finished_first_boot().await;
            let pool = service.state.db_pool.clone();
            service.state.application =
                std::sync::Arc::new(crate::application::ApplicationServices::with_backends(
                    pool.clone(),
                    crate::config::RuntimeConfig::default(),
                    zfs.clone(),
                    std::sync::Arc::new(NoTargets),
                    crate::core::config::IscsiBackend::default(),
                ));
            sqlx::query("UPDATE installation_sessions SET phase_deadline='2026-01-01T00:00:00Z'")
                .execute(&pool)
                .await
                .unwrap();
            zfs.unclean_first_boot
                .store(!clean, std::sync::atomic::Ordering::SeqCst);

            service.finish_first_boot("session-a").await.unwrap();

            if clean {
                assert_published(&service, &zfs, "late but clean").await;
            } else {
                assert_eq!(stored(&service).await.state, "verification_failed");
                assert_eq!(zfs.receives(), 0);
                let images = &service.state.application.images;
                assert_eq!(images.get("source").await.unwrap().status, "draft");
            }
        }
    }

    #[tokio::test]
    async fn a_disk_that_fails_the_offline_check_is_not_published() {
        let (service, zfs) = finished_first_boot().await;
        zfs.unclean_first_boot
            .store(true, std::sync::atomic::Ordering::SeqCst);

        service.take_over_first_boot("session-a").await.unwrap();

        let session = stored(&service).await;
        assert_eq!(session.state, "verification_failed");
        assert_eq!(session.first_boot_state, None);
        assert!(!session.config_json.contains("verified_boots"));
        // The saved draft and this copy are untouched, so it can be repeated.
        assert_eq!(zfs.receives(), 0);
        assert!(zfs.exists("pool/windows@factory-1").unwrap());
        let images = &service.state.application.images;
        assert_eq!(images.get("source").await.unwrap().status, "draft");
        service
            .repository
            .retry_verification(&session)
            .await
            .unwrap();
        assert_eq!(stored(&service).await.state, "saving");
    }

    #[tokio::test]
    async fn a_draft_that_cannot_take_the_disk_can_be_verified_again() {
        let (service, zfs) = finished_first_boot().await;
        zfs.create_snapshot("pool/windows", "meanwhile").unwrap();
        service.take_over_first_boot("session-a").await.unwrap();
        assert_eq!(stored(&service).await.state, "verification_failed");
        assert!(zfs.exists("pool/draft").unwrap());
        assert!(!zfs.exists("pool/draft@installed").unwrap());
    }

    #[tokio::test]
    async fn a_windows_that_does_not_shut_down_is_a_failure() {
        let (service, zfs) = finished_first_boot().await;
        sqlx::query("UPDATE clients SET status='online'")
            .execute(&service.state.db_pool)
            .await
            .unwrap();
        // The general sweep leaves the session to its own task.
        sqlx::query("UPDATE installation_sessions SET phase_deadline='2026-01-01T00:00:00Z'")
            .execute(&service.state.db_pool)
            .await
            .unwrap();
        assert!(service
            .repository
            .expired_sessions()
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            service.repository.expired_first_boots().await.unwrap(),
            ["session-a"]
        );

        let session = stored(&service).await;
        assert!(!service
            .detach_first_boot(&session, Duration::zero())
            .await
            .unwrap());

        let failed = stored(&service).await;
        assert_eq!(failed.state, "verification_failed");
        assert!(failed.error.unwrap().contains("did not shut down"));
        // A late task cannot adopt the disk after all.
        assert!(service
            .repository
            .begin_first_boot_adoption("session-a", "retired", "1")
            .await
            .is_err());
        service.finish_first_boot("session-a").await.unwrap();
        assert_eq!(zfs.receives(), 0);
    }

    #[tokio::test]
    async fn a_reported_first_boot_is_answered_again_and_not_booted_again() {
        let (service, _) = booting_first_time().await;
        let session = stored(&service).await;
        for current in [true, false] {
            let recorded = service
                .repository
                .begin_first_boot_takeover(&session, &json!({}), "Booted")
                .await;
            assert_eq!(recorded.is_ok(), current);
        }
        assert_private(&service, "reported").await;
        // The reporter asks again when it missed the answer.
        let found = service
            .repository
            .verification_target("iqn.test:verify")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.first_boot_state.as_deref(), Some("shutting_down"));
        let script = service.boot_for_client("client-a").await.unwrap().unwrap();
        assert!(!script.contains("sanboot"), "{script}");
    }
}
