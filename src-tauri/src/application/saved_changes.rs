//! Keeps a persistent client's saved disk changes from being lost when its
//! writeback policy is turned off or its group takes a game disk away.
//!
//! A disk counts as unchanged only when it is the clone that was measured
//! before its first export and ZFS reports no writes since. Anything else,
//! including state that cannot be read, counts as saved changes.
//!
//! The check leaves the client's access alone. LIO and the NVMe target pass
//! every write straight to the volume, so once no session is open a flush
//! makes all of them count. A client can still log in between the check and the
//! moment its new policy is stored, so the disks are measured once more after
//! that, and the change is undone when they differ. Nothing is deleted before
//! this second check passed: the mutation lock is held all along.

use anyhow::{Context, Result};

use super::{
    client_groups::has_disk,
    client_lifecycle::{self, PendingRecoverySafetyError},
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

/// Why a client was not allowed to lose what it stood to lose.
#[derive(Debug, Clone, Default)]
pub struct Blocked {
    /// The client's name.
    pub client: String,
    /// The disks could not be checked, for this reason.
    unchecked: Option<String>,
    /// The client's own disk has, or may have, saved changes.
    disk: bool,
    /// So have these game disks.
    games: Vec<String>,
    /// Game disks with an open update session.
    updates: Vec<String>,
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let client = &self.client;
        let mut sentences = Vec::new();
        if let Some(reason) = &self.unchecked {
            sentences.push(format!(
                "{client} could not be checked for saved changes: {reason}. Shut it down and try again."
            ));
        }
        if self.disk {
            sentences.push(format!(
                "{client} has, or may have, saved changes on its own disk. Shut it down and reset it first."
            ));
        }
        for game in &self.games {
            sentences.push(format!(
                "{client} has, or may have, saved changes on game disk {game}. Resetting the client does not help. Turning that game disk off for the client does, but deletes its saved changes."
            ));
        }
        for game in &self.updates {
            sentences.push(format!(
                "{client} has an open update of game disk {game}. Save or discard it first."
            ));
        }
        f.write_str(&sentences.join(" "))
    }
}

/// How to look for saved changes.
#[derive(Debug, Clone, Copy)]
pub struct Check<'a> {
    pub loss: &'a Loss,
    /// The client keeps its changes, or did before the change being checked. A
    /// client that keeps nothing can only lose an open game update.
    pub keeps: bool,
    /// Measuring is too slow for a boot. Without it, any affected disk counts.
    pub measure: bool,
}

/// Those of `clients`, as `(id, name)`, that would lose saved changes to `loss`.
///
/// The caller holds the mutation lock of every client, and they keep their
/// changes or did until the caller's own change.
pub async fn blocked(state: &AppState, clients: &[(String, String)], loss: &Loss) -> Vec<Blocked> {
    let check = Check {
        loss,
        keeps: true,
        measure: true,
    };
    let mut blocked = Vec::new();
    for (id, _) in clients {
        blocked.extend(examine(state, id, check).await.err());
    }
    blocked
}

/// Whether the client loses no saved changes; same preconditions as [`blocked`].
pub(super) async fn examine(
    state: &AppState,
    client_id: &str,
    check: Check<'_>,
) -> Result<(), Blocked> {
    let mut found = Blocked {
        client: client_id.to_owned(),
        ..Default::default()
    };
    if let Err(error) = inspect(state, client_id, check, &mut found).await {
        tracing::info!(client_id, "could not check for saved changes: {error:#}");
        // Other errors can carry command output, which belongs in the log.
        let known = error.is::<InUse>() || error.is::<PendingRecoverySafetyError>();
        found.unchecked = Some(if known {
            error.to_string()
        } else {
            "its state could not be read, see the server log".to_owned()
        });
    }
    if found.unchecked.is_none()
        && !found.disk
        && found.games.is_empty()
        && found.updates.is_empty()
    {
        Ok(())
    } else {
        Err(found)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct InUse(&'static str);

/// Notes disks with saved changes in `found`. An error means that they could
/// not be checked.
async fn inspect(
    state: &AppState,
    client_id: &str,
    check: Check<'_>,
    found: &mut Blocked,
) -> Result<()> {
    let client = state
        .application
        .clients
        .get_by_string(client_id)
        .await?
        .context("client no longer exists")?;
    found.client.clone_from(&client.name);
    let disk = client
        .writeback
        .clone()
        .filter(|disk| matches!(check.loss, Loss::Persistence) && has_disk(Some(disk)));
    let games = affected_game_clones(state, &client, check).await?;
    if disk.is_none() && games.is_empty() {
        return Ok(());
    }
    let game_name = |clone: &GameCloneRecord| {
        let master = &clone.master_dataset;
        master.rsplit('/').next().unwrap_or(master).to_owned()
    };
    let (updates, games): (Vec<_>, Vec<_>) =
        games.into_iter().partition(|clone| clone.update_session);
    found.updates = updates.iter().map(game_name).collect();
    if !check.measure {
        found.disk = disk.is_some();
        found.games = games.iter().map(game_name).collect();
        return Ok(());
    }

    client_lifecycle::ensure_storage_idle(state, &client).await?;
    ensure_offline(state, &client).await?;
    let baseline = match &disk {
        Some(_) => disk_baseline(state, client_id).await?,
        None => None,
    };
    let storage = state.application.storage.clone();
    let id = client_id.to_owned();
    (found.disk, found.games) = tokio::task::spawn_blocking(move || {
        let changed = |dataset: &str, result: Result<()>| {
            if let Err(reason) = &result {
                tracing::info!(client_id = %id, dataset, "disk counts as changed: {reason:#}");
            }
            result.is_err()
        };
        let disk = disk.is_some_and(|dataset| {
            let result = baseline
                .context("it was not measured when it was made")
                .and_then(|baseline| storage.ensure_unchanged(&dataset, &baseline));
            changed(&dataset, result)
        });
        let games = games
            .iter()
            .filter(|clone| {
                let result = storage.ensure_game_clone_unchanged(clone);
                changed(&clone.clone_dataset, result)
            })
            .map(game_name)
            .collect();
        (disk, games)
    })
    .await?;
    // Nobody logged in while the disks were being measured.
    ensure_offline(state, &client).await
}

/// The client's game clones that the loss affects.
async fn affected_game_clones(
    state: &AppState,
    client: &Client,
    check: Check<'_>,
) -> Result<Vec<GameCloneRecord>> {
    let storage = state.application.storage.clone();
    let (id, keeps, loss) = (client.id.to_string(), check.keeps, check.loss.clone());
    tokio::task::spawn_blocking(move || {
        let wanted = match &loss {
            Loss::Persistence => Vec::new(),
            Loss::GameDisks {
                use_game_disk,
                selected,
            } => wanted_masters(&storage, *use_game_disk, selected)?,
        };
        let mut clones = storage.game_clones_except(&id, &wanted)?;
        clones.retain(|clone| keeps || clone.update_session);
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

async fn disk_baseline(state: &AppState, client_id: &str) -> Result<Option<CloneBaseline>> {
    let (guid, written): (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT reset_clone_guid, reset_clone_written FROM clients WHERE id = ?")
            .bind(client_id)
            .fetch_one(&state.db_pool)
            .await?;
    let (Some(guid), Some(written)) = (guid, written) else {
        return Ok(None);
    };
    Ok(Some(CloneBaseline {
        guid,
        written: u64::try_from(written)?,
    }))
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
        InUse("it is booting")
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
            InUse("it is connected to its disk")
        );
    }
    anyhow::ensure!(
        state
            .application
            .nvmeof_boot
            .boot_connection(&client.id)
            .await?
            != Some(true),
        InUse("it is connected to its disk")
    );
    Ok(())
}

#[cfg(test)]
mod tests;
