import { configureDisklessClient, getDisklessClient, sendDisklessClientMessage } from "@/api/modules/clients";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Field, FieldContent, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Spinner } from "@/components/ui/spinner";
import { Textarea } from "@/components/ui/textarea";
import { RefreshCw } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { DetailList } from "./DetailList";
import { FormSection } from "./ClientForm/FormSection";

const REFRESH_MS = 5000;
const MAX_MESSAGE = 500;

const SSH_LABELS = { running: "On", stopped: "Off", not_installed: "Not installed in this image" };

const gigabytes = (bytes) => `${(bytes / 1024 ** 3).toFixed(1)} GB`;

const used = (total, available) =>
  total != null && available != null && `${gigabytes(total - available)} of ${gigabytes(total)}`;

function uptime(seconds) {
  if (seconds == null) return null;
  const days = Math.floor(seconds / 86400);
  const hours = Math.floor((seconds % 86400) / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  return [days && `${days} d`, (days || hours) && `${hours} h`, `${minutes} min`].filter(Boolean).join(" ");
}

function InstallHelp({ serverUrl }) {
  return (
    <div className="space-y-3 text-sm text-muted-foreground">
      <p>
        Diskless Client is not running on this client yet. On the
        Images page, choose <span className="font-medium text-foreground">Add Diskless Client</span>{" "}
        for the image, then assign the new image to this client.
      </p>
      <p>To add it to a Linux client that is running now, run this on the client:</p>
      <pre className="overflow-x-auto rounded-md border border-border bg-muted/40 p-3 text-xs text-foreground select-all">
        {`curl -fo /tmp/diskless-client ${serverUrl}/api/pxe/diskless-client/download
chmod +x /tmp/diskless-client
sudo /tmp/diskless-client install --server ${serverUrl}`}
      </pre>
    </div>
  );
}

function Setting({ id, label, description, checked, disabled, onChange }) {
  return (
    <Field orientation="horizontal">
      <Checkbox
        id={id}
        checked={checked}
        disabled={disabled}
        aria-describedby={`${id}-hint`}
        onCheckedChange={(value) => onChange(Boolean(value))}
      />
      <FieldContent>
        <FieldLabel htmlFor={id}>{label}</FieldLabel>
        <FieldDescription id={`${id}-hint`}>{description}</FieldDescription>
      </FieldContent>
    </Field>
  );
}

/** Stays while a send or its result is open, even if the client goes offline. */
function MessageBox({ clientId, online, supported }) {
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const [result, setResult] = useState(null);
  const available = online && supported;

  const send = async () => {
    setSending(true);
    setResult(null);
    try {
      await sendDisklessClientMessage(clientId, text.trim());
      setText("");
      setResult({ shown: true, text: "The client's desktop accepted the message." });
    } catch (failure) {
      setResult({ shown: false, text: failure?.message || "Could not send the message" });
    } finally {
      setSending(false);
    }
  };

  if (!online && !sending && !result) return null;
  return (
    <FormSection title="Message">
      <Field>
        <FieldLabel htmlFor="diskless-client-message">Message to the user</FieldLabel>
        <Textarea
          id="diskless-client-message"
          value={text}
          maxLength={MAX_MESSAGE}
          disabled={!available || sending}
          aria-describedby="diskless-client-message-hint"
          onChange={(event) => setText(event.target.value)}
        />
        <FieldDescription id="diskless-client-message-hint">
          {supported
            ? "Shown once, as plain text, if somebody is signed in. You are told whether the desktop accepted it, not whether it was read."
            : "Diskless Client on this client is too old to show messages. Add the current version to its image."}
        </FieldDescription>
      </Field>
      {result && (
        <div className="flex items-center justify-between gap-3">
          <p
            className={result.shown ? "text-sm" : "text-sm text-destructive"}
            role={result.shown ? "status" : "alert"}
          >
            {result.text}
          </p>
          <Button type="button" variant="ghost" size="sm" onClick={() => setResult(null)}>
            Dismiss
          </Button>
        </div>
      )}
      <Button
        type="button"
        size="sm"
        className="self-start"
        disabled={!available || sending || !text.trim()}
        onClick={send}
      >
        {sending && <Spinner />}
        Send message
      </Button>
    </FormSection>
  );
}

function SystemDetails({ clientId, status, saving, onChange }) {
  const { details, settings, problems, online } = status;
  const running = details.ssh === "running";
  // Until an administrator chooses, SSH is whatever the image set.
  const sshWanted = settings.ssh ?? running;
  const applying = online && settings.ssh != null && settings.ssh !== running && problems.length === 0;
  return (
    <>
      {problems.length > 0 && (
        <ul role="alert" className="list-disc space-y-1 pl-5 text-sm text-destructive">
          {problems.map((problem) => <li key={problem}>{problem}</li>)}
        </ul>
      )}
      <FormSection title="Remote control">
        <Setting
          id="diskless-client-ssh"
          label="Allow SSH sign-in"
          description={applying ? "Applying…" : `Now: ${SSH_LABELS[details.ssh] ?? "Unknown"}`}
          checked={sshWanted}
          disabled={saving}
          onChange={(ssh) => onChange({ ssh })}
        />
        <Setting
          id="diskless-client-remote-access"
          label="Show the screen on the Remote page"
          description="Includes the sign-in screen. Only this server can connect."
          checked={settings.remote_access}
          disabled={saving}
          onChange={(remote_access) => onChange({ remote_access })}
        />
        <p className="text-xs text-muted-foreground">
          These settings take effect within a few seconds and are applied again each time the client starts.
        </p>
      </FormSection>
      <MessageBox clientId={clientId} online={online} supported={Boolean(details.shows_messages)} />
      <FormSection title="Operating system">
        <DetailList
          rows={[
            ["Computer name", details.hostname],
            ["System", details.os],
            ["Kernel", details.kernel],
            ["Desktop", details.desktop],
            ["Signed in", details.users.join(", ") || "Nobody"],
            ["Running for", online && uptime(details.uptime_seconds)],
          ]}
        />
      </FormSection>
      <FormSection title="Usage">
        <DetailList
          rows={[
            ["Processor", details.processor],
            ["Processor use", online && details.cpu_percent != null && `${Math.round(details.cpu_percent)}%`],
            ["Temperature", online && details.temperature_celsius != null && `${Math.round(details.temperature_celsius)} °C`],
            ["Load", details.load != null && `${details.load.toFixed(2)} on ${details.threads ?? "?"} threads`],
            ["Memory used", used(details.memory_total, details.memory_available)],
            ["System disk used", used(details.disk_total, details.disk_available)],
          ]}
        />
      </FormSection>
    </>
  );
}

/** What Diskless Client reports from the running system, and its settings. */
export default function SystemSection({ clientId }) {
  const [view, setView] = useState(null);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  // An answer to an older request must not undo a newer change.
  const latest = useRef(0);

  const show = useCallback((request) => {
    const turn = ++latest.current;
    return request.then(
      (loaded) => {
        if (turn !== latest.current) return;
        setView(loaded);
        setError("");
      },
      (failure) => {
        if (turn === latest.current) setError(failure?.message || "Could not load the client's details");
      },
    );
  }, []);

  const refresh = useCallback(() => show(getDisklessClient(clientId)), [clientId, show]);

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, REFRESH_MS);
    return () => {
      clearInterval(timer);
      latest.current += 1;
    };
  }, [refresh]);

  const change = (settings) => {
    setSaving(true);
    show(configureDisklessClient(clientId, settings)).finally(() => setSaving(false));
  };

  const status = view?.status;
  return (
    <div className="space-y-4" data-testid="client-system">
      <div className="flex items-center justify-between gap-3">
        <p className="text-xs text-muted-foreground">
          {!status
            ? "Reported by Diskless Client while the client runs."
            : status.online
              ? `Running now · Diskless Client ${status.version}`
              : `Not running. Last seen ${new Date(status.seen_at).toLocaleString()}.`}
        </p>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          title="Refresh system details"
          aria-label="Refresh system details"
          onClick={refresh}
        >
          <RefreshCw />
        </Button>
      </div>
      {error && <p className="text-sm text-destructive" role="alert">{error}</p>}
      {status ? (
        <SystemDetails clientId={clientId} status={status} saving={saving} onChange={change} />
      ) : view ? (
        <InstallHelp serverUrl={view.server_url} />
      ) : !error && (
        <p className="flex items-center gap-2 text-sm text-muted-foreground">
          <Spinner /> Loading system details…
        </p>
      )}
    </div>
  );
}
