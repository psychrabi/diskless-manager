/** Snapshot value in the `<image>@<label>` form the client API expects. */
export function snapshotSource(masterName, snapshotName) {
  return snapshotName.includes("@") ? snapshotName : `${masterName}@${snapshotName}`;
}
