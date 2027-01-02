//! Client groups: shared defaults for a set of clients.
//!
//! A group records an image release, an IP range, a writeback policy and a
//! game-disk selection. Saving a group never touches client storage: members
//! receive those defaults through the ordinary client create/update path,
//! which owns the mutation locks and safety checks.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::Ipv4Addr,
};

use serde::{Deserialize, Serialize};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use super::saved_changes::{blocked, examine, Blocked, Check, Loss};
use crate::{
    persistence::repositories::{
        client::{confirm_policy, prepare_policy_change, restore_unverified_policy},
        image::stored_image_status,
    },
    state::AppState,
    validation::validate_dataset_name,
};

const MAX_NAME_CHARS: usize = 64;
const MAX_GAME_DISKS: usize = 64;
/// Largest accepted range (a /16), which bounds the next-free-address scan.
const MAX_RANGE_ADDRESSES: u32 = 65_536;

#[derive(Debug, thiserror::Error)]
pub enum GroupError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    /// The clients that would lose changes, and how to go on.
    #[error("{}", sentences(.0))]
    SavedChanges(Vec<Blocked>),
    /// The change was stored before the clients turned out to have changes, and
    /// taking it back failed.
    #[error("{} The change was already stored and could not be taken back. Persistence is turned back on before anything is deleted; check the group's settings and the server log.", sentences(.0))]
    NotUndone(Vec<Blocked>),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn sentences(blocked: &[Blocked]) -> String {
    let sentences: Vec<String> = blocked.iter().map(ToString::to_string).collect();
    sentences.join(" ")
}

/// Group settings as submitted by an operator. Blank strings mean "not set".
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GroupInput {
    pub name: String,
    #[serde(default)]
    pub master: Option<String>,
    #[serde(default)]
    pub snapshot: Option<String>,
    #[serde(default)]
    pub ip_start: Option<String>,
    #[serde(default)]
    pub ip_end: Option<String>,
    #[serde(default)]
    pub keep_writeback: bool,
    #[serde(default)]
    pub use_game_disk: bool,
    #[serde(default)]
    pub game_disks: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    /// Newly enrolled clients join the default group. Without an image of
    /// its own it gives members the default image.
    pub is_default: bool,
    pub master: Option<String>,
    /// The snapshot members share. With an image and no snapshot, the group
    /// follows the image's latest one.
    pub snapshot: Option<String>,
    /// What a group that follows the latest snapshot gives its members now.
    pub latest_snapshot: Option<String>,
    pub ip_start: Option<String>,
    pub ip_end: Option<String>,
    pub keep_writeback: bool,
    pub use_game_disk: bool,
    pub game_disks: Vec<String>,
    pub client_ids: Vec<String>,
    /// Members that keep an image of their own instead of the group's.
    pub overriding_client_ids: Vec<String>,
    /// Members that do not have all of the group's settings yet.
    pub unapplied_client_ids: Vec<String>,
    /// First address of the range no client uses, when a range is set and
    /// not exhausted.
    pub next_free_ip: Option<String>,
}

struct ValidGroup {
    name: String,
    master: Option<String>,
    snapshot: Option<String>,
    range: Option<(Ipv4Addr, Ipv4Addr)>,
    keep_writeback: bool,
    use_game_disk: bool,
    game_disks: BTreeSet<String>,
}

fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn parse_ip(label: &str, value: &str) -> Result<Ipv4Addr, GroupError> {
    value
        .parse()
        .map_err(|_| GroupError::Invalid(format!("{label} is not a valid IPv4 address")))
}

fn validate(input: GroupInput) -> Result<ValidGroup, GroupError> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(GroupError::Invalid(format!(
            "Group name must be 1 to {MAX_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(GroupError::Invalid(
            "Group name must not contain control characters".into(),
        ));
    }

    let master = non_blank(input.master);
    let snapshot = non_blank(input.snapshot);
    match (&master, &snapshot) {
        (None, Some(_)) => {
            return Err(GroupError::Invalid(
                "A snapshot needs its image to be selected".into(),
            ))
        }
        // Follow the image's latest snapshot.
        (Some(_), None) => {}
        (Some(master), Some(snapshot)) => {
            // Snapshots are named `<image>@<label>`, where the image part is
            // either the image name or its full dataset path.
            let belongs = snapshot.split_once('@').is_some_and(|(image, label)| {
                !label.is_empty()
                    && (image == master
                        || image
                            .strip_suffix(master.as_str())
                            .is_some_and(|parent| parent.ends_with('/')))
            });
            if !belongs {
                return Err(GroupError::Invalid(
                    "The snapshot does not belong to the selected image".into(),
                ));
            }
        }
        (None, None) => {}
    }

    let range = match (non_blank(input.ip_start), non_blank(input.ip_end)) {
        (None, None) => None,
        (Some(start), Some(end)) => {
            let start = parse_ip("IP range start", &start)?;
            let end = parse_ip("IP range end", &end)?;
            if u32::from(start) > u32::from(end) {
                return Err(GroupError::Invalid(
                    "IP range start must not be after its end".into(),
                ));
            }
            if u32::from(end) - u32::from(start) >= MAX_RANGE_ADDRESSES {
                return Err(GroupError::Invalid(format!(
                    "IP range must not exceed {MAX_RANGE_ADDRESSES} addresses"
                )));
            }
            Some((start, end))
        }
        _ => {
            return Err(GroupError::Invalid(
                "Set both the start and the end of the IP range, or neither".into(),
            ))
        }
    };

    let mut game_disks = BTreeSet::new();
    if input.use_game_disk {
        for dataset in input.game_disks {
            let dataset = dataset.trim().to_string();
            if validate_dataset_name(&dataset).is_err() {
                return Err(GroupError::Invalid("Invalid game disk dataset".into()));
            }
            game_disks.insert(dataset);
        }
        if game_disks.len() > MAX_GAME_DISKS {
            return Err(GroupError::Invalid(format!(
                "A group can select at most {MAX_GAME_DISKS} game disks"
            )));
        }
    }

    Ok(ValidGroup {
        name,
        master,
        snapshot,
        range,
        keep_writeback: input.keep_writeback,
        use_game_disk: input.use_game_disk,
        game_disks,
    })
}

fn stored_range(start: Option<&str>, end: Option<&str>) -> Option<(Ipv4Addr, Ipv4Addr)> {
    Some((start?.parse().ok()?, end?.parse().ok()?))
}

pub(crate) fn next_free_ip(
    range: (Ipv4Addr, Ipv4Addr),
    used: &HashSet<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    (u32::from(range.0)..=u32::from(range.1))
        .map(Ipv4Addr::from)
        .find(|candidate| !used.contains(candidate))
}

/// Rejects a name or IP range already claimed by a different group.
async fn ensure_no_conflicts(
    tx: &mut Transaction<'_, Sqlite>,
    group: &ValidGroup,
    own_id: Option<&str>,
) -> Result<(), GroupError> {
    let rows = sqlx::query("SELECT id, name, ip_start, ip_end FROM client_groups")
        .fetch_all(&mut **tx)
        .await?;
    for row in rows {
        let id: String = row.try_get("id")?;
        if own_id == Some(id.as_str()) {
            continue;
        }
        let name: String = row.try_get("name")?;
        if name.to_lowercase() == group.name.to_lowercase() {
            return Err(GroupError::Conflict(format!(
                "A group named '{name}' already exists"
            )));
        }
        let start: Option<String> = row.try_get("ip_start")?;
        let end: Option<String> = row.try_get("ip_end")?;
        if let (Some((start, end)), Some((other_start, other_end))) =
            (group.range, stored_range(start.as_deref(), end.as_deref()))
        {
            if start <= other_end && other_start <= end {
                return Err(GroupError::Conflict(format!(
                    "The IP range overlaps the range of group '{name}'"
                )));
            }
        }
    }
    Ok(())
}

async fn ensure_assignable_image(pool: &SqlitePool, group: &ValidGroup) -> Result<(), GroupError> {
    let Some(master) = &group.master else {
        return Ok(());
    };
    // Same rule as a direct client assignment: drafts and other non-ready
    // images are never assignable.
    if stored_image_status(pool, master)
        .await?
        .is_some_and(|status| status != "ready")
    {
        return Err(GroupError::Invalid(
            "Only published ready images can be assigned".into(),
        ));
    }
    if group.snapshot.is_none() && newest_snapshot(pool, master).await?.is_none() {
        return Err(GroupError::Invalid(
            "Publish a snapshot of this image before a group can follow its latest one".into(),
        ));
    }
    Ok(())
}

async fn write_group(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    group: &ValidGroup,
    insert: bool,
) -> Result<(), GroupError> {
    let now = chrono::Utc::now().to_rfc3339();
    let sql = if insert {
        "INSERT INTO client_groups (name, master, snapshot, ip_start, ip_end, keep_writeback, use_game_disk, updated_at, created_at, id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    } else {
        "UPDATE client_groups SET name=?, master=?, snapshot=?, ip_start=?, ip_end=?, keep_writeback=?, use_game_disk=?, updated_at=? WHERE id=?"
    };
    let mut query = sqlx::query(sql)
        .bind(&group.name)
        .bind(&group.master)
        .bind(&group.snapshot)
        .bind(group.range.map(|range| range.0.to_string()))
        .bind(group.range.map(|range| range.1.to_string()))
        .bind(group.keep_writeback)
        .bind(group.use_game_disk)
        .bind(&now);
    if insert {
        query = query.bind(&now);
    }
    let result = query.bind(id).execute(&mut **tx).await?;
    if result.rows_affected() == 0 {
        return Err(GroupError::NotFound("Group"));
    }

    sqlx::query("DELETE FROM client_group_game_disks WHERE group_id=?")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    for dataset in &group.game_disks {
        sqlx::query("INSERT INTO client_group_game_disks (group_id, master_dataset) VALUES (?, ?)")
            .bind(id)
            .bind(dataset)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// What a member has now of the settings its group decides.
struct MemberSettings {
    id: String,
    ip: Option<Ipv4Addr>,
    follows_image: bool,
    image: (String, Option<String>),
    keep_writeback: bool,
    use_game_disk: bool,
    game_disks: Vec<String>,
}

pub async fn list(pool: &SqlitePool) -> Result<Vec<GroupView>, GroupError> {
    let mut game_disks: HashMap<String, Vec<String>> = HashMap::new();
    for row in sqlx::query(
        "SELECT group_id, master_dataset FROM client_group_game_disks ORDER BY master_dataset",
    )
    .fetch_all(pool)
    .await?
    {
        game_disks
            .entry(row.try_get("group_id")?)
            .or_default()
            .push(row.try_get("master_dataset")?);
    }

    let mut members: HashMap<String, Vec<String>> = HashMap::new();
    let mut overriding: HashMap<String, Vec<String>> = HashMap::new();
    let mut settings: HashMap<String, Vec<MemberSettings>> = HashMap::new();
    let mut selections: HashMap<String, Vec<String>> = HashMap::new();
    for (client, master) in sqlx::query_as::<_, (String, String)>(
        "SELECT client_id, master_dataset FROM client_game_disks ORDER BY master_dataset",
    )
    .fetch_all(pool)
    .await?
    {
        selections.entry(client).or_default().push(master);
    }
    let mut used_ips = HashSet::new();
    for row in sqlx::query(
        "SELECT id, ip, group_id, follow_group_image, master, snapshot, COALESCE(keep_writeback, 1) <> 0 AS keeps, COALESCE(use_game_disk, 0) <> 0 AS games FROM clients ORDER BY name",
    )
        .fetch_all(pool)
        .await?
    {
        let ip: String = row.try_get("ip")?;
        if let Ok(ip) = ip.parse::<Ipv4Addr>() {
            used_ips.insert(ip);
        }
        if let Some(group_id) = row.try_get::<Option<String>, _>("group_id")? {
            let id: String = row.try_get("id")?;
            if !row.try_get::<bool, _>("follow_group_image")? {
                overriding
                    .entry(group_id.clone())
                    .or_default()
                    .push(id.clone());
            }
            settings
                .entry(group_id.clone())
                .or_default()
                .push(MemberSettings {
                    ip: ip.parse().ok(),
                    follows_image: row.try_get("follow_group_image")?,
                    image: (row.try_get("master")?, row.try_get("snapshot")?),
                    keep_writeback: row.try_get("keeps")?,
                    use_game_disk: row.try_get("games")?,
                    game_disks: selections.remove(&id).unwrap_or_default(),
                    id: id.clone(),
                });
            members.entry(group_id).or_default().push(id);
        }
    }

    let rows = sqlx::query(
        "SELECT id, name, is_default, master, snapshot, ip_start, ip_end, keep_writeback, use_game_disk FROM client_groups ORDER BY name COLLATE NOCASE",
    )
    .fetch_all(pool)
    .await?;
    let mut latest: HashMap<String, String> = HashMap::new();
    for row in &rows {
        let master: Option<String> = row.try_get("master")?;
        let snapshot: Option<String> = row.try_get("snapshot")?;
        if let (Some(master), None) = (master, snapshot) {
            if let Some(newest) = newest_snapshot(pool, &master).await? {
                latest.insert(master, newest);
            }
        }
    }

    let default_image = default_image(pool).await?;

    rows.into_iter()
        .map(|row| {
            let id: String = row.try_get("id")?;
            let ip_start: Option<String> = row.try_get("ip_start")?;
            let ip_end: Option<String> = row.try_get("ip_end")?;
            let next_free_ip = stored_range(ip_start.as_deref(), ip_end.as_deref())
                .and_then(|range| next_free_ip(range, &used_ips))
                .map(|ip| ip.to_string());
            let master: Option<String> = row.try_get("master")?;
            let snapshot: Option<String> = row.try_get("snapshot")?;
            let latest_snapshot = match (&master, &snapshot) {
                (Some(master), None) => latest.get(master).cloned(),
                _ => None,
            };
            let is_default: bool = row.try_get("is_default")?;
            let image = match (&master, snapshot.as_ref().or(latest_snapshot.as_ref())) {
                (Some(master), Some(snapshot)) => Some((master.clone(), snapshot.clone())),
                (None, _) if is_default => default_image.clone(),
                _ => None,
            };
            let keep_writeback = row.try_get("keep_writeback")?;
            let use_game_disk = row.try_get("use_game_disk")?;
            let games = game_disks.remove(&id).unwrap_or_default();
            let range = stored_range(ip_start.as_deref(), ip_end.as_deref());
            let unapplied_client_ids = settings
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .filter(|member| {
                    member.keep_writeback != keep_writeback
                        || member.use_game_disk != use_game_disk
                        || (use_game_disk && member.game_disks != games)
                        || range.is_some_and(|(start, end)| {
                            !member.ip.is_some_and(|ip| start <= ip && ip <= end)
                        })
                        || (member.follows_image
                            && image.as_ref().is_some_and(|(master, snapshot)| {
                                member.image != (master.clone(), Some(snapshot.clone()))
                            }))
                })
                .map(|member| member.id)
                .collect();
            Ok(GroupView {
                name: row.try_get("name")?,
                is_default,
                unapplied_client_ids,
                master,
                snapshot,
                latest_snapshot,
                ip_start,
                ip_end,
                keep_writeback,
                use_game_disk,
                game_disks: games,
                client_ids: members.remove(&id).unwrap_or_default(),
                overriding_client_ids: overriding.remove(&id).unwrap_or_default(),
                next_free_ip,
                id,
            })
        })
        .collect()
}

async fn view(pool: &SqlitePool, id: &str) -> Result<GroupView, GroupError> {
    list(pool)
        .await?
        .into_iter()
        .find(|group| group.id == id)
        .ok_or(GroupError::NotFound("Group"))
}

pub async fn create(pool: &SqlitePool, input: GroupInput) -> Result<GroupView, GroupError> {
    let group = validate(input)?;
    ensure_assignable_image(pool, &group).await?;
    let id = uuid::Uuid::new_v4().to_string();
    // Reads before it writes, so it must hold the write lock from the start.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    ensure_no_conflicts(&mut tx, &group, None).await?;
    write_group(&mut tx, &id, &group, true).await?;
    tx.commit().await?;
    view(pool, &id).await
}

/// Whether a client record names a disk.
pub(super) fn has_disk(writeback: Option<&str>) -> bool {
    writeback.is_some_and(|dataset| !dataset.trim().is_empty())
}

/// Persistent clients with disks that `loss` may affect, as `(id, name)`:
/// `client_id` itself, or every member of `group_id`.
async fn persistent_clients(
    tx: &mut Transaction<'_, Sqlite>,
    group_id: Option<&str>,
    client_id: Option<&str>,
    loss: &Loss,
) -> Result<Vec<(String, String)>, GroupError> {
    let rows: Vec<(String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT id, name, writeback, COALESCE(use_game_disk, 0) <> 0 FROM clients
         WHERE COALESCE(keep_writeback, 1) <> 0 AND (group_id = ? OR id = ?) ORDER BY name, id",
    )
    .bind(group_id)
    .bind(client_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, _, writeback, games)| {
            *games || (matches!(loss, Loss::Persistence) && has_disk(writeback.as_deref()))
        })
        .map(|(id, name, _, _)| (id, name))
        .collect())
}

/// Turn off persistence for clients without saved changes (see
/// [`super::saved_changes`]), as part of the caller's transaction. The
/// caller then checks the disks again and calls [`confirm_stopped`].
async fn disable_persistence(
    tx: &mut Transaction<'_, Sqlite>,
    clients: &[(String, String)],
) -> Result<(), sqlx::Error> {
    for (id, _) in clients {
        prepare_policy_change(&mut *tx, id, false).await?;
        sqlx::query("UPDATE clients SET keep_writeback = 0 WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Refuse to turn off the persistence of a client that has saved changes.
///
/// Same preconditions as [`blocked`]. The caller then stores the policy and
/// calls [`verify_stopped`].
pub async fn refuse_saved_changes(state: &AppState, client_id: &str) -> Result<(), GroupError> {
    let check = Check {
        loss: &Loss::Persistence,
        keeps: true,
        measure: true,
    };
    examine(state, client_id, check)
        .await
        .map_err(|blocked| GroupError::SavedChanges(vec![blocked]))
}

/// Check a client again whose persistence was just turned off, and turn it back
/// on when the client wrote in the meantime.
pub async fn verify_stopped(state: &AppState, client_id: &str) -> Result<(), GroupError> {
    let pool = &state.db_pool;
    let Err(error) = refuse_saved_changes(state, client_id).await else {
        return confirm_stopped(pool, &[(client_id.to_owned(), String::new())]).await;
    };
    let GroupError::SavedChanges(blocked) = error else {
        return Err(error);
    };
    let undone = restore_unverified_policy(pool, Some(client_id)).await;
    Err(undone_or_not(
        undone.map(|_| ()).map_err(Into::into),
        blocked,
    ))
}

/// Turn off one client's persistence because its group does not keep changes.
/// Without `measure`, only a client without any disk qualifies.
pub(super) async fn stop_keeping_changes(
    state: &AppState,
    client_id: &str,
    measure: bool,
) -> Result<(), GroupError> {
    let pool = &state.db_pool;
    let check = Check {
        loss: &Loss::Persistence,
        keeps: true,
        measure,
    };
    examine(state, client_id, check)
        .await
        .map_err(|blocked| GroupError::SavedChanges(vec![blocked]))?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    disable_persistence(&mut tx, &[(client_id.to_owned(), String::new())]).await?;
    tx.commit().await?;
    verify_stopped(state, client_id).await
}

/// Persistence stays off: the clients' disks proved unchanged once more.
async fn confirm_stopped(
    pool: &SqlitePool,
    clients: &[(String, String)],
) -> Result<(), GroupError> {
    if clients.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for (id, _) in clients {
        confirm_policy(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The error for a stored change that had to be taken back.
fn undone_or_not(undone: Result<(), GroupError>, blocked: Vec<Blocked>) -> GroupError {
    match undone {
        Ok(()) => GroupError::SavedChanges(blocked),
        Err(error) => {
            tracing::error!(
                clients = %sentences(&blocked),
                "COULD NOT TAKE BACK a change that may cost saved changes; persistence returns before anything is deleted: {error}"
            );
            GroupError::NotUndone(blocked)
        }
    }
}

/// Turn persistence back on in the transaction that takes a change back.
async fn restore_persistence(
    tx: &mut Transaction<'_, Sqlite>,
    clients: &[(String, String)],
) -> Result<(), sqlx::Error> {
    for (id, _) in clients {
        restore_unverified_policy(&mut **tx, Some(id)).await?;
    }
    Ok(())
}

/// Save a group. Turning its persistence off also turns it off for its
/// members. That, and taking game disks away, is refused while a member would
/// lose saved changes.
///
/// The caller holds the fleet-wide mutation lock and runs in a task that a
/// dropped request cannot cancel.
pub async fn update(
    state: &AppState,
    id: &str,
    input: GroupInput,
) -> Result<GroupView, GroupError> {
    let pool = &state.db_pool;
    let group = validate(input)?;
    ensure_assignable_image(pool, &group).await?;
    restore_unverified_policy(pool, None).await?;
    let mut tx = pool.begin().await?;
    ensure_no_conflicts(&mut tx, &group, Some(id)).await?;
    let previous = stored_group(&mut tx, id).await?;
    let loss = update_loss(&mut tx, id, &group).await?;
    let members = match &loss {
        Some(loss) => persistent_clients(&mut tx, Some(id), None, loss).await?,
        None => Vec::new(),
    };
    tx.rollback().await?;

    let Some(loss) = loss else {
        store_update(pool, id, &group, &[]).await?;
        return view(pool, id).await;
    };
    let refused = blocked(state, &members, &loss).await;
    if !refused.is_empty() {
        return Err(GroupError::SavedChanges(refused));
    }
    let stopping = match loss {
        Loss::Persistence => members.as_slice(),
        Loss::GameDisks { .. } => &[],
    };
    store_update(pool, id, &group, stopping).await?;
    // Members could still log in and write until now.
    let changed = blocked(state, &members, &loss).await;
    if !changed.is_empty() {
        let undone = undo_update(pool, id, &previous, stopping).await;
        return Err(undone_or_not(undone, changed));
    }
    confirm_stopped(pool, stopping).await?;
    view(pool, id).await
}

/// What members may lose when the group is saved as `group`.
async fn update_loss(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    group: &ValidGroup,
) -> Result<Option<Loss>, GroupError> {
    let Some((keeps, games)) = group_policy(tx, id).await? else {
        return Ok(None);
    };
    if keeps && !group.keep_writeback {
        return Ok(Some(Loss::Persistence));
    }
    let new_games = Loss::GameDisks {
        use_game_disk: group.use_game_disk,
        selected: group.game_disks.iter().cloned().collect(),
    };
    Ok((games != new_games).then_some(new_games))
}

/// Whether a group keeps changes, and its game disks; `None` for no such group.
async fn group_policy(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
) -> Result<Option<(bool, Loss)>, GroupError> {
    let policy: Option<(bool, bool)> =
        sqlx::query_as("SELECT keep_writeback, use_game_disk FROM client_groups WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((keeps, use_game_disk)) = policy else {
        return Ok(None);
    };
    let selected = sqlx::query_scalar(
        "SELECT master_dataset FROM client_group_game_disks WHERE group_id = ? ORDER BY master_dataset",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(Some((
        keeps,
        Loss::GameDisks {
            use_game_disk,
            selected,
        },
    )))
}

async fn store_update(
    pool: &SqlitePool,
    id: &str,
    group: &ValidGroup,
    stopping: &[(String, String)],
) -> Result<(), GroupError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    ensure_no_conflicts(&mut tx, group, Some(id)).await?;
    disable_persistence(&mut tx, stopping).await?;
    write_group(&mut tx, id, group, false).await?;
    tx.commit().await?;
    Ok(())
}

/// Take a group edit back. The fleet-wide lock is still held, so nothing else
/// can have changed since.
async fn undo_update(
    pool: &SqlitePool,
    id: &str,
    previous: &ValidGroup,
    stopping: &[(String, String)],
) -> Result<(), GroupError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    restore_persistence(&mut tx, stopping).await?;
    write_group(&mut tx, id, previous, false).await?;
    tx.commit().await?;
    Ok(())
}

/// A group as it is stored now.
async fn stored_group(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
) -> Result<ValidGroup, GroupError> {
    let row = sqlx::query(
        "SELECT name, master, snapshot, ip_start, ip_end, keep_writeback, use_game_disk FROM client_groups WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(GroupError::NotFound("Group"))?;
    let game_disks: Vec<String> =
        sqlx::query_scalar("SELECT master_dataset FROM client_group_game_disks WHERE group_id = ?")
            .bind(id)
            .fetch_all(&mut **tx)
            .await?;
    let ip_start: Option<String> = row.try_get("ip_start")?;
    let ip_end: Option<String> = row.try_get("ip_end")?;
    Ok(ValidGroup {
        name: row.try_get("name")?,
        master: row.try_get("master")?,
        snapshot: row.try_get("snapshot")?,
        range: stored_range(ip_start.as_deref(), ip_end.as_deref()),
        keep_writeback: row.try_get("keep_writeback")?,
        use_game_disk: row.try_get("use_game_disk")?,
        game_disks: game_disks.into_iter().collect(),
    })
}

/// Deletes a group. Its members stay as they are and become ungrouped.
/// The default group is kept: enrollment places new clients in it.
pub async fn delete(pool: &SqlitePool, id: &str) -> Result<(), GroupError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let is_default: Option<bool> =
        sqlx::query_scalar("SELECT is_default FROM client_groups WHERE id=?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if is_default == Some(true) {
        return Err(GroupError::Conflict(
            "The default group cannot be deleted; newly enrolled clients join it".into(),
        ));
    }
    sqlx::query("UPDATE clients SET group_id=NULL WHERE group_id=?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let deleted = sqlx::query("DELETE FROM client_groups WHERE id=?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(GroupError::NotFound("Group"));
    }
    tx.commit().await?;
    Ok(())
}

/// Moves a client into a group, or out of any group with `None`.
///
/// `follow_group_image` says whether the member boots the group's image
/// (`true`) or keeps an image of its own. Only the membership is stored here;
/// the group's settings reach the client through [`member_defaults`].
///
/// A persistent client with a disk is refused by a group that does not keep
/// changes, or that may take its game disks away; [`join_group`] first checks
/// whether the disks have any.
pub async fn set_client_group(
    pool: &SqlitePool,
    client_id: &str,
    group_id: Option<&str>,
    follow_group_image: bool,
) -> Result<(), GroupError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some((clients, _)) = clients_at_risk(&mut tx, client_id, group_id).await? {
        if !clients.is_empty() {
            return Err(GroupError::Conflict(
                "The client may have saved changes that this group does not keep".into(),
            ));
        }
    }
    write_membership(&mut tx, client_id, group_id, follow_group_image).await?;
    tx.commit().await?;
    Ok(())
}

/// [`set_client_group`] for a client that may have a disk. Joining a group that
/// does not keep changes turns off the client's persistence together with the
/// membership, and is refused when the client has saved changes.
///
/// Same preconditions as [`blocked`]. Runs in a task that a dropped request
/// cannot cancel.
pub async fn join_group(
    state: &AppState,
    client_id: &str,
    group_id: Option<&str>,
    follow_group_image: bool,
) -> Result<(), GroupError> {
    let pool = &state.db_pool;
    restore_unverified_policy(pool, Some(client_id)).await?;
    let mut tx = pool.begin().await?;
    let at_risk = clients_at_risk(&mut tx, client_id, group_id).await?;
    let previous: Option<(Option<String>, bool)> =
        sqlx::query_as("SELECT group_id, follow_group_image FROM clients WHERE id = ?")
            .bind(client_id)
            .fetch_optional(&mut *tx)
            .await?;
    tx.rollback().await?;
    let (Some((previous_group, followed)), (clients, loss)) = (
        previous,
        at_risk.unwrap_or_else(|| (Vec::new(), Loss::Persistence)),
    ) else {
        return Err(GroupError::NotFound("Client"));
    };
    let refused = blocked(state, &clients, &loss).await;
    if !refused.is_empty() {
        return Err(GroupError::SavedChanges(refused));
    }
    let stopping = match loss {
        Loss::Persistence => clients.as_slice(),
        Loss::GameDisks { .. } => &[],
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    disable_persistence(&mut tx, stopping).await?;
    write_membership(&mut tx, client_id, group_id, follow_group_image).await?;
    tx.commit().await?;
    // The client could still log in and write until now.
    let changed = blocked(state, &clients, &loss).await;
    if !changed.is_empty() {
        let undone = async {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            restore_persistence(&mut tx, stopping).await?;
            write_membership(&mut tx, client_id, previous_group.as_deref(), followed).await?;
            tx.commit().await?;
            Ok(())
        }
        .await;
        return Err(undone_or_not(undone, changed));
    }
    confirm_stopped(pool, stopping).await
}

/// Clients as `(id, name)` and what they may lose.
type AtRisk = (Vec<(String, String)>, Loss);

/// What a persistent client may lose by newly joining a group: everything when
/// the group does not keep changes, else the game disks it does not select.
async fn clients_at_risk(
    tx: &mut Transaction<'_, Sqlite>,
    client_id: &str,
    group_id: Option<&str>,
) -> Result<Option<AtRisk>, GroupError> {
    let Some(group_id) = group_id else {
        return Ok(None);
    };
    let (keeps, games) = group_policy(tx, group_id)
        .await?
        .ok_or(GroupError::NotFound("Group"))?;
    let current: Option<Option<String>> =
        sqlx::query_scalar("SELECT group_id FROM clients WHERE id=?")
            .bind(client_id)
            .fetch_optional(&mut **tx)
            .await?;
    if current.flatten().as_deref() == Some(group_id) {
        return Ok(None);
    }
    let loss = if keeps { games } else { Loss::Persistence };
    let clients = persistent_clients(tx, None, Some(client_id), &loss).await?;
    Ok(Some((clients, loss)))
}

async fn write_membership(
    tx: &mut Transaction<'_, Sqlite>,
    client_id: &str,
    group_id: Option<&str>,
    follow_group_image: bool,
) -> Result<(), GroupError> {
    let updated = sqlx::query("UPDATE clients SET group_id=?, follow_group_image=? WHERE id=?")
        .bind(group_id)
        .bind(follow_group_image)
        .bind(client_id)
        .execute(&mut **tx)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(GroupError::NotFound("Client"));
    }
    Ok(())
}

/// Keeps a member on the image it has now instead of its group's. Every other
/// group setting still applies. Does nothing for a client without a group.
pub async fn keep_own_image(pool: &SqlitePool, client_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE clients SET follow_group_image=0 WHERE id=? AND group_id IS NOT NULL")
        .bind(client_id)
        .execute(pool)
        .await
        .map(|_| ())
}

/// The settings a member takes from its group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDefaults {
    pub group_name: String,
    /// The group's image and snapshot (the latest one when the group names
    /// none; for a default group without an image, the default image),
    /// unless there is none or the member keeps an image of its own.
    pub image: Option<(String, String)>,
    pub keep_writeback: bool,
    pub use_game_disk: bool,
    pub game_disks: Vec<String>,
    /// A free address in the group's range, when the member's own address
    /// lies outside that range.
    pub ip: Option<String>,
    /// The member's address lies outside the range and the range is full.
    pub range_full: bool,
}

/// What `client_id` should take from its group; `None` when ungrouped.
///
/// The free address is only a proposal unless the caller holds
/// `ClientMutationLocks::lock_client_and_addresses`.
pub async fn member_defaults(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<Option<MemberDefaults>, GroupError> {
    let Some(row) = sqlx::query(
        "SELECT c.ip, c.follow_group_image, g.id, g.name, g.is_default, g.master, g.snapshot, g.ip_start, g.ip_end, g.keep_writeback, g.use_game_disk FROM clients c JOIN client_groups g ON g.id = c.group_id WHERE c.id = ?",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let group_id: String = row.try_get("id")?;
    let game_disks: Vec<String> = sqlx::query_scalar(
        "SELECT master_dataset FROM client_group_game_disks WHERE group_id=? ORDER BY master_dataset",
    )
    .bind(&group_id)
    .fetch_all(pool)
    .await?;

    let ip_start: Option<String> = row.try_get("ip_start")?;
    let ip_end: Option<String> = row.try_get("ip_end")?;
    let own_ip: String = row.try_get("ip")?;
    let mut ip = None;
    let mut range_full = false;
    if let Some(range) = stored_range(ip_start.as_deref(), ip_end.as_deref()) {
        let inside = own_ip
            .parse::<Ipv4Addr>()
            .is_ok_and(|own| range.0 <= own && own <= range.1);
        if !inside {
            let used: HashSet<Ipv4Addr> = sqlx::query_scalar::<_, String>("SELECT ip FROM clients")
                .fetch_all(pool)
                .await?
                .iter()
                .filter_map(|ip| ip.parse().ok())
                .collect();
            ip = next_free_ip(range, &used).map(|ip| ip.to_string());
            range_full = ip.is_none();
        }
    }

    let master: Option<String> = row.try_get("master")?;
    let snapshot: Option<String> = row.try_get("snapshot")?;
    let follows: bool = row.try_get("follow_group_image")?;
    let image = match (master, snapshot) {
        (Some(master), Some(snapshot)) => Some((master, snapshot)),
        (Some(master), None) => newest_snapshot(pool, &master)
            .await?
            .map(|snapshot| (master, snapshot)),
        (None, _) if row.try_get::<bool, _>("is_default")? => default_image(pool).await?,
        (None, _) => None,
    };
    Ok(Some(MemberDefaults {
        group_name: row.try_get("name")?,
        image: image.filter(|_| follows),
        keep_writeback: row.try_get("keep_writeback")?,
        use_game_disk: row.try_get("use_game_disk")?,
        game_disks,
        ip,
        range_full,
    }))
}

/// The default image and its newest snapshot, when a default image with at
/// least one snapshot is published.
pub async fn default_image(pool: &SqlitePool) -> Result<Option<(String, String)>, sqlx::Error> {
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM images WHERE is_default = 1 AND kind != 'snapshot'")
            .fetch_optional(pool)
            .await?;
    let Some(name) = name else { return Ok(None) };
    Ok(newest_snapshot(pool, &name)
        .await?
        .map(|snapshot| (name, snapshot)))
}

/// The newest published snapshot of `image`, as `<image>@<label>`. Snapshots
/// Super sessions keep for their own recovery are never offered.
async fn newest_snapshot(pool: &SqlitePool, image: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT m.name || '@' || s.name FROM images m
         JOIN images s ON s.parent_id = m.id AND s.kind = 'snapshot'
         WHERE m.name = ? AND m.kind != 'snapshot' AND s.status = 'ready'
           AND s.name NOT LIKE 'super-%' AND s.name NOT LIKE 'pre-super-%'
         ORDER BY s.created_at DESC, s.id DESC LIMIT 1",
    )
    .bind(image)
    .fetch_optional(pool)
    .await
}

/// How a member's group treats a new snapshot of `image`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotReach {
    /// The group follows the latest snapshot, so it takes the new one.
    Latest,
    /// The group names a snapshot and stays on it until it is changed.
    Fixed,
    /// The group boots another image.
    OtherImage,
}

/// What publishing a new snapshot of an image means for groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotRollout {
    /// The publishing client's group, when that group decides its image.
    pub group: Option<MemberGroup>,
    /// Groups that take the new snapshot at their members' next boot.
    pub latest_groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberGroup {
    pub name: String,
    pub reach: SnapshotReach,
}

/// Who a new snapshot of `image`, published from `client_id`, would reach.
pub async fn snapshot_rollout(
    pool: &SqlitePool,
    client_id: &str,
    image: &str,
) -> Result<SnapshotRollout, sqlx::Error> {
    let default = default_image(pool).await?.map(|(name, _)| name);
    let own: Option<String> =
        sqlx::query_scalar("SELECT group_id FROM clients WHERE id = ? AND follow_group_image = 1")
            .bind(client_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    let mut rollout = SnapshotRollout {
        group: None,
        latest_groups: Vec::new(),
    };
    for row in sqlx::query(
        "SELECT id, name, is_default, master, snapshot FROM client_groups ORDER BY name COLLATE NOCASE",
    )
    .fetch_all(pool)
    .await?
    {
        let master: Option<String> = row.try_get("master")?;
        let fixed = row.try_get::<Option<String>, _>("snapshot")?.is_some();
        // A default group without an image follows the default image.
        let boots = match &master {
            Some(master) => Some(master.as_str()),
            None if row.try_get::<bool, _>("is_default")? => default.as_deref(),
            None => None,
        };
        let Some(boots) = boots else { continue };
        let reach = if boots != image {
            SnapshotReach::OtherImage
        } else if fixed {
            SnapshotReach::Fixed
        } else {
            SnapshotReach::Latest
        };
        let name: String = row.try_get("name")?;
        if reach == SnapshotReach::Latest {
            rollout.latest_groups.push(name.clone());
        }
        if own.as_deref() == Some(row.try_get::<String, _>("id")?.as_str()) {
            rollout.group = Some(MemberGroup { name, reach });
        }
    }
    Ok(rollout)
}

/// Moves the fixed snapshot of `client_id`'s group to the one the client now
/// boots. Returns the group's name, or `None` when the client does not follow
/// a group with a fixed snapshot of the same image.
pub async fn use_client_snapshot_for_group(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE client_groups SET snapshot = c.snapshot, updated_at = ?
         FROM clients c
         WHERE c.id = ? AND c.follow_group_image = 1 AND c.snapshot IS NOT NULL
           AND client_groups.id = c.group_id AND client_groups.master = c.master
           AND client_groups.snapshot IS NOT NULL
         RETURNING name",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(client_id)
    .fetch_optional(pool)
    .await
}

/// The group newly enrolled clients join, if one is marked default.
pub async fn default_group_id(pool: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM client_groups WHERE is_default = 1")
        .fetch_optional(pool)
        .await
}

#[cfg(test)]
mod default_group_tests {
    use super::*;

    #[tokio::test]
    async fn an_image_prepared_for_a_member_is_not_replaced_by_the_group() {
        let pool = crate::test_support::migrated_memory_pool().await;
        let id = default_group_id(&pool).await.unwrap().unwrap();
        sqlx::raw_sql(
            "UPDATE client_groups SET master='g', snapshot='g@v1' WHERE is_default=1;
             INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
             VALUES ('a', 'A', '02:00:00:00:00:01', '192.0.2.10', 'own', 1, '', ''),
                    ('b', 'B', '02:00:00:00:00:02', '192.0.2.11', 'own', 1, '', '');",
        )
        .execute(&pool)
        .await
        .unwrap();
        for client in ["a", "b"] {
            set_client_group(&pool, client, Some(&id), true)
                .await
                .unwrap();
        }
        keep_own_image(&pool, "a").await.unwrap();

        let own = member_defaults(&pool, "a").await.unwrap().unwrap();
        assert_eq!(own.image, None);
        assert_eq!(own.group_name, "Default");
        let other = member_defaults(&pool, "b").await.unwrap().unwrap();
        assert_eq!(other.image, Some(("g".into(), "g@v1".into())));
    }

    #[tokio::test]
    async fn the_migrated_default_group_follows_the_default_image_and_is_kept() {
        let pool = crate::test_support::migrated_memory_pool().await;
        let id = default_group_id(&pool)
            .await
            .unwrap()
            .expect("default group");
        let groups = list(&pool).await.unwrap();
        let group = groups.iter().find(|group| group.id == id).unwrap();
        assert_eq!(group.name, "Default");
        assert!(group.is_default && group.keep_writeback && group.master.is_none());

        sqlx::raw_sql(
            "INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, is_default, created_at, updated_at)
             VALUES ('m', 'pool/m', 'master', 'linux', 1, '/dev/zvol/pool/m', 'raw', 'ready', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at)
             VALUES ('old', 'v1', 'snapshot', 'linux', 1, '/dev/zvol/pool/m', 'raw', 'ready', 'm', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('new', 'v2', 'snapshot', 'linux', 1, '/dev/zvol/pool/m', 'raw', 'ready', 'm', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
             INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
             VALUES ('c', 'PC', '02:00:00:00:00:01', '192.0.2.10', 'pending', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        )
        .execute(&pool)
        .await
        .unwrap();
        set_client_group(&pool, "c", Some(&id), true).await.unwrap();
        let defaults = member_defaults(&pool, "c").await.unwrap().unwrap();
        assert_eq!(
            defaults.image,
            Some(("pool/m".to_owned(), "pool/m@v2".to_owned()))
        );

        assert!(matches!(
            delete(&pool, &id).await,
            Err(GroupError::Conflict(_))
        ));
        assert!(default_group_id(&pool).await.unwrap().is_some());
    }

    const IMAGES: &str = "
        INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, is_default, created_at, updated_at)
        VALUES ('m', 'win', 'master', 'windows', 1, '', 'raw', 'ready', 1, '', ''),
               ('o', 'other', 'master', 'windows', 1, '', 'raw', 'ready', 0, '', '');
        INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at)
        VALUES ('s1', 'v1', 'snapshot', 'windows', 1, '', 'raw', 'ready', 'm', '2026-01-01T00:00:00Z', ''),
               ('s2', 'v2', 'snapshot', 'windows', 1, '', 'raw', 'ready', 'm', '2026-01-02T00:00:00Z', ''),
               ('o1', 'v1', 'snapshot', 'windows', 1, '', 'raw', 'ready', 'o', '2026-01-01T00:00:00Z', ''),
               ('x1', 'super-base-1', 'snapshot', 'windows', 1, '', 'raw', 'ready', 'm', '2026-01-03T00:00:00Z', ''),
               ('x2', 'pre-super-1', 'snapshot', 'windows', 1, '', 'raw', 'ready', 'm', '2026-01-04T00:00:00Z', ''),
               ('x3', 'half-made', 'snapshot', 'windows', 1, '', 'raw', 'creating', 'm', '2026-01-05T00:00:00Z', '');
        INSERT INTO clients (id, name, mac, ip, master, snapshot, enabled, created_at, updated_at)
        VALUES ('c', 'PC', '02:00:00:00:00:01', '192.0.2.10', 'win', 'win@v2', 1, '', '');";

    fn input(name: &str, master: &str, snapshot: Option<&str>) -> GroupInput {
        GroupInput {
            name: name.into(),
            master: Some(master.into()),
            snapshot: snapshot.map(Into::into),
            ..GroupInput::default()
        }
    }

    #[tokio::test]
    async fn a_group_without_a_snapshot_follows_the_latest_published_one() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::raw_sql(IMAGES).execute(&pool).await.unwrap();
        let group = create(&pool, input("Lab", "win", None)).await.unwrap();
        assert_eq!(group.latest_snapshot.as_deref(), Some("win@v2"));
        set_client_group(&pool, "c", Some(&group.id), true)
            .await
            .unwrap();

        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at) VALUES ('s3', 'v3', 'snapshot', 'windows', 1, '', 'raw', 'ready', 'm', '2026-02-01T00:00:00Z', '')")
            .execute(&pool)
            .await
            .unwrap();
        let defaults = member_defaults(&pool, "c").await.unwrap().unwrap();
        assert_eq!(defaults.image, Some(("win".into(), "win@v3".into())));
    }

    #[tokio::test]
    async fn only_a_followed_fixed_snapshot_of_the_same_image_is_moved() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::raw_sql(IMAGES).execute(&pool).await.unwrap();
        let fixed = create(&pool, input("Fixed", "win", Some("win@v1")))
            .await
            .unwrap();
        let latest = create(&pool, input("Latest", "win", None)).await.unwrap();
        let other = create(&pool, input("Other", "other", None)).await.unwrap();
        let default = default_group_id(&pool).await.unwrap().unwrap();

        // (group, follows it) -> what a save means, and what may be moved.
        for (group, follows, reach, moved) in [
            (&fixed.id, false, None, None),
            (&latest.id, true, Some(SnapshotReach::Latest), None),
            (&other.id, true, Some(SnapshotReach::OtherImage), None),
            (&default, true, Some(SnapshotReach::Latest), None),
            (&fixed.id, true, Some(SnapshotReach::Fixed), Some("Fixed")),
        ] {
            set_client_group(&pool, "c", Some(group), follows)
                .await
                .unwrap();
            let rollout = snapshot_rollout(&pool, "c", "win").await.unwrap();
            assert_eq!(rollout.group.map(|group| group.reach), reach);
            assert_eq!(rollout.latest_groups, ["Default", "Latest"]);
            assert_eq!(
                use_client_snapshot_for_group(&pool, "c")
                    .await
                    .unwrap()
                    .as_deref(),
                moved
            );
        }
        assert_eq!(
            view(&pool, &fixed.id).await.unwrap().snapshot.as_deref(),
            Some("win@v2")
        );
    }
}
