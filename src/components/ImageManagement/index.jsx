import { buttonVariants } from "@/components/ui/button-variants";
import { Skeleton } from "@/components/ui/skeleton";
import { Card as ShadcnCard, CardContent, CardDescription, CardTitle } from "@/components/ui/card";
import { Download, File, PlusCircle, Terminal, Wrench } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { useAuth } from "@/contexts/auth";
import { Link } from "react-router-dom";
import { useAppStore } from "../../store/useAppStore";
import { Button, PageHeader } from "@/components/ui";
import { scanAndImportImages } from "@/api/modules/images";
import { useToastStore } from "@/store/useToastStore";
import UploadImageDialog from "./UploadImageDialog";
import CreateImageModal from "./CreateImageModal";
import { ImagesList } from "./ImagesList";
import WindowsServicingModal from "./WindowsServicingModal";
import LinuxImageBuilderModal from "./LinuxImageBuilderModal";

const ADMIN_HINT_ID = "image-admin-actions-hint";

const ImageManagement = () => {
  const imageCatalog = useAppStore((state) => state.imageCatalog);
  const mastersError = useAppStore((state) => state.mastersError);
  const mastersLoaded = useAppStore((state) => state.mastersLoaded);
  const datasets = useAppStore((state) => state.datasets);
  const zpools = useAppStore((state) => state.zpools);
  const fetchMasters = useAppStore((state) => state.fetchMasters);
  const fetchDatasets = useAppStore((state) => state.fetchDatasets);
  const fetchImages = useAppStore((state) => state.fetchImages);
  const { error, success } = useToastStore();
  const { user } = useAuth();
  const isAdmin = user?.role === "admin";
  const [activeTool, setActiveTool] = useState(null);
  const [importing, setImporting] = useState(false);
  const activePool = zpools[0];
  const refreshCatalog = useCallback(
    () => Promise.all([fetchMasters(), fetchImages()]),
    [fetchMasters, fetchImages],
  );
  const closeTool = (tool) => setActiveTool((current) => current === tool ? null : current);

  // Check if there are any image disks (datasets with org.diskless:type=image)
  const hasImageDisk = datasets.some(
    (dataset) =>
      dataset.disk_type && dataset.disk_type.toLowerCase() === "image"
  );

  const handleCreateImage = () => {
    if (hasImageDisk) {
      setActiveTool("create");
    }
  };

  const handleImportExisting = async () => {
    setImporting(true);
    try {
      const result = await scanAndImportImages();
      await refreshCatalog();
      if (activePool) {
        await fetchDatasets(activePool);
      }
      success(
        "Import Images",
        `Scanned ZFS pool: ${result?.imported_masters ?? 0} image(s) and ${
          result?.imported_snapshots ?? 0
        } snapshot(s) imported.`
      );
    } catch (e) {
      error("Import Images", `Failed to scan for existing images: ${e}`);
    } finally {
      setImporting(false);
    }
  };

  useEffect(() => {
    if (activePool) {
      fetchDatasets(activePool);
    }
  }, [activePool, fetchDatasets]);

  return (
    <div className="flex flex-col gap-5">
      <PageHeader
        title="Images"
        description="Boot images, snapshots, and the drivers that make them portable."
        actions={
          <div data-testid="image-page-actions" className="grid w-full grid-cols-2 gap-2 sm:flex sm:w-auto sm:flex-wrap sm:items-center">
            <Button
              className="w-full sm:w-auto"
              variant="outline"
              onClick={() => setActiveTool("windows")}
              icon={Wrench}
              disabled={!isAdmin}
              aria-describedby={isAdmin ? undefined : ADMIN_HINT_ID}
              title={isAdmin ? "Prepare a Windows WIM for diskless network boot" : "Administrator required"}
            >
              Windows Servicing
            </Button>
            <Button
              className="w-full sm:w-auto"
              variant="outline"
              onClick={() => setActiveTool("linux")}
              icon={Terminal}
              disabled={!isAdmin || !hasImageDisk}
              aria-describedby={isAdmin ? undefined : ADMIN_HINT_ID}
              title={
                !isAdmin
                  ? "Administrator required"
                  : !hasImageDisk
                    ? "Create an image disk first"
                    : "Create a bootable Linux iSCSI image from an uploaded Linux ISO"
              }
            >
              Linux Image Builder
            </Button>
            <Button
              className="w-full sm:w-auto"
              variant="ghost"
              onClick={handleImportExisting}
              icon={Download}
              disabled={importing}
              title="Scan the ZFS pool and register existing boot images and snapshots"
            >
              {importing ? "Scanning..." : "Import Existing"}
            </Button>
            {isAdmin && (
              <Button
                variant="outline"
                disabled={!hasImageDisk}
                title={hasImageDisk ? undefined : "Create an image disk first"}
                onClick={() => setActiveTool("upload")}
              >
                Upload image
              </Button>
            )}
            {imageCatalog.length > 0 && (
              <Button
                className="w-full sm:w-auto"
                variant="primary"
                onClick={handleCreateImage}
                icon={PlusCircle}
                disabled={!hasImageDisk}
                title={
                  !hasImageDisk
                    ? "No image disk found. Create an image disk first."
                    : "Create Image"
                }
              >
                Create Image
              </Button>
            )}
            {!isAdmin && (
              <p id={ADMIN_HINT_ID} className="col-span-2 text-xs text-muted-foreground sm:basis-full sm:text-right">
                Administrator required for Windows Servicing and Linux Image Builder.
              </p>
            )}
          </div>
        }/>
      <div className="space-y-5">
        {mastersError && (
          <div role="alert" className="flex items-center justify-between gap-4 rounded-lg border border-destructive/40 bg-destructive/5 p-4 text-sm">
            <span>{mastersError}</span>
            <Button variant="outline" onClick={() => fetchMasters()}>Retry</Button>
          </div>
        )}
        {imageCatalog.length === 0 && !mastersError && !mastersLoaded && (
          <div role="status" aria-label="Loading images" className="space-y-3">
            <Skeleton className="h-16 w-full" />
            <Skeleton className="h-16 w-full" />
            <Skeleton className="h-16 w-full" />
          </div>
        )}
        {imageCatalog.length === 0 && !mastersError && mastersLoaded ? (
          <ShadcnCard className="border-dashed shadow-none">
            <CardContent className="flex flex-col gap-4 items-center text-center px-6 py-14">
              <div className="flex size-16 items-center justify-center rounded-2xl border border-primary/15 bg-primary/10">
                <File className="size-6 text-primary" />
              </div>
              <CardTitle className="text-xl mb-1">No images available</CardTitle>
              <CardDescription className="max-w-md mb-2">
                {!hasImageDisk
                  ? "No image disk found. Create an image disk first in the Disks Management section."
                  : "Create your first boot image for clients to stream."}
              </CardDescription>
              <Button
                variant="primary"
                onClick={handleCreateImage}
                icon={PlusCircle}
                disabled={!hasImageDisk}
              >
                Create Image
              </Button>
              {!hasImageDisk && (
                <Link to="/disks" className={buttonVariants({ variant: "link" })}>
                  Create an image disk first.
                </Link>
              )}
            </CardContent>
          </ShadcnCard>
        ) : null}
        {imageCatalog.length > 0 && <ImagesList masters={imageCatalog} canManageSsh={isAdmin} />}
      </div>
      {isAdmin && activeTool === "upload" && (
        <UploadImageDialog onClose={() => closeTool("upload")} onUploaded={refreshCatalog} />
      )}
      {activeTool === "create" && (
        <CreateImageModal
          openImageCreateModal
          setOpenImageCreateModal={(open) => !open && closeTool("create")}
        />
      )}
      <WindowsServicingModal
        isOpen={activeTool === "windows"}
        onClose={() => closeTool("windows")}
        onPrepared={refreshCatalog}
      />
      {isAdmin && (
        <LinuxImageBuilderModal
          isOpen={activeTool === "linux"}
          onClose={() => closeTool("linux")}
          onChanged={refreshCatalog}
        />
      )}
    </div>
  );
};

export default ImageManagement;
