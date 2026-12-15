import { Button } from "@/components/ui";
import { Badge } from "@/components/ui/badge";
import { ShieldAlert } from "lucide-react";
import { forwardRef } from "react";
import { downloadWindowsReport } from "../windowsBuildReport";
import { describeBootNicBinding, formatBytes, formatRegistryValue } from "./format";

function PersonalizationDiff({ personalization }) {
  return (
    <div className="mt-2 space-y-1 text-xs" data-testid="personalization-diff">
      <p className="font-medium">
        Personalization{" "}
        <span className="font-normal text-muted-foreground">
          {personalization.applied ? "· applied" : "· dry run, nothing written"}
        </span>
      </p>
      {personalization.diff?.computer_name && (
        <p className="text-muted-foreground">
          Computer name:{" "}
          {personalization.diff.computer_name.current ?? "(none)"} →{" "}
          {personalization.diff.computer_name.desired}
        </p>
      )}
      <p className="text-muted-foreground">
        Interfaces switched to DHCP:{" "}
        {(personalization.diff?.interfaces ?? [])
          .filter((change) => change.action === "convert")
          .map((change) =>
            change.id + (change.static_ipv4?.length ? " (" + change.static_ipv4.join(", ") + ")" : ""),
          )
          .join(", ") || "none"}
      </p>
      <p className="text-muted-foreground">
        Drive letters removed:{" "}
        {(personalization.diff?.mounted_devices?.removed ?? []).join(", ") || "none"}
      </p>
      {personalization.warnings?.length > 0 && (
        <ul className="space-y-1 text-warning">
          {personalization.warnings.map((warning) => (
            <li key={warning}>• {warning}</li>
          ))}
        </ul>
      )}
    </div>
  );
}

function BootNicBinding({ binding }) {
  return (
    <div className="rounded-md border p-3 text-sm">
      <p className="break-all font-mono text-xs">{binding.hardware_ids.join(", ")}</p>
      <div className="mt-2 flex flex-wrap gap-1.5">
        <Badge variant={binding.enum_pci_keys?.length ? "success" : "outline"}>Device instance</Badge>
        <Badge variant={binding.class_binding_services?.length ? "info" : "outline"}>Class binding</Badge>
        <Badge variant={binding.critical_device_database_keys?.length ? "success" : "outline"}>CDDB entry</Badge>
        {binding.planned_critical_device_database && <Badge variant="warning">CDDB entry planned</Badge>}
      </div>
      {binding.class_binding_services?.length > 0 && (
        <p className="mt-1 font-mono text-xs text-muted-foreground">
          Class-bound: {binding.class_binding_services.join(", ")}
        </p>
      )}
      <p className="mt-2 text-xs text-muted-foreground">{describeBootNicBinding(binding)}</p>
    </div>
  );
}

function BootArmPlan({ plan }) {
  return (
    <>
      <div className="grid gap-3 text-sm md:grid-cols-2">
        <div>
          <span className="text-muted-foreground">Active control set</span>
          <p className="font-mono">{plan.active_control_set}</p>
        </div>
        <div>
          <span className="text-muted-foreground">Native NIC services</span>
          <p className="font-mono">{plan.native_nic_services?.join(", ") || "None detected"}</p>
        </div>
        <div>
          <span className="text-muted-foreground">Selected NIC driver services</span>
          <p className="font-mono">{plan.selected_nic_services?.join(", ") || "None selected"}</p>
        </div>
      </div>

      {plan.boot_nic_bindings?.length > 0 && (
        <div>
          <h4 className="mb-2 text-sm font-semibold">Boot NIC bindings</h4>
          <div className="space-y-2">
            {plan.boot_nic_bindings.map((binding) => (
              <BootNicBinding key={binding.hardware_ids.join("|")} binding={binding} />
            ))}
          </div>
        </div>
      )}

      {plan.warnings?.length > 0 && (
        <div className="rounded-md border border-warning/30 bg-warning/5 p-3">
          <div className="mb-2 flex items-center gap-2 font-medium">
            <ShieldAlert className="size-4" />
            Warnings
          </div>
          <ul className="space-y-1 text-sm text-muted-foreground">
            {plan.warnings.map((warning) => (
              <li key={warning}>• {warning}</li>
            ))}
          </ul>
        </div>
      )}

      <div>
        <h4 className="mb-2 text-sm font-semibold">Registry changes ({plan.changes?.length || 0})</h4>
        <div className="max-h-72 overflow-auto rounded-md border">
          <table className="w-full text-left text-xs">
            <thead className="sticky top-0 bg-muted">
              <tr>
                <th className="p-2 font-medium">Key</th>
                <th className="p-2 font-medium">Value</th>
                <th className="p-2 font-medium">New data</th>
                <th className="p-2 font-medium">Reason</th>
              </tr>
            </thead>
            <tbody>
              {plan.changes?.map((change, index) => (
                <tr key={change.key + "-" + change.name + "-" + String(index)} className="border-t align-top">
                  <td className="max-w-72 break-all p-2 font-mono">{change.key}</td>
                  <td className="p-2 font-mono">{change.name}</td>
                  <td className="p-2 font-mono">{formatRegistryValue(change.value)}</td>
                  <td className="max-w-72 p-2 text-muted-foreground">{change.reason}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>
    </>
  );
}

/** Dry-run or committed preparation outcome. Renders nothing without a result. */
export const ResultSection = forwardRef(function ResultSection({ result }, ref) {
  const preparation = result?.preparation;
  if (!preparation) return null;
  const plan = preparation.boot_arm?.plan;
  const personalization = preparation.personalization;
  const published = result.publishedVersion;

  return (
    <section
      ref={ref}
      tabIndex={-1}
      aria-labelledby="servicing-result-title"
      className="scroll-mt-2 space-y-4 rounded-md border border-border/60 p-4 outline-none"
    >
      <div className="flex items-start justify-between gap-4">
        <div>
          <h3 id="servicing-result-title" className="font-semibold">
            {preparation.committed ? "Committed result" : "Dry-run result"}
          </h3>
          <p className="text-sm text-muted-foreground">
            {preparation.drivers_added} INF package(s) processed · index {preparation.image_index}
          </p>
          {preparation.update_packages?.length > 0 && (
            <p className="mt-1 text-sm">Updates {preparation.committed ? "committed" : "tested and discarded"} · {preparation.update_packages.map((item) => item.file).join(", ")}</p>
          )}
          {result.image && (
            <p className="mt-1 text-sm">Saved {result.image.name}@{result.snapshot?.name}. Select this image and snapshot for the client’s boot test. {published ? `(published version ${published.name}@${published.version})` : ""}</p>
          )}
          {result.staging && (
            <p className="mt-1 text-xs text-muted-foreground">
              Staged {result.staging.packageCount} imported package(s) ·{" "}
              {formatBytes(result.staging.uploadedBytes)} uploaded · cleanup{" "}
              {result.staging.cleanupSucceeded ? "completed" : "needs attention"}
            </p>
          )}
          {personalization && <PersonalizationDiff personalization={personalization} />}
        </div>
        <span
          className={
            preparation.committed
              ? "rounded-full bg-success/10 px-2.5 py-1 text-xs font-medium text-success"
              : "rounded-full bg-muted px-2.5 py-1 text-xs font-medium"
          }
        >
          {preparation.committed ? "Committed" : "Discarded"}
        </span>
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <Button type="button" variant="outline" onClick={() => downloadWindowsReport(result)}>
          Download preparation report
        </Button>
        <span className="text-xs text-muted-foreground">Offline servicing cannot confirm a cold boot.</span>
      </div>

      {result.staging && !result.staging.cleanupSucceeded && (
        <div className="rounded-md border border-warning/30 bg-warning/5 p-3 text-sm">
          <div className="flex items-center gap-2 font-medium">
            <ShieldAlert className="size-4" />
            Driver staging cleanup did not complete
          </div>
          <p className="mt-1 text-muted-foreground">
            The image operation succeeded, but the temporary staging
            directory on the Windows worker should be inspected and removed.
          </p>
        </div>
      )}

      {plan && <BootArmPlan plan={plan} />}
    </section>
  );
});
