import { useEffect, useState } from "react";
import { getImageSshSettings, saveImageSshSettings } from "@/api/modules/images";
import { Button, Input, Modal } from "@/components/ui";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { useToastStore } from "@/store/useToastStore";

export default function ImageSshModal({ image, onClose }) {
  const [settings, setSettings] = useState(undefined);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [clearPassword, setClearPassword] = useState(false);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const { success } = useToastStore();

  useEffect(() => {
    const controller = new AbortController();
    getImageSshSettings(image.id, controller.signal).then((result) => {
      if (controller.signal.aborted) return;
      setSettings(result);
      setUsername(result?.username ?? "");
    }).catch((error) => {
      if (!controller.signal.aborted) setError(error.message);
    });
    return () => controller.abort();
  }, [image.id]);

  async function save(event) {
    event.preventDefault();
    setSaving(true);
    setError("");
    try {
      await saveImageSshSettings(image.id, {
        username: username.trim(),
        password: password || undefined,
        clear_password: clearPassword,
      });
      success("Image SSH settings", "Settings saved.");
      onClose();
    } catch (error) {
      setError(error.message);
    } finally {
      setPassword("");
      setSaving(false);
    }
  }

  return (
    <Modal isOpen onClose={saving ? undefined : onClose} title="Image SSH settings">
      <p className="text-sm text-muted-foreground">{image.name}</p>
      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      {settings === undefined && !error && <p role="status">Loading SSH settings…</p>}
      {settings !== undefined && (
        <form onSubmit={save} className="space-y-4">
          <Field>
            <FieldLabel htmlFor="image-ssh-user">SSH username</FieldLabel>
            <Input id="image-ssh-user" autoComplete="off" value={username} onChange={(event) => setUsername(event.target.value)} required={!clearPassword} maxLength={64} disabled={saving} />
          </Field>
          <Field>
            <FieldLabel htmlFor="image-ssh-password">SSH password</FieldLabel>
            <Input id="image-ssh-password" type="password" autoComplete="new-password" value={password} onChange={(event) => setPassword(event.target.value)} maxLength={1024} disabled={saving || clearPassword} />
            <FieldDescription>
              {settings?.password_configured
                ? "Password configured. Enter a new password to replace it. Changing the username clears the old password."
                : "Optional. Administrators can use the saved password for immediate power actions."}
            </FieldDescription>
          </Field>
          {settings && (
            <label className="flex items-center gap-2 text-sm">
              <input type="checkbox" checked={clearPassword} disabled={saving} onChange={(event) => { setClearPassword(event.target.checked); setPassword(""); }} />
              {username.trim() ? "Remove saved password" : "Remove saved SSH settings"}
            </label>
          )}
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" disabled={saving} onClick={onClose}>Cancel</Button>
            <Button type="submit" loading={saving} disabled={!username.trim() && !clearPassword}>Save</Button>
          </div>
        </form>
      )}
    </Modal>
  );
}
