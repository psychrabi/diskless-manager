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
        client_groups::{has_disk, member_defaults, MemberDefaults},
        saved_changes::{loses_nothing, Loss},
    },
    core::client::UpdateClientRequest,
    domain::Client,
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
        if client.keep_writeback && has_saved_changes {
            tracing::warn!(
                client = %client.name,
                group = %defaults.group_name,
                "the group does not keep changes, but this client stays persistent: it has, or may have, saved changes; reset it to apply the group's policy"
            );
        } else {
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

/// Applies the group's settings to one member. Returns whether anything
/// changed.
///
/// The caller holds the client's mutation lock (with `allow_ip`, also the
/// address lock) and has established that the client has no active iSCSI session.
pub async fn sync_client_with_group(
    state: &AppState,
    client_id: &str,
    allow_ip: bool,
) -> Result<bool> {
    sync_member(state, client_id, allow_ip, false).await
}

/// Applies the group's settings right after a member's disk was reset. This is
/// how a persistent member moves to its group's current image. Same
/// preconditions as [`sync_client_with_group`].
pub async fn sync_reset_client_with_group(state: &AppState, client_id: &str) -> Result<bool> {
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
) -> Result<bool> {
    // Only a boot and an enrollment, whose client has no disk, keep the address
    // of a client that was not just reset.
    let booting = !allow_ip && !disk_is_clean;
    let Some(defaults) = member_defaults(&state.db_pool, client_id).await? else {
        return Ok(false);
    };
    let client = state
        .application
        .clients
        .get_by_string(client_id)
        .await?
        .context("client disappeared while applying its group")?;
    if in_super_session(state, &client).await? {
        return Ok(false);
    }
    let mut disk_is_clean = disk_is_clean;
    let stops_keeping = client.keep_writeback && !defaults.keep_writeback;
    if stops_keeping {
        // A client can reconnect and write right after its reset, so that
        // alone proves nothing. Measuring is too slow for a boot; there the
        // policy of a client with a disk just stays.
        disk_is_clean = loses_nothing(state, client_id, &Loss::Persistence, !booting).await;
    }
    let mut update = group_update(&client, &defaults, allow_ip, disk_is_clean);
    if stops_keeping && !disk_is_clean {
        // Also without a disk of its own: its game disks may hold changes.
        update.keep_writeback = None;
    }
    keep_changed_game_disks(state, &client, &mut update, !booting).await;
    if is_empty(&update) {
        return Ok(false);
    }
    tracing::info!(
        client = %client.name,
        group = %defaults.group_name,
        image = update.master.is_some(),
        ip = update.ip.is_some(),
        "applying group settings to member"
    );
    crate::api::handlers::clients::apply_assignment_locked(state, client_id, update).await?;
    Ok(true)
}

/// Drops those parts of `update` that would remove a game disk with changes:
/// first the group's game selection, then an image change, which also removes
/// clones left over from an earlier selection.
async fn keep_changed_game_disks(
    state: &AppState,
    client: &Client,
    update: &mut UpdateClientRequest,
    measure: bool,
) {
    if update.keep_writeback == Some(false) && client.keep_writeback {
        // Checked already, together with the policy.
        return;
    }
    while update.use_game_disk.is_some() || update.master.is_some() {
        let loss = Loss::GameDisks {
            use_game_disk: update.use_game_disk.unwrap_or(client.use_game_disk),
            selected: update
                .game_disks
                .clone()
                .unwrap_or_else(|| client.game_disks.clone()),
        };
        if loses_nothing(state, client.id.as_str(), &loss, measure).await {
            return;
        }
        tracing::warn!(
            client = %client.name,
            "a game disk that the group does not select stays: it has, or may have, saved changes; turn it off for the client to apply the group's settings"
        );
        if update.use_game_disk.take().is_some() {
            update.game_disks = None;
        } else {
            update.master = None;
            update.snapshot = None;
        }
    }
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
