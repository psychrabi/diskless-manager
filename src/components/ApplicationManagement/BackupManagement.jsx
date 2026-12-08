import { useId, useState } from "react";
import { useAuth } from "@/contexts/auth";
import { useConfirm } from "@/contexts/confirmDialog";
import { downloadBackup, restoreBackup } from "@/api/modules/backup";
import { Button, Card } from "@/components/ui";
import { Label } from "@/components/ui/label";
import { Archive } from "lucide-react";

export default function BackupManagement() {
  const { user } = useAuth();
  const confirm = useConfirm();
  const fileId = useId();
  const [file, setFile] = useState(null);
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");

  if (user?.role !== "admin") return null;

  async function handleDownload() {
    setBusy("download");
    setError("");
    setMessage("");
    try {
      await downloadBackup();
      setMessage("Backup downloaded. Store this file securely: it contains authentication secrets.");
    } catch (error) {
      setError(error.message);
    } finally {
      setBusy("");
    }
  }

  async function handleRestore() {
    if (!file || busy) return;
    setBusy("restore");
    try {
      if (!await confirm({
        title: "Restore application backup?",
        description: "This replaces the application database, configuration, and authentication secrets after the backend restarts. A safety backup is taken before applying the restore. You may need to sign in with an account from the original backup. ZFS datasets and OS image disk contents are not restored.",
        confirmText: "Stage restore",
        confirmVariant: "destructive",
      })) return;
      setError("");
      setMessage("");
      const result = await restoreBackup(file);
      setMessage(`${result.message} Restart the backend to apply the restore. You may need to sign in with an original backup account.${result.safety_backup ? ` Safety backup: ${result.safety_backup}` : ""}`);
    } catch (error) {
      setError(error.message);
    } finally {
      setBusy("");
    }
  }

  return (
    <Card title="Application backup and restore" subtitle="Save or recover application data" icon={Archive}>
      <div className="max-w-3xl space-y-4">
        <p className="text-sm text-muted-foreground">
          Backups include users, clients, image metadata, settings, licenses, configuration files, and authentication secrets.
          ZFS datasets and OS image disk contents are excluded. Store backups securely.
        </p>
        <Button variant="outline" onClick={handleDownload} disabled={Boolean(busy)} loading={busy === "download"}>Download backup</Button>
        <div className="space-y-2 border-t border-border pt-4">
          <h3 className="text-sm font-semibold">Restore from a backup</h3>
          <p className="rounded-lg border border-warning/20 bg-warning/10 p-3 text-sm text-warning">Restore replaces application data after the server restarts. ZFS datasets and OS image disks are kept.</p>
          <Label htmlFor={fileId}>Backup file</Label>
          <input id={fileId} type="file" accept=".json,application/json" disabled={Boolean(busy)}
            className="block w-full text-sm file:mr-3 file:rounded-md file:border file:border-input file:bg-background file:px-3 file:py-2 file:text-foreground"
            onChange={(event) => setFile(event.target.files?.[0] || null)} />
          <p className="text-sm text-muted-foreground">Choose an application backup JSON file (maximum 64 MiB). You may need to sign in with an account from the original backup.</p>
        </div>
        <Button variant="destructive" onClick={handleRestore} disabled={!file || Boolean(busy)} loading={busy === "restore"}>Restore on restart</Button>
        {error && <p role="alert" className="break-words text-sm text-destructive">{error}</p>}
        {message && <p role="status" className="break-words text-sm">{message}</p>}
      </div>
    </Card>
  );
}
