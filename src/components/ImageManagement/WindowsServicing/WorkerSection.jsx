import { Button } from "@/components/ui";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { CheckCircle2 } from "lucide-react";
import { ServicingToggle } from "./ServicingToggle";

function workerStatus(worker) {
  if (worker.available && worker.elevated) {
    return "Ready · " + worker.platform + " · protocol " + worker.protocol_version + " · elevated";
  }
  return !worker.available ? "Worker dependencies unavailable" : "SSH session is not elevated";
}

export function WorkerSection({ form, update, remember, onRememberChange, worker, checking, onCheckWorker, disabled }) {
  return (
    <section className="space-y-3">
      <h3 className="text-sm font-semibold">Worker connection</h3>
      <div className="grid gap-3 md:grid-cols-2">
        <div className="space-y-1.5">
          <Label htmlFor="servicing-host">Windows host</Label>
          <Input
            id="servicing-host"
            value={form.host}
            onChange={(event) => update("host", event.target.value)}
            placeholder="192.168.1.50 or win-servicer"
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="servicing-user">SSH username</Label>
          <Input
            id="servicing-user"
            value={form.username}
            onChange={(event) => update("username", event.target.value)}
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="servicing-password">SSH password</Label>
          <Input
            id="servicing-password"
            type="password"
            value={form.password}
            onChange={(event) => update("password", event.target.value)}
            placeholder="Leave blank for SSH agent or server ~/.ssh key"
            autoComplete="new-password"
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="servicing-helper">Helper executable</Label>
          <Input
            id="servicing-helper"
            value={form.executablePath}
            onChange={(event) => update("executablePath", event.target.value)}
            placeholder="Default: C:\Program Files\Diskless Manager\diskless-windows-servicer.exe"
          />
        </div>
      </div>

      <ServicingToggle
        id="servicing-remember"
        checked={remember}
        onChange={onRememberChange}
        disabled={disabled}
        label="Remember these fields"
        description="Save settings in this browser. SSH credentials are kept only while this page stays open."
      />
      <div className="flex items-center gap-3">
        <Button variant="outline" icon={CheckCircle2} loading={checking} onClick={onCheckWorker}>
          Check Worker
        </Button>
        {worker && (
          <span className={worker.available ? "text-sm text-success" : "text-sm text-destructive"}>
            {workerStatus(worker)}
          </span>
        )}
      </div>
    </section>
  );
}
