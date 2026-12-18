import { apiRequest } from "../client";

export async function listDatasets(zpool) {
  return apiRequest(`/api/zfs/datasets?zpool=${encodeURIComponent(zpool)}`);
}

export async function createZfsDataset(req) {
  return apiRequest("/api/zfs/datasets", {
    method: "POST",
    body: JSON.stringify(req),
  });
}

export async function deleteZfsDataset(dataset, recursive = true) {
  return apiRequest(`/api/zfs/datasets/${dataset}`, {
    method: "DELETE",
    body: JSON.stringify({ recursive }),
  });
}

export async function listGameDisks() {
  return apiRequest("/api/zfs/game-disks");
}

export async function getZpoolList() {
  return apiRequest("/api/zfs/pools/stats");
}

export async function listZpools() {
  return apiRequest("/api/zfs/pools");
}

const gameDiskAction = (action, body) =>
  apiRequest(`/api/game-disks/${action}`, { method: "POST", body: JSON.stringify(body) });

/** Makes `clientId` the update machine of a game disk; it must be powered off. */
export const startGameDiskUpdate = (dataset, clientId) =>
  gameDiskAction("update", { dataset, client_id: clientId });

/** Publishes the open update as a new version that clients get at their next boot. */
export const saveGameDiskUpdate = (dataset, label) => gameDiskAction("save", { dataset, label });

export const discardGameDiskUpdate = (dataset) => gameDiskAction("discard", { dataset });

/** Makes an existing version the one clients boot. */
export const activateGameDiskVersion = (dataset, snapshot) =>
  gameDiskAction("activate", { dataset, snapshot });
