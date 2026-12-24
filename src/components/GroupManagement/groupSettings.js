/** Form value for a group that follows its image's latest snapshot. */
export const LATEST_SNAPSHOT = "latest";

/** Snapshot value in the `<image>@<label>` form the client API expects. */
export function snapshotSource(masterName, snapshotName) {
  return snapshotName.includes("@") ? snapshotName : `${masterName}@${snapshotName}`;
}
