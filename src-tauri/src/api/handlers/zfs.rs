use crate::infrastructure::command::{run_command_async, run_command_output_no_sudo_async};
use crate::persistence::repositories::client;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::state::AppState;

/// `org.diskless:type` values accepted when creating a dataset from the UI.
const USAGE_TYPES: [&str; 4] = ["image", "writeback", "game", "game_disk"];

/// Columns read by [`list_datasets`]; parsed by [`parse_managed_datasets`].
const DATASET_COLUMNS: &str = "name,used,avail,refer,mountpoint,origin,org.diskless:type";

#[derive(Debug, Serialize, Deserialize)]
pub struct ZpoolStats {
    pub name: String,
    pub size: String,
    pub allocated: String,
    pub free: String,
    pub health: String,
}

#[derive(Debug, Deserialize)]
pub struct DatasetQuery {
    zpool: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dataset {
    pub name: String,
    pub used: String,
    pub available: String,
    pub referenced: String,
    pub mountpoint: String,
    pub disk_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateDatasetRequest {
    pub zpool: String,
    pub name: String,
    pub usage_type: String,
    pub size: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteDatasetRequest {
    pub recursive: bool,
}

/// List imported pool names. An unavailable `zpool` yields an empty list.
pub async fn list_zpools(State(_state): State<AppState>) -> Result<Json<Vec<String>>, StatusCode> {
    match run_command_output_no_sudo_async(["zpool", "list", "-H", "-o", "name"]).await {
        Ok(content) => Ok(Json(
            content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
        )),
        Err(error) => {
            tracing::warn!(%error, "Failed to list ZFS pools");
            Ok(Json(vec![]))
        }
    }
}

/// Report size and health for each imported pool. An unavailable `zpool`
/// yields an empty list.
pub async fn get_zpool_stats(
    State(_state): State<AppState>,
) -> Result<Json<Vec<ZpoolStats>>, StatusCode> {
    match run_command_output_no_sudo_async([
        "zpool",
        "list",
        "-H",
        "-o",
        "name,size,alloc,free,health",
    ])
    .await
    {
        Ok(content) => Ok(Json(parse_zpool_stats(&content))),
        Err(error) => {
            tracing::warn!(%error, "Failed to read ZFS pool statistics");
            Ok(Json(vec![]))
        }
    }
}

fn parse_zpool_stats(content: &str) -> Vec<ZpoolStats> {
    content
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some(ZpoolStats {
                name: parts.next()?.to_string(),
                size: parts.next()?.to_string(),
                allocated: parts.next()?.to_string(),
                free: parts.next()?.to_string(),
                health: parts.next()?.to_string(),
            })
        })
        .collect()
}

/// List the top-level managed disks in `zpool`.
///
/// Reads every property in a single `zfs list` call. Returns 400 for an
/// invalid pool name and an empty list when the pool cannot be listed.
pub async fn list_datasets(
    Query(params): Query<DatasetQuery>,
) -> Result<Json<Vec<Dataset>>, StatusCode> {
    crate::validation::validate_pool_name(&params.zpool).map_err(|_| StatusCode::BAD_REQUEST)?;
    match run_command_output_no_sudo_async([
        "zfs",
        "list",
        "-H",
        "-o",
        DATASET_COLUMNS,
        "-r",
        &params.zpool,
    ])
    .await
    {
        Ok(content) => Ok(Json(parse_managed_datasets(&content))),
        Err(error) => {
            tracing::warn!(pool = %params.zpool, %error, "Failed to list ZFS datasets");
            Ok(Json(vec![]))
        }
    }
}

/// Parse tab-separated [`DATASET_COLUMNS`] output into managed disks,
/// dropping any disk whose ancestor is itself a listed managed disk.
fn parse_managed_datasets(content: &str) -> Vec<Dataset> {
    let mut datasets: Vec<Dataset> = content
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 6 || !should_include_managed_disk(parts[0], parts[5]) {
                return None;
            }
            // `-` (or `none`) is the zfs placeholder for an unset property.
            let disk_type = parts
                .get(6)
                .map(|value| value.trim())
                .filter(|value| {
                    !value.is_empty() && *value != "-" && !value.eq_ignore_ascii_case("none")
                })
                .map(str::to_string);
            Some(Dataset {
                name: parts[0].to_string(),
                used: parts[1].to_string(),
                available: parts[2].to_string(),
                referenced: parts[3].to_string(),
                mountpoint: parts[4].to_string(),
                disk_type,
            })
        })
        .collect();

    let names: HashSet<String> = datasets.iter().map(|d| d.name.clone()).collect();
    datasets.retain(|dataset| {
        !dataset
            .name
            .match_indices('/')
            .any(|(index, _)| names.contains(&dataset.name[..index]))
    });
    datasets
}

fn should_include_managed_disk(name: &str, origin: &str) -> bool {
    let origin = origin.trim();
    name.contains('-') && (origin.is_empty() || origin == "-")
}

pub async fn create_dataset(
    Extension(claims): Extension<crate::types::Claims>,
    Json(request): Json<CreateDatasetRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    // Creating datasets runs as root under the server account.
    if !claims.is_admin() {
        return Err(StatusCode::FORBIDDEN);
    }
    crate::validation::validate_pool_name(&request.zpool).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !USAGE_TYPES.contains(&request.usage_type.as_str()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let is_game_disk = request.usage_type == "game" || request.usage_type == "game_disk";
    // Strip a pre-existing `-games` suffix so retries and explicit names
    // never double it (`steam-games` stays `steam-games`).
    let base_name = request.name.trim();
    let base_name = if is_game_disk {
        base_name.strip_suffix("-games").unwrap_or(base_name)
    } else {
        base_name
    };
    let dataset_name = if is_game_disk {
        format!("{}/games/{}-games", request.zpool, base_name)
    } else {
        format!("{}/{}", request.zpool, base_name)
    };
    crate::validation::validate_dataset_name(&dataset_name).map_err(|_| StatusCode::BAD_REQUEST)?;

    let size = request
        .size
        .as_deref()
        .map(str::trim)
        .filter(|size| !size.is_empty());
    // Validate before creating anything so a 400 leaves no parent dataset
    // behind as a side effect.
    if is_game_disk && size.is_none() {
        tracing::error!("Game disks require a size");
        return Err(StatusCode::BAD_REQUEST);
    }

    if is_game_disk {
        // `-p` succeeds when the parent already exists.
        let games_parent = format!("{}/games", request.zpool);
        run_command_async([
            "zfs",
            "create",
            "-p",
            "-o",
            "org.diskless:type=games",
            &games_parent,
        ])
        .await
        .map_err(|error| {
            tracing::error!(dataset = %games_parent, %error, "Failed to create game disk parent");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    }

    let mut create: Vec<String> = ["zfs", "create"].map(String::from).to_vec();
    match (is_game_disk, size) {
        (true, Some(size)) => create.extend(["-V".to_string(), size.to_string()]),
        (false, Some(size)) => create.extend(["-o".to_string(), format!("quota={size}")]),
        _ => {}
    }
    create.push(dataset_name.clone());
    run_command_async(&create).await.map_err(|error| {
        tracing::error!(dataset = %dataset_name, %error, "Failed to create dataset");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    // The dataset exists now, so property failures are reported to the
    // caller as warnings instead of failing a create that cannot be retried.
    let mut properties = vec![format!("org.diskless:type={}", request.usage_type)];
    if request.usage_type == "image" {
        properties.push("compression=lz4".to_string());
    }
    let mut warnings = Vec::new();
    for property in properties {
        if let Err(error) = run_command_async(["zfs", "set", &property, &dataset_name]).await {
            tracing::error!(dataset = %dataset_name, %property, %error, "Failed to set dataset property");
            warnings.push(format!("Could not set {property}"));
        }
    }

    Ok(Json(serde_json::json!({
        "success": true,
        "dataset": dataset_name,
        "message": format!("Dataset {} created successfully", dataset_name),
        "warnings": warnings,
    })))
}

pub async fn delete_dataset(
    State(state): State<AppState>,
    Path(dataset): Path<String>,
    Json(request): Json<DeleteDatasetRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    // Only datasets this server manages may be destroyed. The pool root, the
    // OS datasets and anything outside the configured pool are refused.
    let pool_name = crate::config::get_zpool_name(&state.config);
    if crate::validation::validate_managed_dataset(&dataset, &pool_name).is_err() {
        tracing::error!(dataset = %dataset, pool = %pool_name, "refused to destroy an unmanaged dataset");
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "success": false,
                "dataset": dataset,
                "message": format!("Dataset {} is not managed by this server", dataset),
            })),
        );
    }
    // Game masters must not be destroyed while clients depend on them:
    // per-client clones would be left pointing at a dead zvol, breaking
    // every opted-in target until manual targetcli cleanup. This applies
    // to recursive deletes too: remove the clients' selections (or the
    // clients) first.
    //
    // The check fails closed: if dependents cannot be listed, nothing is
    // destroyed.
    {
        let mut dependents = match game_disk_dependents(&state, &dataset).await {
            Ok(dependents) => dependents,
            Err(error) => {
                tracing::error!(dataset = %dataset, error = %format!("{error:#}"), "Failed to check game disk dependents");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "success": false,
                        "dataset": dataset,
                        "message": "Could not verify that no client depends on this dataset; nothing was deleted",
                    })),
                );
            }
        };
        dependents.sort();
        dependents.dedup();
        if !dependents.is_empty() {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "success": false,
                    "dataset": dataset,
                    "dependents": dependents,
                    "message": format!(
                        "Dataset {} is used by game selections of clients: {}. Remove the selections or delete the clients first.",
                        dataset,
                        dependents.join(", ")
                    )
                })),
            );
        }
    }

    let guard = state.application.images.lock_master_mutations().await;
    match state
        .application
        .images
        .super_reserves_dataset(&dataset)
        .await
    {
        Ok(false) => {}
        Ok(true) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"message": "Dataset is reserved for Super Client"})),
            );
        }
        Err(error) => {
            tracing::error!(%error, "Failed to check Super Client dataset reservation");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"message": "Could not check dataset reservation"})),
            );
        }
    }

    let mut cmd = std::process::Command::new("sudo");
    cmd.args(["-n", "zfs", "destroy"]);

    if request.recursive {
        cmd.arg("-r");
    }

    cmd.arg(&dataset);

    let output = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        cmd.output()
    })
    .await
    .map_err(std::io::Error::other)
    .and_then(|result| result);
    match output {
        Ok(output) if output.status.success() => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "message": format!("Dataset {} deleted successfully", dataset)
            })),
        ),
        Ok(output) => {
            let error = String::from_utf8_lossy(&output.stderr);
            tracing::error!("Failed to delete dataset {}: {}", dataset, error);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "success": false,
                    "message": format!("Failed to delete dataset {}: {}", dataset, error.trim())
                })),
            )
        }
        Err(e) => {
            tracing::error!("Failed to execute zfs destroy for {}: {}", dataset, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "success": false,
                    "message": format!("Failed to execute zfs destroy for {}: {}", dataset, e)
                })),
            )
        }
    }
}

/// Client IDs whose game clones or game selections reference `dataset`.
async fn game_disk_dependents(state: &AppState, dataset: &str) -> anyhow::Result<Vec<String>> {
    let storage = state.application.storage.clone();
    let clones = tokio::task::spawn_blocking(move || storage.list_game_clones()).await??;
    let mut dependents: Vec<String> = clones
        .into_iter()
        .filter(|clone| clone.master_dataset == dataset)
        .map(|clone| clone.client_id)
        .collect();
    dependents.extend(client::game_disk_dependents(&state.db_pool, dataset).await?);
    Ok(dependents)
}

/// List game master volumes with their per-client clones and selection
/// usage. Powers the client game-disk picker.
///
/// `GET /api/zfs/game-disks` returns
/// `{ disks: [{ dataset, disk_type, size_bytes, used_by, clones }] }`
/// where `used_by` is the sorted union of clone owners and selection
/// rows, and `clones` lists `{ client_id, clone_dataset }`.
pub async fn list_game_disks(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let storage = state.application.storage.clone();
    let (masters, clones, mut versions) = tokio::task::spawn_blocking(move || {
        let masters = storage.discover_game_masters()?;
        let versions = masters
            .iter()
            .map(|master| {
                Ok((
                    master.dataset.clone(),
                    storage.list_game_versions(&master.dataset)?,
                ))
            })
            .collect::<anyhow::Result<std::collections::HashMap<_, _>>>()?;
        Ok::<_, anyhow::Error>((masters, storage.list_game_clones()?, versions))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map_err(|error| {
        tracing::error!(error = %format!("{error:#}"), "Failed to list game disks");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let selections: Vec<(String, String)> = client::game_selection_rows(&state.db_pool)
        .await
        .map_err(|error| {
            tracing::error!("Failed to list game selections: {}", error);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let disks: Vec<serde_json::Value> = masters
        .into_iter()
        .map(|master| {
            let mut used_by: Vec<String> = clones
                .iter()
                .filter(|clone| clone.master_dataset == master.dataset)
                .map(|clone| clone.client_id.clone())
                .chain(
                    selections
                        .iter()
                        .filter(|(_, selected)| selected == &master.dataset)
                        .map(|(client_id, _)| client_id.clone()),
                )
                .collect();
            used_by.sort();
            used_by.dedup();
            let master_clones: Vec<serde_json::Value> = clones
                .iter()
                .filter(|clone| clone.master_dataset == master.dataset)
                .map(|clone| {
                    serde_json::json!({
                        "client_id": clone.client_id,
                        "clone_dataset": clone.clone_dataset,
                        "update_session": clone.update_session,
                    })
                })
                .collect();
            serde_json::json!({
                "dataset": master.dataset,
                "disk_type": master.disk_type,
                "size_bytes": master.size_bytes,
                "used_by": used_by,
                "clones": master_clones,
                "update_client_id": clones
                    .iter()
                    .find(|clone| clone.update_session && clone.master_dataset == master.dataset)
                    .map(|clone| clone.client_id.clone()),
                "versions": versions.remove(&master.dataset).unwrap_or_default(),
            })
        })
        .collect();

    Ok(Json(serde_json::json!({ "disks": disks })))
}

#[cfg(test)]
mod disk_listing_tests {
    use super::{parse_managed_datasets, parse_zpool_stats, should_include_managed_disk};

    #[test]
    fn managed_disks_come_from_one_listing_with_their_type() {
        let output = "diskless\t1G\t9G\t96K\t/diskless\t-\t-\n\
            diskless/image-disk\t1G\t9G\t1G\t-\t-\timage\n\
            diskless/image-disk/child-a\t1M\t9G\t1M\t-\t-\t-\n\
            diskless/PC001-disk\t1M\t9G\t1M\t-\tdiskless/image-disk@ready\t-\n\
            diskless/games\t5G\t9G\t96K\t-\t-\tgames\n\
            diskless/games/steam-games\t5G\t9G\t5G\t-\t-\tgame\n\
            diskless/plain-disk\t1M\t9G\t1M\t-\t-\tnone\n";

        let datasets = parse_managed_datasets(output);
        let summary: Vec<(&str, Option<&str>)> = datasets
            .iter()
            .map(|d| (d.name.as_str(), d.disk_type.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                ("diskless/image-disk", Some("image")),
                ("diskless/games/steam-games", Some("game")),
                ("diskless/plain-disk", None),
            ]
        );
        assert_eq!(datasets[0].used, "1G");
        assert_eq!(datasets[0].referenced, "1G");
    }

    #[test]
    fn zpool_stats_read_health_from_the_selected_column() {
        let stats = parse_zpool_stats("tank\t100G\t40G\t60G\tONLINE\nbroken\n");
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].name, "tank");
        assert_eq!(stats[0].free, "60G");
        assert_eq!(stats[0].health, "ONLINE");
    }

    #[test]
    fn client_snapshot_clones_are_not_managed_disks() {
        assert!(!should_include_managed_disk(
            "diskless/PC001-disk",
            "diskless/image-disk/windows11@ready"
        ));
    }

    #[test]
    fn independent_managed_disks_remain_visible() {
        assert!(should_include_managed_disk("diskless/image-disk", "-"));
    }
}
