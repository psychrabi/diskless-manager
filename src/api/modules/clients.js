import { apiRequest } from "../client";

export async function listClients() {
  return apiRequest("/api/clients");
}

export async function addClient(request) {
  return apiRequest("/api/clients", {
    method: "POST",
    body: JSON.stringify(request),
  });
}

export async function updateClient(id, request) {
  return apiRequest(`/api/clients/${id}`, {
    method: "PUT",
    body: JSON.stringify(request),
  });
}

export async function exitLegacySuper(id, snapshot) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/legacy-super/exit`, {
    method: "POST",
    body: JSON.stringify({ snapshot }),
  });
}

export function getSuperStatus(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/super/status`);
}

export function enterSuper(id, options) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/super/enter`, {
    method: "POST",
    body: JSON.stringify(options),
  });
}

/** `updateGroup` also moves the client's group to the saved snapshot. */
export function saveSuper(id, snapshotName, updateGroup = false) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/super/save`, {
    method: "POST",
    ...(snapshotName === undefined && !updateGroup ? {} : {
      body: JSON.stringify({
        snapshot_name: snapshotName,
        ...(updateGroup && { update_group: true }),
      }),
    }),
  });
}

export function discardSuper(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/super/discard`, { method: "POST" });
}

export async function deleteClient(id) {
  return apiRequest(`/api/clients/${id}`, {
    method: "DELETE",
  });
}

export async function deleteClientWriteback(id) {
  return apiRequest(`/api/clients/${id}/writeback/delete`, { method: "POST" });
}

export async function getClientPersonalization(id) {
  return apiRequest(`/api/clients/${id}/windows-personalization`);
}

/**
 * Store the per-client Windows personalization plan. An empty plan clears it.
 */
export async function saveClientPersonalization(id, plan) {
  return apiRequest(`/api/clients/${id}/windows-personalization`, {
    method: "PUT",
    body: JSON.stringify(plan),
  });
}

export async function clearClientPersonalization(id) {
  return apiRequest(`/api/clients/${id}/windows-personalization`, {
    method: "DELETE",
  });
}

/** The iPXE build this client's UEFI firmware loads first. */
export function getClientBootLoader(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/boot-loader`);
}

/** Resolves to `{ boot_loader, note }`; `note` is set when DHCP could not be refreshed. */
export function setClientBootLoader(id, bootLoader) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/boot-loader`, {
    method: "PUT",
    body: JSON.stringify({ boot_loader: bootLoader }),
  });
}

/**
 * Read-only boot/iBFT inputs the server will use on this client's next PXE boot.
 */
export async function getClientBootDiagnostics(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/boot-diagnostics`);
}

/** Newest first. `success` is null when the system never confirmed that it started. */
export function getClientBootHistory(id, limit = 20) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/boot-history?limit=${limit}`);
}

/** Resolves to `{ hardware, reported_at }`, both null before the first report. */
export function getClientHardware(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/hardware`);
}

/** Resolves to `{ status, server_url }`; `status` is null before the first report. */
export function getDisklessClient(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/diskless-client`);
}

/** `settings` may hold `ssh` and `remote_access`; absent ones do not change. */
export function configureDisklessClient(id, settings) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/diskless-client`, {
    method: "PUT",
    body: JSON.stringify(settings),
  });
}

/** Show plain text to the client's user. Resolves once the client's desktop accepted it. */
export function sendDisklessClientMessage(id, text) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/diskless-client/message`, {
    method: "POST",
    body: JSON.stringify({ text }),
  });
}

export function queueClientNetworkDiagnostics(id) {
  return apiRequest(`/api/clients/${encodeURIComponent(id)}/network-diagnostics-boot`, { method: "POST" });
}

export async function rotateChapSecret(id) {
  return apiRequest(`/api/clients/${id}/chap/rotate`, {
    method: "POST",
  });
}

export async function getClientNvmeOfStatus(clientId) {
  return apiRequest(`/api/clients/${clientId}/nvmeof`);
}

export async function prepareClientNvmeOf(clientId, serverIp) {
  return apiRequest(`/api/clients/${clientId}/nvmeof/prepare`, {
    method: "POST",
    body: JSON.stringify({ server_ip: serverIp }),
  });
}

export async function removeClientNvmeOf(clientId) {
  return apiRequest(`/api/clients/${clientId}/nvmeof`, {
    method: "DELETE",
  });
}
