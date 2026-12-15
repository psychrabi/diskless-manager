import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/utils";
import { PackageCheck } from "lucide-react";

const SOURCES = [
  { value: "catalog", label: "Imported packages" },
  { value: "remote", label: "Existing worker folder" },
];

function DriverOption({ driver, checked, onToggle, disabled }) {
  return (
    <label
      className={cn(
        "flex cursor-pointer items-start gap-3 rounded-md border p-3 has-data-disabled:cursor-not-allowed",
        checked ? "border-primary/50 bg-primary/5" : "border-border/60",
      )}
    >
      <Checkbox
        checked={checked}
        disabled={disabled}
        onCheckedChange={() => onToggle(driver.id)}
        className="mt-0.5"
      />
      <span className="min-w-0 flex-1">
        <span className="flex items-center gap-2 font-medium">
          <PackageCheck className="size-4 shrink-0" />
          <span className="truncate">{driver.name}</span>
        </span>
        <span className="mt-1 block text-xs text-muted-foreground">
          {[driver.provider, driver.version].filter(Boolean).join(" · ") || "Imported network driver"}
        </span>
        {driver.architectures?.length > 0 && (
          <span className="mt-1 block text-xs text-muted-foreground">
            Architectures: {driver.architectures.join(", ")}
          </span>
        )}
        {driver.hardware_ids?.length > 0 && (
          <span className="mt-1 block break-all font-mono text-xs text-muted-foreground">
            {driver.hardware_ids.slice(0, 2).join(" · ")}
            {driver.hardware_ids.length > 2 ? " · +" + (driver.hardware_ids.length - 2) : ""}
          </span>
        )}
      </span>
    </label>
  );
}

export function DriversSection({
  driverSource,
  onDriverSourceChange,
  drivers,
  driversLoading,
  selectedDriverIds,
  onToggleDriver,
  onSelectDrivers,
  driverRoot,
  onDriverRootChange,
  disabled,
}) {
  return (
    <section className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h3 className="text-sm font-semibold">Network drivers</h3>
          <p className="text-xs text-muted-foreground">
            Managed catalog builds add signed packages matching each recorded client Boot NIC and
            its architecture. Every inventoried Boot NIC needs a matching package. Manual selections
            add extra packages. Existing worker folders are for dry runs because their package IDs
            cannot be recorded in a tested revision.
          </p>
        </div>
        <div className="flex rounded-md border p-1" role="group" aria-label="Driver source">
          {SOURCES.map((source) => (
            <button
              key={source.value}
              type="button"
              aria-pressed={driverSource === source.value}
              onClick={() => onDriverSourceChange(source.value)}
              className={cn(
                "rounded px-3 py-1.5 text-xs font-medium",
                driverSource === source.value ? "bg-primary text-primary-foreground" : "text-muted-foreground",
              )}
            >
              {source.label}
            </button>
          ))}
        </div>
      </div>

      {driverSource === "catalog" ? (
        <div className="space-y-2">
          <div className="flex items-center justify-between gap-3 text-xs">
            <span className="text-muted-foreground">
              {driversLoading
                ? "Loading imported drivers..."
                : selectedDriverIds.length + " manually selected of " + drivers.length}
            </span>
            {drivers.length > 0 && (
              <div className="flex gap-2">
                <button
                  type="button"
                  className="font-medium text-primary"
                  onClick={() => onSelectDrivers(drivers.map((driver) => driver.id))}
                >
                  Select all
                </button>
                <button
                  type="button"
                  className="font-medium text-muted-foreground"
                  onClick={() => onSelectDrivers([])}
                >
                  Clear
                </button>
              </div>
            )}
          </div>

          <div className="max-h-64 space-y-2 overflow-y-auto rounded-md border p-2">
            {!driversLoading && drivers.length === 0 && (
              <div className="p-4 text-center text-sm text-muted-foreground">
                No imported network driver packages are available.
              </div>
            )}
            {drivers.map((driver) => (
              <DriverOption
                key={driver.id}
                driver={driver}
                checked={selectedDriverIds.includes(driver.id)}
                onToggle={onToggleDriver}
                disabled={disabled}
              />
            ))}
          </div>
        </div>
      ) : (
        <div className="space-y-1.5">
          <Label htmlFor="windows-driver-root">Existing driver package root on worker</Label>
          <Input
            id="windows-driver-root"
            value={driverRoot}
            onChange={(event) => onDriverRootChange(event.target.value)}
            placeholder="D:\DisklessDrivers"
          />
        </div>
      )}
    </section>
  );
}
