import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useEffect, useState } from "react";
import { useToastStore } from "@/store/useToastStore";
import { useAuth } from "@/contexts/auth";
import { Button, PageHeader } from "@/components/ui";
import { Input } from "@/components/ui/input";
import { Card, CardTitle, CardDescription } from "@/components/ui/card";
import { useConfirm } from "@/contexts/confirmDialog";
import { apiRequest, apiUpload } from "@/api/client";
import SavedNetworkCards from "./SavedNetworkCards";

const catalogUrl = "/api/pxe/network-drivers";

export default function NetworkDrivers() {
  const { user } = useAuth();
  const [drivers, setDrivers] = useState([]);
  const [loading, setLoading] = useState(true);
  const [operation, setOperation] = useState(null);
  const busy = loading || operation !== null;
  const [importProgress, setImportProgress] = useState(0);
  const [error, setError] = useState(null);
  const { success, error: toastError } = useToastStore();
  const confirm = useConfirm();

  useEffect(() => {
    async function loadDrivers() {
      setLoading(true);
      setError(null);
      try {
        const result = await apiRequest(catalogUrl);
        if (Array.isArray(result)) {
          setDrivers(result);
        } else {
          setDrivers([]);
          throw new Error("Unexpected driver list format");
        }
      } catch (e) {
        setError(
          e?.message || "Failed to load network drivers"
        );
        toastError("Driver Catalog", e?.message || "Failed to load network drivers");
      } finally {
        setLoading(false);
      }
    }

    if (user?.role === "admin") loadDrivers();
  }, [toastError, user?.role]);

  const handleImport = async (file) => {
    setOperation("import");
    setError(null);
    setImportProgress(0);

    const formData = new FormData();
    formData.append("file", file);

    try {
      const result = await apiUpload(catalogUrl, formData, {
        onProgress: (fraction) => setImportProgress(Math.round(fraction * 100)),
      });
      const updatedDrivers = await apiRequest(catalogUrl);
      if (!Array.isArray(updatedDrivers)) throw new Error("Unexpected driver list format");
      setDrivers(updatedDrivers);
      const version = result.version ? ` (v${result.version})` : "";
      success("Driver Catalog", `Imported driver package: ${result.name || "unknown"}${version}`);
    } catch (e) {
      const message = e?.message || "Import failed";
      setError(message);
      toastError("Driver Catalog", message);
    } finally {
      setOperation(null);
    }
  };

  const handleImportCommon = async () => {
    setOperation("common");
    setError(null);
    try {
      const result = await apiRequest(`${catalogUrl}/common`, { method: "POST" });
      const updatedDrivers = await apiRequest(catalogUrl);
      if (!Array.isArray(updatedDrivers)) throw new Error("Unexpected driver list format");
      setDrivers(updatedDrivers);
      if (result.failures.length > 0) setError(result.failures.join(" · "));
      if (result.packages.length > 0) {
        success("Driver Catalog", `${result.packages.length} Microsoft Catalog packages available.`);
      }
    } catch (e) {
      const message = e?.message || "Microsoft Catalog import failed";
      setError(message);
      toastError("Driver Catalog", message);
    } finally {
      setOperation(null);
    }
  };

  const handleDelete = async (driver) => {
    setOperation("delete");
    try {
      const confirmed = await confirm({
        title: "Delete Driver Package",
        description: `Delete ${driver.name || "this package"} from the network driver catalog?`,
        confirmText: "Delete",
        cancelText: "Cancel",
        confirmVariant: "destructive",
      });
      if (!confirmed) return;

      setError(null);
      await apiRequest(`${catalogUrl}/${encodeURIComponent(driver.id)}`, { method: "DELETE" });
      setDrivers((current) => current.filter(({ id }) => id !== driver.id));
      success("Driver Catalog", "Driver package deleted");
    } catch (e) {
      const message = e?.message || "Failed to delete driver package";
      setError(message);
      toastError("Driver Catalog", message);
    } finally {
      setOperation(null);
    }
  };

  const handleRebuildCatalog = async () => {
    setOperation("rebuild");
    try {
      const confirmed = await confirm({
        title: "Rebuild Driver Catalog",
        description: "Regenerate network driver media from the current catalog?",
        confirmText: "Rebuild",
        cancelText: "Cancel",
        confirmVariant: "destructive",
      });
      if (!confirmed) return;

      setError(null);
      await apiRequest(`${catalogUrl}/rebuild`, {
        method: "POST",
      });
      success("Driver Catalog", "Driver catalog rebuilt successfully");
      const result2 = await apiRequest(catalogUrl);
      if (Array.isArray(result2)) {
        setDrivers(result2);
      }
    } catch (e) {
      toastError("Driver Catalog", e?.message || "Failed to rebuild catalog");
      setError(e?.message || "Failed to rebuild catalog");
    } finally {
      setOperation(null);
    }
  };

  if (user?.role !== "admin") {
    return (
      <Card className="p-6">
        <CardTitle>Driver Catalog</CardTitle>
        <CardDescription>Administrator access is required to manage network drivers.</CardDescription>
      </Card>
    );
  }

  return (
    <div className="space-y-6">
      <PageHeader title="Network Driver Catalog" description="Manage driver packages for Windows network-boot image preparation." />
      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      <div className="table-panel empty:hidden">
        {loading && <p role="status" className="p-6 text-sm text-muted-foreground">Loading drivers...</p>}

        {!loading && drivers.length > 0 && (
          <Table aria-label="Network driver packages">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Version</TableHead>
                <TableHead>Architectures</TableHead>
                <TableHead>Hardware IDs</TableHead>
                <TableHead className="text-right">Actions</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {drivers.map((driver) => (
                <TableRow key={driver.id}>
                  <TableCell className="font-semibold">{driver.name || "Unnamed"}</TableCell>
                  <TableCell>
                    {driver.version
                      ? `v${driver.version}`
                      : <span className="text-xs text-muted-foreground">unknown</span>}
                  </TableCell>
                  <TableCell>
                    {driver.architectures?.length > 0
                      ? driver.architectures.join(", ")
                      : <span className="text-xs text-muted-foreground">—</span>}
                  </TableCell>
                  <TableCell className="min-w-48 whitespace-normal break-all font-mono-data text-xs text-muted-foreground">
                    {driver.hardware_ids?.length > 0
                      ? driver.hardware_ids.slice(0, 3).join(" · ")
                        + (driver.hardware_ids.length > 3
                          ? ` · +${driver.hardware_ids.length - 3}`
                          : "")
                      : <span className="text-xs text-muted-foreground">—</span>}
                  </TableCell>
                  <TableCell className="text-right">
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={busy}
                      aria-label={`Delete ${driver.name || "unnamed driver"}`}
                      onClick={() => handleDelete(driver)}
                    >
                      Delete
                    </Button>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}

        {!loading && !error && drivers.length === 0 && (
          <p className="p-6 text-sm text-muted-foreground">
            No imported network driver packages are available.
          </p>
        )}
      </div>
      <SavedNetworkCards />
      <Card className="p-6">
        <CardTitle>Common Network Adapters</CardTitle>
        <CardDescription>
          Import Windows drivers for common Realtek and Intel adapters from the Microsoft Update Catalog.
        </CardDescription>
        <Button className="self-start" disabled={busy} onClick={handleImportCommon}>
          {operation === "common" ? "Downloading drivers…" : "Import from Microsoft"}
        </Button>
      </Card>
      <Card className="p-6">
        <div>
          <CardTitle>Upload Driver Package</CardTitle>
          <CardDescription>
            Upload a ZIP archive containing INF files and driver packages.
            Maximum size: 512 MiB
          </CardDescription>

          <div className="mt-3">
            <Input
              type="file"
              accept=".zip"
              aria-label="Upload driver package"
              disabled={busy}
              className="w-full"
              onChange={(e) => {
                const file = e.target.files?.[0];
                e.target.value = "";
                if (file) {
                  handleImport(file);
                }
              }}
            />
          </div>

          {operation === "import" && (
            <div className="mt-3">
              <p className="text-sm text-muted-foreground">
                Import progress: <strong>{importProgress}%</strong>
              </p>
            </div>
          )}
        </div>

        <Button
          variant="outline"
          size="sm"
          className="self-start"
          disabled={busy}
          onClick={handleRebuildCatalog}
        >
          {operation === "rebuild" ? "Rebuilding…" : "Rebuild Driver Catalog"}
        </Button>
      </Card>
    </div>
  );
}
