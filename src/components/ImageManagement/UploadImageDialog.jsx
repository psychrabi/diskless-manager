import { useEffect, useState } from "react";
import { useBlocker } from "react-router-dom";
import { uploadImage } from "@/api/modules/images";
import { Button } from "@/components/ui";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";

export default function UploadImageDialog({ onClose, onUploaded }) {
  const [progress, setProgress] = useState(null);
  const [error, setError] = useState("");
  const busy = progress !== null;
  const blocker = useBlocker(busy);

  useEffect(() => {
    if (!busy) return;
    function warn(event) {
      event.preventDefault();
      event.returnValue = true;
    }
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [busy]);

  useEffect(() => {
    if (blocker.state !== "blocked") return;
    if (window.confirm("Leave this page while the disk image is being imported? The server may still finish the import.")) {
      blocker.proceed();
    } else {
      blocker.reset();
    }
  }, [blocker]);

  async function submit(event) {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    setError("");
    setProgress(0);
    try {
      await uploadImage({
        name: form.get("name").trim(),
        osType: form.get("os_type"),
        file: form.get("file"),
      }, setProgress);
    } catch (failure) {
      setError(failure.message);
      setProgress(null);
      return;
    }

    onClose();
    await onUploaded();
  }

  return (
    <Dialog open onOpenChange={(open) => !open && !busy && onClose()}>
      <DialogContent showCloseButton={!busy}>
        <DialogHeader>
          <DialogTitle>Upload image</DialogTitle>
          <DialogDescription>
            Choose a self-contained RAW, IMG, VMDK, VHD, VHDX, or QCOW2 disk image.
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={submit} className="space-y-4">
          <label className="block space-y-1 text-sm">
            <span>Image name</span>
            <Input name="name" required maxLength={255} disabled={busy} />
          </label>
          <label className="block space-y-1 text-sm">
            <span>Operating system</span>
            <select name="os_type" disabled={busy} className="block w-full rounded-md border bg-background px-3 py-2">
              <option value="windows">Windows</option>
              <option value="linux">Linux</option>
            </select>
          </label>
          <label className="block space-y-1 text-sm">
            <span>Disk image</span>
            <Input name="file" type="file" accept=".raw,.img,.vmdk,.vhd,.vhdx,.qcow2" required disabled={busy} />
          </label>
          {busy && (
            <div className="space-y-1 text-sm">
              <p role="status">{progress === 1 ? "Converting image…" : `Uploading image… ${Math.floor(progress * 100)}%`}</p>
              {progress < 1 && <progress aria-label="Image upload progress" className="w-full" max={1} value={progress} />}
              <p>Keep this page open until the import finishes.</p>
            </div>
          )}
          {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
          <Button type="submit" disabled={busy}>Upload image</Button>
        </form>
      </DialogContent>
    </Dialog>
  );
}
