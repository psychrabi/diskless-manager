import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { listImageVersions } from "@/api/modules/images";
import { useCallback } from "react";
import { useRefreshableData } from "@/hooks/useRefreshableData";

function NoImageVersions() {
  return (
    <p className="py-6 text-center text-sm text-muted-foreground">
      No image versions are available yet.
    </p>
  );
}

function ImageVersionList({ baseName }) {
  const loadVersions = useCallback(async () => {
    const published = await listImageVersions(baseName);
    return Array.isArray(published) ? published : [];
  }, [baseName]);
  const { data: versions, error } = useRefreshableData(loadVersions);
  if (error) {
    return (
      <p role="alert" className="py-6 text-center text-sm text-destructive">
        {error.message || String(error)}
      </p>
    );
  }
  if (!versions) {
    return (
      <p role="status" className="py-6 text-center text-sm text-muted-foreground">
        Loading versions…
      </p>
    );
  }
  if (!versions.length) return <NoImageVersions />;
  return (
    <ul className="divide-y" data-testid="image-versions">
      {versions.map((version) => (
        <li key={version.id} className="py-3">
          <div className="flex flex-wrap items-center gap-2">
            <span className="font-medium">{version.version}</span>
            {version.is_pinned && (
              <span className="rounded border px-1.5 text-xs text-muted-foreground">
                Pinned
              </span>
            )}
            {version.is_locked && (
              <span className="rounded border px-1.5 text-xs text-muted-foreground">
                Locked
              </span>
            )}
          </div>
          <div className="text-sm text-muted-foreground">{version.name}</div>
          {version.source_description && (
            <div className="text-xs text-muted-foreground">
              {version.source_description}
            </div>
          )}
          {(version.published_by || version.published_at) && (
            <div className="text-xs text-muted-foreground">
              Published{version.published_by ? ` by ${version.published_by}` : ""}
              {version.published_at ? ` · ${version.published_at}` : ""}
            </div>
          )}
        </li>
      ))}
    </ul>
  );
}

/**
 * Read-only browser for the versions published from verified servicing
 * clones (ADR 0009). Publishing itself happens in the Windows servicing
 * workflow; this view only reports what exists for one base image.
 */
export default function ImageVersionModal({
  openVersionModal,
  setOpenVersionModal,
  selectedImage,
}) {
  const baseName = selectedImage?.name ?? selectedImage ?? "";
  return (
    <Dialog
      open={Boolean(openVersionModal)}
      onOpenChange={(nextOpen) => {
        if (!nextOpen) {
          setOpenVersionModal(false);
        }
      }}
    >
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle>
            Image versions{baseName ? ` · ${baseName}` : ""}
          </DialogTitle>
          <DialogDescription>
            Versions published from verified servicing clones. Publishing never
            renames the source image or moves an assigned client.
          </DialogDescription>
        </DialogHeader>
        {openVersionModal && (baseName
          ? <ImageVersionList key={baseName} baseName={baseName} />
          : <NoImageVersions />)}
      </DialogContent>
    </Dialog>
  );
}
