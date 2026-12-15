import { Select } from "@/components/ui";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import WindowsUpdates from "../WindowsUpdates";

function DriverReadiness({ readiness, revisions, testStates }) {
  return (
    <div className="rounded-md border border-border/60 p-3 text-xs md:col-span-2" data-testid="driver-readiness">
      {readiness ? (
        <p className="text-muted-foreground">
          Latest tested revision: {readiness.latest_ready_revision ? readiness.latest_ready_revision.id.slice(0, 8) : "none"}
          {" · "}awaiting test: {readiness.candidate_count}
          {" · "}failed: {readiness.failed_count}
        </p>
      ) : (
        <p className="text-muted-foreground">Driver revision status unavailable.</p>
      )}
      {revisions.filter((item) => item.status === "awaiting-test").map((item) => (
        <p key={item.id} className="mt-1 text-muted-foreground">
          Candidate {item.id.slice(0, 8)}: boot test {testStates[item.id] ?? "…"}.
          Boot tests are diagnostic and do not block image assignment.
        </p>
      ))}
    </div>
  );
}

export function ImageSection({
  form,
  update,
  disabled,
  imageMode,
  onImageModeChange,
  images,
  onImageChange,
  driverInstallStrategy,
  onDriverInstallStrategyChange,
  readiness,
  revisions,
  testStates,
  worker,
  updates,
  onUpdatesChange,
  updateProblem,
}) {
  return (
    <section className="space-y-3">
      <h3 className="text-sm font-semibold">Windows image</h3>
      <Select label="Image source" value={imageMode} disabled={disabled} onChange={(event) => onImageModeChange(event.target.value)}>
        <option value="managed">Managed image snapshot</option>
        <option value="wim">WIM file on worker</option>
      </Select>
      {imageMode === "managed" ? (
        <div className="grid gap-3 md:grid-cols-2">
          <Select label="Source Windows image" value={form.imageId} disabled={disabled} onChange={(event) => onImageChange(event.target.value)}>
            <option value="">Select an image</option>
            {images.map((image) => <option key={image.id} value={image.id}>{image.name}</option>)}
          </Select>
          <Select label="Source snapshot" value={form.snapshot} disabled={disabled} onChange={(event) => update("snapshot", event.target.value)}>
            <option value="">Select a snapshot</option>
            {images.find((image) => image.id === form.imageId)?.snapshots?.map((snapshot) => (
              <option key={snapshot.name} value={snapshot.name}>{snapshot.name}</option>
            ))}
          </Select>
          <div className="space-y-1.5">
            <Label htmlFor="serviced-image-name">New image name</Label>
            <Input id="serviced-image-name" value={form.newName} onChange={(event) => update("newName", event.target.value)} placeholder="windows11-serviced" />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="servicing-portal">Server iSCSI address</Label>
            <Input id="servicing-portal" value={form.portal} onChange={(event) => update("portal", event.target.value)} placeholder="Server address reachable from worker" />
          </div>
          <p className="text-xs text-muted-foreground md:col-span-2">
            Choose a snapshot that already boots from iSCSI. Preparation uses a separate clone. Dry Run deletes that clone; committing saves a new image and snapshot.
          </p>
          <Select
            label="Windows NIC installation strategy"
            value={driverInstallStrategy}
            disabled={disabled}
            onChange={(event) => onDriverInstallStrategyChange(event.target.value)}
          >
            <option value="offline_dism">Offline DISM</option>
            <option value="nexboot_boot_time">NexBoot boot-time adaptation (test)</option>
          </Select>
          <p className="text-xs text-muted-foreground md:col-span-2">
            Both strategies inject and arm the boot NIC offline. NexBoot additionally stages a one-time startup install for testing.
          </p>
          {form.imageId && <DriverReadiness readiness={readiness} revisions={revisions} testStates={testStates} />}
          {worker && !worker.iscsi_volume_servicing && <p role="alert" className="text-sm text-destructive md:col-span-2">Update the Windows helper to enable managed image servicing.</p>}
        </div>
      ) : (
        <div className="grid gap-3 md:grid-cols-2">
          <div className="space-y-1.5 md:col-span-2">
            <Label htmlFor="windows-image-path">WIM image path on worker</Label>
            <Input
              id="windows-image-path"
              value={form.imagePath}
              onChange={(event) => update("imagePath", event.target.value)}
              placeholder="D:\Images\install.wim"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="windows-image-index">WIM index</Label>
            <Input
              id="windows-image-index"
              type="number"
              min="1"
              value={form.imageIndex}
              onChange={(event) => update("imageIndex", Number(event.target.value))}
            />
          </div>
          <WindowsUpdates value={updates} onChange={onUpdatesChange} supported={worker?.wim_updates} problem={updateProblem} />
        </div>
      )}
    </section>
  );
}
