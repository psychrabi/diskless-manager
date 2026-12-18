import { apiRequest } from "../client";

export function listGroups() {
  return apiRequest("/api/groups");
}

export function createGroup(group) {
  return apiRequest("/api/groups", {
    method: "POST",
    body: JSON.stringify(group),
  });
}

export function updateGroup(id, group) {
  return apiRequest(`/api/groups/${encodeURIComponent(id)}`, {
    method: "PUT",
    body: JSON.stringify(group),
  });
}

export function deleteGroup(id) {
  return apiRequest(`/api/groups/${encodeURIComponent(id)}`, { method: "DELETE" });
}

/**
 * Moves a client into a group; `null` removes it from its group.
 * `followGroupImage` false keeps the client's own image instead of the group's.
 * Resolves to `{ note }`, set when the group could not be applied right away.
 */
export function setClientGroup(clientId, groupId, followGroupImage = true) {
  return apiRequest(`/api/clients/${encodeURIComponent(clientId)}/group`, {
    method: "PUT",
    body: JSON.stringify({ group_id: groupId || null, follow_group_image: followGroupImage }),
  });
}
