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
 * Resolves to `{ note, needs_attention }`. The note is set when the group could not be applied
 * right away; `needs_attention` when that will not resolve itself and the call should be repeated.
 */
export function setClientGroup(clientId, groupId, followGroupImage = true) {
  return apiRequest(`/api/clients/${encodeURIComponent(clientId)}/group`, {
    method: "PUT",
    body: JSON.stringify({ group_id: groupId || null, follow_group_image: followGroupImage }),
  });
}
