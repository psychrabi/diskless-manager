const editableFields = [
  "name",
  "mac",
  "ip",
  "keep_writeback",
  "use_game_disk",
  "game_disks",
  "chap_enabled",
  "enabled",
];

export function buildClientRequest(data, chapFeatureEnabled) {
  return {
    name: data.name,
    mac: data.mac,
    ip: data.ip,
    master: data.master,
    snapshot: data.snapshot || null,
    keep_writeback: data.keep_writeback,
    use_game_disk: data.use_game_disk,
    game_disks: data.game_disks || [],
    enabled: data.enabled ?? true,
    ...(chapFeatureEnabled ? { chap_enabled: Boolean(data.chap_enabled) } : {}),
  };
}

export function buildClientUpdate(request, dirtyFields, preparedAssignment) {
  const update = Object.fromEntries(
    editableFields
      .filter((field) => dirtyFields[field])
      .map((field) => [field, request[field]]),
  );
  if (
    preparedAssignment ||
    dirtyFields.master ||
    dirtyFields.snapshot
  ) {
    update.master = request.master;
    update.snapshot = request.snapshot;
  }
  return update;
}
