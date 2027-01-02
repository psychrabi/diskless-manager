import { apiRequest, apiUpload } from "../client";

export async function listImages() {
  return apiRequest("/api/images");
}

export async function listMasters({ includeDependencies = false } = {}) {
  return apiRequest(includeDependencies ? "/api/masters?include_dependencies=true" : "/api/masters");
}

/** Start an independent image copy (Phase 4C); returns the copy job. */
export async function copyImage(id, name) {
  return apiRequest(`/api/images/${encodeURIComponent(id)}/copy`, {
    method: "POST",
    body: JSON.stringify({ name: name || null }),
  });
}

/** Publish a copy of an image with Diskless Client added. */
export async function addClientTools(id, request) {
  return apiRequest(`/api/images/${encodeURIComponent(id)}/client-tools`, {
    method: "POST",
    body: JSON.stringify(request),
  });
}

/** Running and recently finished image copies. */
export async function listImageCopies() {
  return apiRequest("/api/images/copies");
}

export async function cancelImageCopy(jobId) {
  return apiRequest(
    `/api/images/copies/${encodeURIComponent(jobId)}/cancel`,
    { method: "POST" }
  );
}

export async function renameImage(id, newName) {
  return apiRequest(`/api/images/${id}/rename`, {
    method: "PUT",
    body: JSON.stringify({ new_name: newName }),
  });
}

export async function resizeImage(id, newSizeGb) {
  return apiRequest(`/api/images/${encodeURIComponent(id)}/resize`, {
    method: "POST",
    body: JSON.stringify({ new_size_gb: newSizeGb }),
  });
}

export async function createImage(request) {
  return apiRequest("/api/images", {
    method: "POST",
    body: JSON.stringify(request),
  });
}

export async function scanAndImportImages() {
  return apiRequest("/api/images/import-scan", { method: "POST" });
}

export async function deleteImage(id) {
  return apiRequest(`/api/images/${id}`, { method: "DELETE" });
}

export async function getStorageOrderedSnapshots(image) {
  return apiRequest(`/api/images/${encodeURIComponent(image)}/snapshots?storage_order=true`);
}

export async function getLatestImageSnapshot(id) {
  const snapshots = await apiRequest(`/api/images/${encodeURIComponent(id)}/snapshots?latest_only=true`);
  return snapshots[0]?.name ?? "";
}

export async function createSnapshot(sourceId, snapshotName) {
  return apiRequest(`/api/images/${encodeURIComponent(sourceId)}/snapshots`, {
    method: "POST",
    body: JSON.stringify({ snapshot_name: snapshotName }),
  });
}

export async function deleteSnapshot(masterName, snapshotName) {
  return apiRequest(
    `/api/images/${encodeURIComponent(masterName)}/snapshots/${encodeURIComponent(snapshotName)}`,
    {
      method: "DELETE",
    },
  );
}

export async function rollbackImageSnapshot(masterName, snapshotName, newerSnapshotNames = []) {
  return apiRequest(
    `/api/images/${encodeURIComponent(masterName)}/snapshots/${encodeURIComponent(snapshotName)}/rollback`,
    {
      method: "POST",
      body: JSON.stringify({
        prune_newer_snapshots: newerSnapshotNames.length > 0,
        expected_newer_snapshots: newerSnapshotNames,
      }),
    },
  );
}

export async function applySnapshot(masterName, snapshotName, newName) {
  return apiRequest(
    `/api/images/${encodeURIComponent(masterName)}/snapshots/${encodeURIComponent(snapshotName)}/apply`,
    {
      method: "POST",
      body: JSON.stringify({ new_name: newName }),
    },
  );
}

export async function setDefaultImage(masterName) {
  return apiRequest(
    `/api/images/${encodeURIComponent(masterName)}/set-default`,
    {
      method: "POST",
    },
  );
}

export async function getDriverReadiness(imageId) {
  return apiRequest(`/api/images/${encodeURIComponent(imageId)}/driver-readiness`);
}

export async function getImageHealth(imageId) {
  return apiRequest(`/api/images/${encodeURIComponent(imageId)}/health`);
}

export function getImageSshSettings(id, signal) {
  return apiRequest(`/api/images/${encodeURIComponent(id)}/ssh`, { signal });
}

export function saveImageSshSettings(id, settings) {
  return apiRequest(`/api/images/${encodeURIComponent(id)}/ssh`, {
    method: "PUT",
    body: JSON.stringify(settings),
  });
}

export function uploadImage({ name, osType, file }, onProgress) {
  const body = new FormData();
  body.append("name", name);
  body.append("os_type", osType);
  body.append("file", file);
  return apiUpload("/api/images/upload", body, { onProgress });
}
