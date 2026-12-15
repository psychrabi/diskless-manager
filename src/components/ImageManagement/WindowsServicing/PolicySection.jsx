import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { ServicingToggle } from "./ServicingToggle";

const BOOT_POLICY = [
  { id: "disk-timeout", field: "increaseDiskTimeout", label: "Increase disk timeout", description: "Sets the existing disk service TimeOutValue to 60 seconds." },
  { id: "task-offload", field: "disableTaskOffload", label: "Disable TCP task offload", description: "Compatibility option; disabled by default." },
  { id: "crash-dump", field: "disableCrashDump", label: "Disable crash dumps", description: "Avoids dump-stack use of the boot NIC." },
  { id: "paging", field: "clearPagingFiles", label: "Clear paging files", description: "Keeps paging traffic off the network boot volume." },
  { id: "dirty-hive", field: "allowDirtyHive", label: "Allow dirty SYSTEM hive", description: "Recovery/testing only. Normal servicing should leave this disabled.", danger: true },
];

export function BootPolicySection({ form, update, disabled }) {
  return (
    <section className="space-y-3">
      <h3 className="text-sm font-semibold">Boot compatibility policy</h3>
      <div className="grid gap-2 md:grid-cols-2">
        {BOOT_POLICY.map(({ id, field, label, description, danger }) => (
          <ServicingToggle
            key={id}
            id={id}
            checked={form[field]}
            onChange={(value) => update(field, value)}
            label={label}
            description={description}
            danger={danger}
            disabled={disabled}
          />
        ))}
      </div>
    </section>
  );
}

export function PersonalizationSection({ form, update, disabled, computerNameError, worker, personalizationPlan }) {
  return (
    <section className="space-y-3">
      <div>
        <h3 className="text-sm font-semibold">Identity and network</h3>
        <p className="text-xs text-muted-foreground">
          Optional cleanup of the serviced clone only; the source image is
          never edited. Dry Run reports the planned changes without writing.
        </p>
      </div>
      <div className="grid gap-2 md:grid-cols-2">
        <div className="space-y-1.5 md:col-span-2">
          <Label htmlFor="servicing-computer-name">Computer name</Label>
          <Input
            id="servicing-computer-name"
            value={form.computerName}
            disabled={disabled}
            aria-invalid={Boolean(computerNameError)}
            aria-describedby={computerNameError ? "servicing-computer-name-error" : undefined}
            onChange={(event) => update("computerName", event.target.value)}
            placeholder="Leave empty to keep the image's name"
          />
          {computerNameError && (
            <p id="servicing-computer-name-error" role="alert" className="text-xs text-destructive">
              {computerNameError}
            </p>
          )}
        </div>
        <ServicingToggle
          id="personalize-dhcp"
          checked={form.convertStaticIpv4ToDhcp}
          onChange={(value) => update("convertStaticIpv4ToDhcp", value)}
          disabled={disabled}
          label="Switch static IPv4 interfaces to DHCP"
          description="Only interfaces holding a static IPv4 address change. Interfaces already using DHCP are left alone."
        />
        <ServicingToggle
          id="personalize-drive-letters"
          checked={form.clearStaleDriveLetters}
          onChange={(value) => update("clearStaleDriveLetters", value)}
          disabled={disabled}
          label="Clear inherited drive letters"
          description="Removes non-C: drive-letter reservations inherited from the image. C: and volume identities are kept."
        />
      </div>
      <p className="text-xs text-muted-foreground">
        A committed run publishes these changes as a new image version. Use
        it to prepare an identity-neutral image (DHCP plus cleared drive
        letters) or a single-purpose master.
      </p>
      {worker && !worker.personalization && personalizationPlan && (
        <p role="alert" className="text-sm text-destructive">
          This worker helper does not support personalization. Update the
          helper or clear the plan.
        </p>
      )}
    </section>
  );
}
