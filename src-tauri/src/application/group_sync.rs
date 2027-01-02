//! Brings a group member in line with its group.
//!
//! A group is the source of a member's image, writeback policy, game disks
//! and (through its range) IP address. The change is applied through the
//! ordinary client assignment path, and only while the client is not
//! connected: at the start of its PXE boot, or when it joins a group while
//! powered off. A persistent client that already has a disk keeps its image
//! and its persistence until an administrator resets it, and its game disks
//! until they are proven unchanged, so saved changes are never deleted here.

use anyhow::{Context, Result};

use crate::{
    application::{
        client_groups::{
            has_disk, member_defaults, stop_keeping_changes, GroupError, MemberDefaults,
        },
        saved_changes::{examine, Blocked, Check, Loss},
    },
    core::client::UpdateClientRequest,
    domain::Client,
    persistence::repositories::client::restore_unverified_policy,
    state::AppState,
};

/// The assignment change that makes `client` match `defaults`.
///
/// `allow_ip` is false during a boot: the client already holds a lease for
/// its current address, and moving it would break the session being started.
/// `disk_is_clean` says the client's disk was just reset, so it holds no saved
/// changes and even a persistent client may move to the group's image.
fn group_update(
    client: &Client,
    defaults: &MemberDefaults,
    allow_ip: bool,
    disk_is_clean: bool,
) -> UpdateClientRequest {
    let mut update = UpdateClientRequest::default();
    let has_saved_changes = !disk_is_clean && has_disk(client.writeback.as_deref());
    if let Some((master, snapshot)) = &defaults.image {
        let differs =
            client.master != *master || client.snapshot.as_deref() != Some(snapshot.as_str());
        if differs && !(client.keep_writeback && has_saved_changes) {
            update.master = Some(master.clone());
            update.snapshot = Some(snapshot.clone());
        }
    }
    if client.keep_writeback != defaults.keep_writeback {
        // A client that may have saved changes stays persistent.
        if !(client.keep_writeback && has_saved_changes) {
            update.keep_writeback = Some(defaults.keep_writeback);
        }
    }
    let mut stored = client.game_disks.clone();
    stored.sort();
    if client.use_game_disk != defaults.use_game_disk
        || (defaults.use_game_disk && stored != defaults.game_disks)
    {
        update.use_game_disk = Some(defaults.use_game_disk);
        update.game_disks = Some(if defaults.use_game_disk {
            defaults.game_disks.clone()
        } else {
            Vec::new()
        });
    }
    if allow_ip {
        update.ip = defaults.ip.clone();
    }
    update
}

fn is_empty(update: &UpdateClientRequest) -> bool {
    update.master.is_none()
        && update.keep_writeback.is_none()
        && update.use_game_disk.is_none()
        && update.ip.is_none()
}

/// Applies the group's settings to one member. Returns what the member keeps
/// instead of its group's setting, why, and what to do about it.
///
/// The caller holds the client's mutation lock (with `allow_ip`, also the
/// address lock) and has established that the client has no active iSCSI session.
pub async fn sync_client_with_group(
    state: &AppState,
    client_id: &str,
    allow_ip: bool,
) -> Result<Vec<String>> {
    sync_member(state, client_id, allow_ip, false).await
}

/// Applies the group's settings right after a member's disk was reset. This is
/// how a persistent member moves to its group's current image. Same
/// preconditions as [`sync_client_with_group`].
pub async fn sync_reset_client_with_group(
    state: &AppState,
    client_id: &str,
) -> Result<Vec<String>> {
    sync_member(state, client_id, false, true).await
}

/// Whether a Super session owns the client's target and working disk. Group
/// settings are not applied meanwhile.
pub async fn in_super_session(state: &AppState, client: &Client) -> Result<bool> {
    Ok(client.is_super_mode()
        || state
            .application
            .super_sessions
            .get_for_client(client.id.as_str())
            .await?
            .is_some_and(|session| {
                session.state != crate::persistence::SuperSessionState::Completed
            }))
}

async fn sync_member(
    state: &AppState,
    client_id: &str,
    allow_ip: bool,
    disk_is_clean: bool,
) -> Result<Vec<String>> {
    // Only a boot and an enrollment, whose client has no disk, keep the address
    // of a client that was not just reset.
    let booting = !allow_ip && !disk_is_clean;
    restore_unverified_policy(&state.db_pool, Some(client_id)).await?;
    let Some(defaults) = member_defaults(&state.db_pool, client_id).await? else {
        return Ok(Vec::new());
    };
    let mut client = state
        .application
        .clients
        .get_by_string(client_id)
        .await?
        .context("client disappeared while applying its group")?;
    if in_super_session(state, &client).await? {
        return Ok(Vec::new());
    }
    let mut disk_is_clean = disk_is_clean;
    let mut still_keeps = None;
    if client.keep_writeback && !defaults.keep_writeback {
        // A client can reconnect and write right after its reset, so that
        // alone proves nothing. Measuring is too slow for a boot; there the
        // policy of a client with a disk just stays. This is stored and verified
        // before the steps below may delete a disk.
        match stop_keeping_changes(state, client_id, !booting).await {
            Ok(()) => client.keep_writeback = false,
            Err(GroupError::SavedChanges(mut blocked)) => {
                disk_is_clean = false;
                still_keeps = blocked.pop();
            }
            Err(error) => return Err(error.into()),
        }
    }
    let plan = Plan {
        allow_ip,
        disk_is_clean,
        still_keeps,
        measure: !booting,
    };
    let (update, kept) = plan.make(state, &client, &defaults).await;
    for note in &kept {
        tracing::warn!(client_id, "{note}");
    }
    if is_empty(&update) {
        return Ok(kept);
    }
    tracing::info!(
        client = %client.name,
        group = %defaults.group_name,
        image = update.master.is_some(),
        ip = update.ip.is_some(),
        "applying group settings to member"
    );
    crate::api::handlers::clients::apply_assignment_locked(state, client_id, update).await?;
    Ok(kept)
}

/// What a running member will keep at its next boot instead of its group's
/// setting. Changes nothing.
pub async fn kept_at_next_boot(
    state: &AppState,
    client: &Client,
    defaults: &MemberDefaults,
) -> Vec<String> {
    let mut still_keeps = None;
    if client.keep_writeback && !defaults.keep_writeback {
        let check = Check {
            loss: &Loss::Persistence,
            keeps: true,
            measure: false,
        };
        still_keeps = examine(state, client.id.as_str(), check).await.err();
    }
    let plan = Plan {
        allow_ip: false,
        disk_is_clean: false,
        still_keeps,
        measure: false,
    };
    plan.make(state, client, defaults).await.1
}

/// How a member is brought in line with its group.
struct Plan {
    allow_ip: bool,
    disk_is_clean: bool,
    /// Why the member stays persistent although its group is not.
    still_keeps: Option<Blocked>,
    measure: bool,
}

impl Plan {
    /// The change to make, and what the member keeps instead.
    async fn make(
        self,
        state: &AppState,
        client: &Client,
        defaults: &MemberDefaults,
    ) -> (UpdateClientRequest, Vec<String>) {
        let (name, group) = (&client.name, &defaults.group_name);
        let mut kept = Vec::new();
        let mut update = group_update(client, defaults, self.allow_ip, self.disk_is_clean);
        if let Some(blocked) = self.still_keeps {
            // Also without a disk of its own: its game disks may hold changes.
            update.keep_writeback = None;
            kept.push(format!(
                "{name} still keeps its changes, unlike group '{group}'. {blocked}"
            ));
        }
        let image_allowed = update.master.is_some();
        if let Some(blocked) =
            keep_changed_game_disks(state, client, &mut update, self.measure).await
        {
            kept.push(format!(
                "{name} keeps its game disks as they are instead of those of group '{group}'. {blocked}"
            ));
        }
        if let Some((master, snapshot)) = &defaults.image {
            let current = client.snapshot.as_deref().unwrap_or(&client.master);
            let differs = client.master != *master || client.snapshot.as_ref() != Some(snapshot);
            if differs && update.master.is_none() {
                let remedy = if image_allowed {
                    "The image follows once the game disk no longer stands in the way."
                } else {
                    "Changing it would delete what the client saved on its own disk. Reset it to take the group's image."
                };
                kept.push(format!(
                    "{name} keeps its image {current} instead of {snapshot} of group '{group}'. {remedy}"
                ));
            }
        }
        (update, kept)
    }
}

/// Drops those parts of `update` that would remove a game disk with changes:
/// first the group's game selection, then an image change, which also removes
/// clones left over from an earlier selection. Returns why.
async fn keep_changed_game_disks(
    state: &AppState,
    client: &Client,
    update: &mut UpdateClientRequest,
    measure: bool,
) -> Option<Blocked> {
    let mut reason = None;
    while update.use_game_disk.is_some() || update.master.is_some() {
        let loss = Loss::GameDisks {
            use_game_disk: update.use_game_disk.unwrap_or(client.use_game_disk),
            selected: update
                .game_disks
                .clone()
                .unwrap_or_else(|| client.game_disks.clone()),
        };
        let check = Check {
            loss: &loss,
            keeps: client.keep_writeback,
            measure,
        };
        let Err(blocked) = examine(state, client.id.as_str(), check).await else {
            break;
        };
        reason.get_or_insert(blocked);
        if update.use_game_disk.take().is_some() {
            update.game_disks = None;
        } else {
            update.master = None;
            update.snapshot = None;
        }
    }
    reason
}

/// Replaces a non-persistent client's game clones that were created from an
/// older game-disk version. Same preconditions as [`sync_client_with_group`].
async fn refresh_game_versions(state: &AppState, client_id: &str) -> Result<()> {
    let client = state
        .application
        .clients
        .get_by_string(client_id)
        .await?
        .context("client disappeared while refreshing game disks")?;
    if !client.use_game_disk || client.keep_writeback {
        return Ok(());
    }
    let storage = state.application.storage.clone();
    let pool = state.db_pool.clone();
    let id = client_id.to_string();
    let target = client.target_iqn.clone();
    let discovered: Vec<String> =
        tokio::task::spawn_blocking(move || storage.discover_game_masters())
            .await??
            .into_iter()
            .map(|master| master.dataset)
            .collect();
    let selected =
        crate::core::reconciliation::resolved_game_selection(&pool, &id, true, &discovered).await?;
    let storage = state.application.storage.clone();
    tokio::task::spawn_blocking(move || {
        storage.refresh_stale_game_clones(&id, target.as_deref(), &selected)
    })
    .await?
}

/// Runs at the start of a client's PXE boot, before its storage is made
/// ready. Failures are logged and never block the boot: the client then
/// starts with the assignment it already has.
pub async fn prepare_boot(state: &AppState, client_id: &str) {
    if let Err(error) = restore_unverified_policy(&state.db_pool, Some(client_id)).await {
        tracing::error!(client_id, %error, "could not turn persistence back on; group settings and game disks stay as they are");
        return;
    }
    if let Err(error) = sync_client_with_group(state, client_id, false).await {
        tracing::warn!(client_id, error = %format!("{error:#}"), "could not apply group settings before boot");
    }
    if let Err(error) = refresh_game_versions(state, client_id).await {
        tracing::warn!(client_id, error = %format!("{error:#}"), "could not refresh game disks before boot");
    }
}

#[cfg(test)]
mod tests {
    use super::{group_update, is_empty};
    use crate::application::client_groups::MemberDefaults;

    fn defaults() -> MemberDefaults {
        MemberDefaults {
            group_name: "Lab".into(),
            image: Some(("win11".into(), "win11@v2".into())),
            keep_writeback: false,
            use_game_disk: true,
            game_disks: vec!["pool/games/a".into()],
            ip: Some("10.0.0.5".into()),
            range_full: false,
        }
    }

    fn client(json: serde_json::Value) -> crate::domain::Client {
        let mut base = serde_json::json!({
            "id": "c1", "name": "PC1", "mac": "02:00:00:00:00:01", "ip": "192.0.2.1",
            "master": "win11", "snapshot": "win11@v2", "enabled": true,
            "keep_writeback": false, "use_game_disk": true,
            "game_disks": ["pool/games/a"], "pxe_mode": "uefi",
            "status": "offline", "mode": "normal",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        });
        base.as_object_mut()
            .unwrap()
            .extend(json.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_member_in_line_with_its_group_is_left_alone_during_boot() {
        let update = group_update(&client(serde_json::json!({})), &defaults(), false, false);
        assert!(is_empty(&update));
        // Outside a boot, the address moves into the group's range.
        let update = group_update(&client(serde_json::json!({})), &defaults(), true, false);
        assert_eq!(update.ip.as_deref(), Some("10.0.0.5"));
    }

    #[test]
    fn a_member_takes_the_groups_image_policy_and_game_disks() {
        let update = group_update(
            &client(serde_json::json!({
                "snapshot": "win11@v1", "use_game_disk": false, "game_disks": [],
            })),
            &defaults(),
            false,
            false,
        );
        assert_eq!(update.master.as_deref(), Some("win11"));
        assert_eq!(update.snapshot.as_deref(), Some("win11@v2"));
        assert_eq!(update.use_game_disk, Some(true));
        assert_eq!(update.game_disks, Some(vec!["pool/games/a".to_string()]));
        assert_eq!(update.keep_writeback, None);
    }

    #[test]
    fn a_persistent_member_with_a_disk_keeps_its_image() {
        let mut group = defaults();
        group.keep_writeback = true;
        let persistent = client(serde_json::json!({
            "snapshot": "win11@v1", "keep_writeback": true, "writeback": "pool/clients/pc1",
        }));
        assert!(is_empty(&group_update(&persistent, &group, false, false)));

        // A reset just cleared the disk, so the member takes the group's image.
        assert_eq!(
            group_update(&persistent, &group, false, true)
                .snapshot
                .as_deref(),
            Some("win11@v2")
        );

        // Without a disk there is nothing to lose.
        let fresh = client(serde_json::json!({ "snapshot": "win11@v1", "keep_writeback": true }));
        assert_eq!(
            group_update(&fresh, &group, false, false)
                .snapshot
                .as_deref(),
            Some("win11@v2")
        );
    }

    #[test]
    fn a_group_never_turns_off_persistence_over_saved_changes() {
        let persistent = client(serde_json::json!({
            "snapshot": "win11@v1", "keep_writeback": true, "writeback": "pool/clients/pc1",
        }));
        assert!(is_empty(&group_update(
            &persistent,
            &defaults(),
            false,
            false
        )));
        // Without a disk there is nothing to lose.
        let fresh = client(serde_json::json!({ "keep_writeback": true, "writeback": " " }));
        assert_eq!(
            group_update(&fresh, &defaults(), false, false).keep_writeback,
            Some(false)
        );
    }

    #[test]
    fn a_member_with_its_own_image_keeps_it() {
        let mut group = defaults();
        group.image = None;
        let own = client(serde_json::json!({ "master": "win11-pc1", "snapshot": "win11-pc1@s" }));
        assert!(is_empty(&group_update(&own, &group, false, false)));
    }
}
