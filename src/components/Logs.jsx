import { NativeSelectOption } from "@/components/ui/native-select";
import { useEffect, useState } from "react";
import { useAppStore } from "../store/useAppStore";
import AppLogs from "./Logs/AppLogs";
import { PageHeader, Select } from "./ui";

const Logs = () => {
  const [logUnit, setLogUnit] = useState("app_log");
  const services = useAppStore((state) => state.services);
  const fetchServices = useAppStore((state) => state.fetchServices);

  useEffect(() => {
    // Fetch services if not already loaded
    if (!services || services.length === 0) {
      fetchServices();
    }
  }, [fetchServices, services]);

  const logOptions = (
    <div className="flex items-center gap-2 rounded-xl border border-border/80 bg-card p-1 shadow-[0_1px_2px_rgb(0_0_0/0.03)]">
      <Select
        aria-label="Log source"
        id="log-unit"
        value={logUnit}
        onChange={(e) => setLogUnit(e.target.value)}
        className="min-w-44 border-0 bg-transparent shadow-none"
      >
        <NativeSelectOption value="app_log">Show App logs</NativeSelectOption>
        {Array.isArray(services) && services.length > 0 ? (
          services.map((svc) => (
            <NativeSelectOption key={svc.name} value={svc.name}>
              {svc.display_name || svc.name}
            </NativeSelectOption>
          ))
        ) : (
          <NativeSelectOption disabled>No services available</NativeSelectOption>
        )}
      </Select>
    </div>
  );

  return (
    <div className="flex flex-col gap-5">
      <PageHeader
        title="Logs"
        description="Server output and per-service diagnostics, without leaving the console."
        actions={logOptions}
      />
      <AppLogs unit={logUnit === "app_log" ? null : logUnit} />
    </div>
  );
};

export default Logs;
