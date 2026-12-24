import { getClientHardware } from "@/api/modules/clients";
import { Button } from "@/components/ui/button";
import { Spinner } from "@/components/ui/spinner";
import { RefreshCw } from "lucide-react";
import { useEffect, useState } from "react";
import { FormSection } from "./ClientForm/FormSection";

const join = (...parts) => parts.filter(Boolean).join(" ");

const formatMemory = (megabytes) =>
  megabytes >= 1024 ? `${Number((megabytes / 1024).toFixed(1))} GB` : `${megabytes} MB`;

const FIRMWARE_LABELS = { efi: "UEFI", pcbios: "Legacy BIOS" };

/** Rows without a value are left out: firmware often has no data for a field. */
function Details({ rows }) {
  const known = rows.filter(([, value]) => value);
  if (known.length === 0) {
    return <p className="text-sm text-muted-foreground">Not reported by this computer.</p>;
  }
  return (
    <dl className="grid gap-1 text-sm">
      {known.map(([label, value], index) => (
        <div key={`${label}-${index}`} className="flex items-baseline justify-between gap-4">
          <dt className="shrink-0 text-muted-foreground">{label}</dt>
          <dd className="text-right break-words">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function deviceRows(devices, kind, label, bootMac) {
  return devices
    .filter((device) => device.kind === kind)
    .map((device) => {
      const ids = `${device.vendor_id}:${device.device_id}`;
      return [
        device.boot ? `${label} (boot)` : label,
        <>
          {join(device.vendor, device.name) || `Unknown device ${ids}`}
          <span className="block text-xs text-muted-foreground">
            {[`ID ${ids}`, `slot ${device.address}`, device.boot && bootMac]
              .filter(Boolean)
              .join(" · ")}
          </span>
        </>,
      ];
    });
}

function HardwareDetails({ hardware }) {
  const totalMemory = hardware.memory.reduce((total, module) => total + (module.size_mb ?? 0), 0);
  const devices = (kind, label) => deviceRows(hardware.devices, kind, label, hardware.boot_mac);
  return (
    <>
      <FormSection title="Processor">
        <Details
          rows={hardware.processors.flatMap((processor) => [
            ["Model", processor.model],
            ["Cores / threads", processor.cores && join(processor.cores, "/", processor.threads ?? "—")],
            ["Socket", processor.socket],
          ])}
        />
      </FormSection>
      <FormSection title="Memory">
        <Details
          rows={[
            ["Total", totalMemory > 0 && formatMemory(totalMemory)],
            ["Slots used", hardware.memory_slots > 0 && `${hardware.memory.length} of ${hardware.memory_slots}`],
            ...hardware.memory.map((module, index) => [
              module.slot || `Module ${index + 1}`,
              join(
                module.size_mb ? formatMemory(module.size_mb) : "Unknown size",
                module.kind,
                module.speed_mts && `${module.speed_mts} MT/s`,
                module.manufacturer,
                module.part_number,
              ),
            ]),
          ]}
        />
      </FormSection>
      <FormSection title="Motherboard">
        <Details
          rows={[
            ["Board", join(hardware.board_manufacturer, hardware.board_product)],
            ["Board version", hardware.board_version],
            ["Board serial", hardware.board_serial],
            ["Computer", join(hardware.system_manufacturer, hardware.system_product)],
            ["Computer serial", hardware.system_serial],
            ["BIOS", join(hardware.bios_vendor, hardware.bios_version)],
            ["BIOS date", hardware.bios_date],
            ["Boot mode", FIRMWARE_LABELS[hardware.firmware] ?? hardware.firmware],
          ]}
        />
      </FormSection>
      <FormSection title="Graphics">
        <Details rows={devices("display", "GPU")} />
      </FormSection>
      <FormSection title="Network">
        <Details rows={devices("network", "NIC")} />
      </FormSection>
      <FormSection title="Storage controllers">
        <Details rows={devices("storage", "Controller")} />
      </FormSection>
    </>
  );
}

/** Hardware iPXE read from the client at its latest network boot. */
export default function HardwareSection({ clientId }) {
  const [data, setData] = useState(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  const [reloadKey, setReloadKey] = useState(0);

  const refresh = () => {
    setLoading(true);
    setError("");
    setReloadKey((key) => key + 1);
  };

  useEffect(() => {
    let cancelled = false;
    getClientHardware(clientId)
      .then(
        (loaded) => {
          if (!cancelled) setData(loaded);
        },
        (failure) => {
          if (!cancelled) setError(failure?.message || "Could not load the client's hardware");
        },
      )
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [clientId, reloadKey]);

  return (
    <div className="space-y-4" data-testid="client-hardware">
      <div className="flex items-center justify-between gap-3">
        <p className="text-xs text-muted-foreground">
          {data?.reported_at
            ? `Read at the network boot on ${new Date(data.reported_at).toLocaleString()}.`
            : "Read from the computer each time it boots from the network."}
        </p>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          title="Refresh hardware details"
          aria-label="Refresh hardware details"
          disabled={loading}
          onClick={refresh}
        >
          <RefreshCw />
        </Button>
      </div>
      {error ? (
        <p className="text-sm text-destructive" role="alert">{error}</p>
      ) : data?.hardware ? (
        <HardwareDetails hardware={data.hardware} />
      ) : loading ? (
        <p className="flex items-center gap-2 text-sm text-muted-foreground">
          <Spinner /> Loading hardware details…
        </p>
      ) : (
        <p className="text-sm text-muted-foreground">
          No hardware details yet. Restart this client from the network to collect them. Computers
          that boot in legacy BIOS mode cannot report them.
        </p>
      )}
    </div>
  );
}
