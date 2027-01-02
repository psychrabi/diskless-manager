//! Keeps a persistent client's saved disk changes from being lost when its
//! writeback policy is turned off or its group takes a game disk away.
//!
//! A disk counts as unchanged only when it is the clone that was measured
//! before its first export and ZFS reports no writes since. Anything else,
//! including state that cannot be read, counts as saved changes.
//!
//! The check leaves the client's access alone. LIO and the NVMe target pass
//! every write straight to the volume, so once no session is open a flush
//! makes all of them count. A session that starts after the check simply runs
//! under the new policy.

use anyhow::{Context, Result};

use super::{
    client_groups::has_disk,
    client_lifecycle,
    storage_service::{resolve_game_selection, CloneBaseline, GameCloneRecord, StorageService},
};
use crate::{domain::Client, state::AppState};

/// What a client is about to lose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loss {
    /// The client stops keeping changes, on its own disk and its game disks.
    Persistence,
    /// Game disks outside this selection are removed.
    GameDisks {
        use_game_disk: bool,
        selected: Vec<String>,
    },
}

/// Those `client_ids` that lose no saved changes to `loss`.
///
/// The caller holds the mutation lock of every client.
pub async fn unchanged(state: &AppState, client_ids: &[String], loss: &Loss) -> Vec<String> {
    let mut unchanged = Vec::new();
    for id in client_ids {
        if loses_nothing(state, id, loss, true).await {
            unchanged.push(id.clone());
        }
    }
    unchanged
}

/// Whether `loss` costs the client no saved changes. Without `measure`, which
/// is too slow for a boot, only a client without an affected disk qualifies.
pub(super) async fn loses_nothing(
    state: &AppState,
    client_id: &str,
    loss: &Loss,
    measure: bool,
) -> bool {
    match check(state, client_id, loss, measure).await {
        Ok(()) => true,
        Err(reason) => {
            tracing::info!(
                client_id,
                "client counts as having saved changes: {reason:#}"
            );
            false
        }
    }
}

async fn check(state: &AppState, client_id: &str, loss: &Loss, measure: bool) -> Result<()> {
    let client = state
        .application
        .clients
        .get_by_string(client_id)
        .await?
        .context("client no longer exists")?;
    let disk = client
        .writeback
        .clone()
        .filter(|disk| matches!(loss, Loss::Persistence) && has_disk(Some(disk)));
    anyhow::ensure!(measure || disk.is_none(), "its disk is not measured now");
    let games = affected_game_clones(state, &client, loss).await?;
    if disk.is_none() && games.is_empty() {
        return Ok(());
    }
    anyhow::ensure!(measure, "its game disks are not measured now");

    let disk = match disk {
        Some(disk) => Some((disk, disk_baseline(state, client_id).await?)),
        None => None,
    };
    client_lifecycle::ensure_storage_idle(state, &client).await?;
    ensure_offline(state, &client).await?;
    let storage = state.application.storage.clone();
    tokio::task::spawn_blocking(move || {
        if let Some((dataset, baseline)) = &disk {
            storage.ensure_unchanged(dataset, baseline)?;
        }
        for clone in &games {
            storage.ensure_game_clone_unchanged(clone)?;
        }
        anyhow::Ok(())
    })
    .await??;
    // Nobody logged in while the disks were being measured.
    ensure_offline(state, &client).await
}

/// The client's game clones that `loss` affects. A client that keeps nothing
/// can only lose the working copy of an open game update.
async fn affected_game_clones(
    state: &AppState,
    client: &Client,
    loss: &Loss,
) -> Result<Vec<GameCloneRecord>> {
    let storage = state.application.storage.clone();
    let (id, persistent, loss) = (client.id.to_string(), client.keep_writeback, loss.clone());
    tokio::task::spawn_blocking(move || {
        let wanted = match &loss {
            Loss::Persistence => Vec::new(),
            Loss::GameDisks {
                use_game_disk,
                selected,
            } => wanted_masters(&storage, *use_game_disk, selected)?,
        };
        let mut clones = storage.game_clones_except(&id, &wanted)?;
        clones.retain(|clone| persistent || clone.update_session);
        Ok(clones)
    })
    .await?
}

fn wanted_masters(
    storage: &StorageService,
    use_game_disk: bool,
    selected: &[String],
) -> Result<Vec<String>> {
    if !use_game_disk {
        return Ok(Vec::new());
    }
    let discovered: Vec<String> = storage
        .discover_game_masters()?
        .into_iter()
        .map(|master| master.dataset)
        .collect();
    Ok(resolve_game_selection(true, selected, &discovered))
}

async fn disk_baseline(state: &AppState, client_id: &str) -> Result<CloneBaseline> {
    let (guid, written): (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT reset_clone_guid, reset_clone_written FROM clients WHERE id = ?")
            .bind(client_id)
            .fetch_one(&state.db_pool)
            .await?;
    let (Some(guid), Some(written)) = (guid, written) else {
        anyhow::bail!("its disk was not measured when it was made");
    };
    Ok(CloneBaseline {
        guid,
        written: u64::try_from(written)?,
    })
}

async fn ensure_offline(state: &AppState, client: &Client) -> Result<()> {
    // A booting client has no session between its boot loader and its system.
    anyhow::ensure!(
        !super::boot_handoff_service::active(
            &state.db_pool,
            client.id.as_str(),
            chrono::Utc::now().timestamp()
        )
        .await?,
        "client is booting"
    );
    if let Some(target) = client
        .target_iqn
        .clone()
        .filter(|iqn| !iqn.trim().is_empty())
    {
        let storage = state.application.storage.clone();
        anyhow::ensure!(
            !tokio::task::spawn_blocking(move || storage.target_connected_if_present(&target))
                .await??,
            "client is connected"
        );
    }
    anyhow::ensure!(
        state
            .application
            .nvmeof_boot
            .boot_connection(&client.id)
            .await?
            != Some(true),
        "client is connected to its NVMe disk"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
