import { useMasterManager } from "@/hooks/useMasterManager";
import {
  Button,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import {
  Boxes,
  Copy,
  Edit,
  History,
  Layers,
  Maximize2,
  MoreHorizontal,
  PlusCircle,
  Search,
  SearchX,
  ShieldCheck,
  Star,
  Terminal,
  Trash2,
  Monitor,
} from "lucide-react";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { useCallback, useMemo, useState } from "react";
import CreateSnapshotModal from "./CreateSnapshotModal";
import ImageHealthDialog from "./ImageHealthDialog";
import ImageSshModal from "./ImageSshModal";
import RenameImageModal from "./RenameImageModal";
import ResizeImageModal from "./ResizeImageModal";
import { SnapshotsList } from "./SnapshotsList";
import ImageVersionModal from "./ImageVersionModal";
import CopyImageModal from "./CopyImageModal";
import { cn } from "@/lib/utils";

const isWindowsImage = (master) =>
  master.os_type === "windows" || /windows/i.test(`${master.name} ${master.path}`);

const isLinuxImage = (master) =>
  master.os_type === "linux" ||
  /linux|ubuntu|fedora|kubuntu|nobara|pop[_-]?os|debian|arch/i.test(
    `${master.name} ${master.path}`
  );

const FILTERS = [
  { id: "all", label: "All" },
  { id: "windows", label: "Windows" },
  { id: "linux", label: "Linux" },
];

export const ImagesList = ({ masters, canManageSsh }) => {
  const { setDefaultMaster, handleDeleteImage } = useMasterManager();
  const [openSnapshotCreateModal, setOpenSnapshotCreateModal] = useState(false);
  const [selectedImage, setSelectedImage] = useState("");
  const [openRenameModal, setOpenRenameModal] = useState(false);
  const [resizeTarget, setResizeTarget] = useState(null);
  const [recoveryImageName, setRecoveryImageName] = useState(null);
  const [sshImage, setSshImage] = useState(null);
  const [healthImage, setHealthImage] = useState(null);
  const [openVersionModal, setOpenVersionModal] = useState(false);
  const [openCopyModal, setOpenCopyModal] = useState(false);
  const [query, setQuery] = useState("");
  const [osFilter, setOsFilter] = useState("all");

  const handleCreateSnapshot = useCallback((image) => {
    setSelectedImage(image);
    setOpenSnapshotCreateModal(true);
  }, []);

  const handleRenameImage = useCallback((image) => {
    setSelectedImage(image);
    setOpenRenameModal(true);
  }, []);

  const filteredMasters = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return masters.filter((master) => {
      if (osFilter === "windows" && !isWindowsImage(master)) return false;
      if (osFilter === "linux" && !isLinuxImage(master)) return false;
      if (!needle) return true;
      return `${master.name} ${master.path} ${master.clone_origin ?? ""}`.toLowerCase().includes(needle);
    });
  }, [masters, osFilter, query]);

  const recoveryImage = masters.find(
    (master) => master.name === recoveryImageName
  );

  return (
    <>
      <div className="table-panel">
        <div className="flex flex-col gap-3 border-b border-border/70 p-4 sm:flex-row sm:items-center sm:justify-between">
          <div className="relative w-full sm:max-w-xs">
            <Search className="pointer-events-none absolute top-1/2 left-3 size-3.5 -translate-y-1/2 text-muted-foreground" aria-hidden="true" />
            <Input
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder="Search images, paths, or origins…"
              aria-label="Search images"
              className="h-9 rounded-lg border-border/80 bg-background pl-9 text-[12px] shadow-none"
            />
          </div>
          <div className="flex flex-wrap items-center gap-1">
            {FILTERS.map((filter) => (
              <button
                key={filter.id}
                type="button"
                onClick={() => setOsFilter(filter.id)}
                aria-pressed={osFilter === filter.id}
                className={cn(
                  "h-8 rounded-lg px-2.5 text-[11px] font-medium transition-colors",
                  osFilter === filter.id
                    ? "bg-primary/10 text-primary"
                    : "text-muted-foreground hover:bg-muted hover:text-foreground"
                )}
              >
                {filter.label}
              </button>
            ))}
            <span className="ml-1 text-[11px] tabular-nums text-muted-foreground sm:ml-2">
              {filteredMasters.length} of {masters.length}
            </span>
          </div>
        </div>

        {filteredMasters.length === 0 ? (
          <div className="flex flex-col items-center justify-center py-16 text-center">
            <span className="flex size-11 items-center justify-center rounded-full border border-border/80 bg-muted/40">
              <SearchX className="size-5 text-muted-foreground" aria-hidden="true" />
            </span>
            <p className="mt-3 text-sm font-medium">No images match this view</p>
            <p className="mt-1 text-xs text-muted-foreground">Try a different OS filter or search term.</p>
          </div>
        ) : (
          <Table aria-label="Images" className="block md:table">
            <TableHeader className="hidden md:table-header-group">
              <TableRow className="bg-muted/20 hover:bg-transparent">
                <TableHead className="h-9 px-4 text-[10px] font-semibold tracking-[0.08em] uppercase text-muted-foreground">Image</TableHead>
                <TableHead className="h-9 text-[10px] font-semibold tracking-[0.08em] uppercase text-muted-foreground">Size</TableHead>
                <TableHead className="h-9 text-[10px] font-semibold tracking-[0.08em] uppercase text-muted-foreground">Status</TableHead>
                <TableHead className="h-9 px-4 text-right text-[10px] font-semibold tracking-[0.08em] uppercase text-muted-foreground">Actions</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody className="block md:table-row-group">
              {filteredMasters.map((master) => {
                const windows = isWindowsImage(master);
                const OsIcon = windows ? Monitor : isLinuxImage(master) ? Terminal : Layers;
                return (
                  <TableRow key={master.id} className="group grid grid-cols-[1fr_auto] items-center gap-x-3 border-border/60 px-4 py-3 hover:bg-muted/25 md:table-row md:p-0">
                    <TableCell className="col-span-2 min-w-0 whitespace-normal px-0 pb-2 pt-0 md:min-w-48 md:px-4 md:py-3">
                      <div className="flex items-start gap-3">
                        <span className={cn(
                          "flex size-9 shrink-0 items-center justify-center rounded-xl border",
                          windows
                            ? "border-info/15 bg-info/10 text-info"
                            : "border-primary/15 bg-primary/10 text-primary"
                        )}>
                          <OsIcon className="size-4" aria-hidden="true" />
                        </span>
                        <div className="min-w-0">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="text-sm font-semibold text-foreground">{master.name}</span>
                            {master.is_default && (
                              <Badge variant="secondary" className="gap-1">
                                <Star className="size-3" />
                                Default
                              </Badge>
                            )}
                          </div>
                          <p className="mt-0.5 break-all font-mono-data text-xs text-muted-foreground">{master.path}</p>
                          {master.clone_origin && (
                            <p className="mt-0.5 break-all text-xs text-muted-foreground">
                              Depends on {master.clone_origin}
                            </p>
                          )}
                          <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
                            {master.status === "missing" && (
                              <span className="text-[10px] text-destructive" role="status">
                                Missing from storage. Delete its snapshots first.
                              </span>
                            )}
                            {master.status === "failed" && (
                              <span className="text-[10px] text-destructive" role="status">
                                Linux image build failed. Delete this partial image before trying again.
                              </span>
                            )}
                          </div>
                        </div>
                      </div>
                    </TableCell>
                    <TableCell className="px-0 py-0 font-mono-data text-xs tabular-nums text-muted-foreground md:px-3 md:py-3">
                      {master.size_gb} GB
                    </TableCell>
                    <TableCell className="justify-self-end px-0 py-0 md:px-3 md:py-3">
                      <Badge variant={master.status === "ready" ? "success" : "destructive"} className="gap-1.5">
                        <span className="size-1.5 rounded-full bg-current" />
                        {master.status === "missing" ? "Missing" : master.status === "failed" ? "Build failed" : master.status === "ready" ? "Available" : master.status}
                      </Badge>
                    </TableCell>
                    <TableCell className="col-span-2 px-0 pb-0 pt-3 md:px-3 md:py-3">
                      {master.parent_id != null ? "—" : (
                      <div className="flex flex-wrap items-center gap-1.5 md:justify-end">
                        <Button
                          variant="outline"
                          size="sm"
                          icon={History}
                          className="hidden md:inline-flex"
                          onClick={() => setRecoveryImageName(master.name)}
                          title={`Snapshots for ${master.name}`}
                        >
                          Snapshots ({master.snapshots?.length ?? 0})
                        </Button>
                        <Button
                          variant="outline"
                          size="sm"
                          icon={Boxes}
                          onClick={() => {
                            setSelectedImage(master);
                            setOpenVersionModal(true);
                          }}
                          title={`Published versions of ${master.name}`}
                        >
                          Versions
                        </Button>
                        <DropdownMenu>
                          <DropdownMenuTrigger
                            render={
                              <Button
                                variant="outline"
                                size="sm"
                                icon={MoreHorizontal}
                                aria-label={`More actions for ${master.name}`}
                              />
                            }
                          >
                            <span className="md:hidden">Snapshots ({master.snapshots?.length ?? 0}) &amp; more</span><span className="hidden md:inline">More actions</span>
                          </DropdownMenuTrigger>
                          <DropdownMenuContent align="end" className="min-w-44">
                            <DropdownMenuItem className="md:hidden" onClick={() => setRecoveryImageName(master.name)}>
                              <History /> Snapshots ({master.snapshots?.length ?? 0})
                            </DropdownMenuItem>
                            <DropdownMenuItem
                              onClick={() => setDefaultMaster(master.name)}
                              disabled={master.is_default || master.status !== "ready"}
                            >
                              <Star />
                              {master.is_default ? "Default image" : "Set as default"}
                            </DropdownMenuItem>
                            <DropdownMenuItem onClick={() => setHealthImage(master)}>
                              <ShieldCheck />
                              Check health
                            </DropdownMenuItem>
                            <DropdownMenuItem
                              onClick={() => handleCreateSnapshot(master)}
                              disabled={master.status !== "ready"}
                            >
                              <PlusCircle />
                              New snapshot
                            </DropdownMenuItem>
                            {canManageSsh && master.status === "ready" && (
                              <DropdownMenuItem onClick={() => setSshImage(master)}>
                                <Terminal />
                                SSH settings
                              </DropdownMenuItem>
                            )}
                            <DropdownMenuItem onClick={() => handleRenameImage(master)}>
                              <Edit />
                              Rename image
                            </DropdownMenuItem>
                            <DropdownMenuItem
                              onClick={() => setResizeTarget(master)}
                              disabled={master.status !== "ready"}
                            >
                              <Maximize2 />
                              Increase size
                            </DropdownMenuItem>
                            <DropdownMenuItem
                              onClick={() => {
                                setSelectedImage(master);
                                setOpenCopyModal(true);
                              }}
                              disabled={master.status !== "ready"}
                            >
                              <Copy />
                              Copy image
                            </DropdownMenuItem>
                            <DropdownMenuSeparator />
                            <DropdownMenuItem
                              variant="destructive"
                              onClick={() => handleDeleteImage(master)}
                            >
                              <Trash2 />
                              Delete image
                            </DropdownMenuItem>
                          </DropdownMenuContent>
                        </DropdownMenu>
                      </div>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
      </div>

      <Dialog
        open={Boolean(recoveryImageName)}
        onOpenChange={(open) => !open && setRecoveryImageName(null)}
      >
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-3xl">
          <DialogHeader>
            <DialogTitle>
              Snapshots{recoveryImage ? ` · ${recoveryImage.name}` : ""}
            </DialogTitle>
            <DialogDescription>
              Review the snapshot chain and restore this image to an earlier point.
            </DialogDescription>
          </DialogHeader>
          {recoveryImage?.snapshots?.length ? (
            <SnapshotsList master={recoveryImage} />
          ) : (
            <p className="py-6 text-center text-sm text-muted-foreground">
              No snapshots are available for this image.
            </p>
          )}
        </DialogContent>
      </Dialog>

      {openSnapshotCreateModal && (
        <CreateSnapshotModal
          openSnapshotCreateModal={openSnapshotCreateModal}
          setOpenSnapshotCreateModal={setOpenSnapshotCreateModal}
          selectedImage={selectedImage}
        />
      )}
      {sshImage && <ImageSshModal image={sshImage} onClose={() => setSshImage(null)} />}
      {openRenameModal && (
        <RenameImageModal
          openRenameModal={openRenameModal}
          setOpenRenameModal={setOpenRenameModal}
          selectedImage={selectedImage}
        />
      )}
      {resizeTarget && (
        <ResizeImageModal
          openResizeModal={Boolean(resizeTarget)}
          setOpenResizeModal={(open) => {
            if (!open) setResizeTarget(null);
          }}
          selectedImage={resizeTarget}
        />
      )}
      {openCopyModal && (
        <CopyImageModal
          openCopyModal={openCopyModal}
          setOpenCopyModal={setOpenCopyModal}
          selectedImage={selectedImage}
        />
      )}
      {openVersionModal && (
        <ImageVersionModal
          openVersionModal={openVersionModal}
          setOpenVersionModal={setOpenVersionModal}
          selectedImage={selectedImage}
        />
      )}
      <ImageHealthDialog
        open={Boolean(healthImage)}
        onOpenChange={(nextOpen) => !nextOpen && setHealthImage(null)}
        image={healthImage}
      />
    </>
  );
};
