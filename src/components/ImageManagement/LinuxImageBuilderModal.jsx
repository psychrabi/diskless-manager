import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listInstallerMedia } from "@/api/modules/installerMedia";
import {
  buildLinuxImage,
  listLinuxImageOperations,
  preflightLinuxImageBuild,
} from "@/api/modules/linuxImageBuilder";
import { Button, Modal } from "@/components/ui";
import { DialogFooter } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { useRefreshableData } from "@/hooks/useRefreshableData";
import { useToastStore } from "@/store/useToastStore";
import LinuxImageProgress from "./LinuxImageProgress";

const TITLE = "Linux Image Builder";
const POLL_INTERVAL_MS = 1000;
const EMPTY_OPERATIONS = [];
const STOPPED_TRACKING = "The server no longer reports this build, probably because it restarted. Check the image list before trying again.";

// Builds whose end was already announced. This outlives the dialog because the
// request that started a build can finish after the page was left and reopened.
const announcedBuilds = new Set();

async function loadOperations() {
  const operations = await listLinuxImageOperations();
  return Array.isArray(operations) ? operations : EMPTY_OPERATIONS;
}

/** crypto.randomUUID is unavailable when the server is opened over LAN HTTP. */
function newProgressId() {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return hex.replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}

export default function LinuxImageBuilderModal({ isOpen, onClose, onChanged }) {
  const [media, setMedia] = useState([]);
  const [mediaLoading, setMediaLoading] = useState(true);
  const [mediaId, setMediaId] = useState("");
  const [name, setName] = useState("");
  const [sizeGb, setSizeGb] = useState("50");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [sudoUser, setSudoUser] = useState(true);
  const [preflight, setPreflight] = useState(null);
  const [confirmed, setConfirmed] = useState(false);
  // Progress IDs of this dialog's own unanswered requests.
  const [checkId, setCheckId] = useState(null);
  const [ownBuild, setOwnBuild] = useState(null);
  const checking = checkId !== null;
  const building = ownBuild !== null;
  const [operationError, setOperationError] = useState("");
  const { success, error } = useToastStore();

  // Keeps polling until the server has listed and then ended this operation.
  const pendingId = useRef(null);
  const shouldPoll = useCallback(
    (operations) => pendingId.current !== null
      || (operations?.some((operation) => operation.state === "running") ?? false),
    [],
  );
  // Loaded even while the dialog is closed: a build goes on in the background,
  // and its end must still be announced and refresh the image list.
  const { data, error: progressError, reload } = useRefreshableData(loadOperations, {
    pollIntervalMs: POLL_INTERVAL_MS,
    shouldPoll,
  });
  const operations = data ?? EMPTY_OPERATIONS;
  const builds = operations.filter((operation) => operation.kind === "build");
  const latestFinished = builds.find((build) => build.state !== "running");
  const shownBuilds = builds.filter((build) => build.state === "running" || build === latestFinished);
  const ownBuildListed = builds.some((build) => build.id === ownBuild?.id);

  // The build that closes the dialog when it succeeds, unless the user closed it.
  const closesDialog = useRef(null);
  const runningBuilds = useRef(new Map());
  const handledData = useRef(null);

  const announceBuild = useCallback(({ id, image_name: imageName, error: failure }) => {
    runningBuilds.current.delete(id);
    if (pendingId.current === id) pendingId.current = null;
    setOwnBuild((current) => (current?.id === id ? null : current));
    if (announcedBuilds.has(id)) return;
    announcedBuilds.add(id);
    if (failure) {
      error(TITLE, `${imageName}: ${failure}`);
    } else {
      success(TITLE, `${imageName} is ready for iSCSI boot.`);
    }
    void onChanged?.();
    if (!failure && closesDialog.current === id) {
      closesDialog.current = null;
      setPassword("");
      setMediaLoading(true);
      onClose?.();
    }
  }, [error, success, onChanged, onClose]);

  useEffect(() => {
    if (data === null || data === handledData.current) return;
    handledData.current = data;
    const listed = new Map(data.map((operation) => [operation.id, operation]));
    for (const [id, build] of [...runningBuilds.current]) {
      const current = listed.get(id);
      if (current?.state === "running") continue;
      announceBuild(current ?? { ...build, error: STOPPED_TRACKING });
      if (!current) setOperationError(STOPPED_TRACKING);
    }
    for (const operation of data) {
      if (operation.kind === "build" && operation.state === "running" && !announcedBuilds.has(operation.id)) {
        runningBuilds.current.set(operation.id, operation);
      }
    }
  }, [data, announceBuild]);

  useEffect(() => {
    if (isOpen) void reload();
  }, [isOpen, reload]);

  const linuxIsos = useMemo(
    () => media.filter((item) => item.media_type === "linux_iso" && item.validation_state === "valid"),
    [media],
  );
  const numericSize = Number(sizeGb);
  const canCheck = !mediaLoading && !checking && mediaId && Number.isInteger(numericSize) && numericSize >= 20;
  const canBuild = canCheck && preflight && !building && name.trim() && username.trim() && password && confirmed;

  useEffect(() => {
    if (!isOpen) return undefined;
    let active = true;
    listInstallerMedia()
      .then((items) => {
        if (!active) return;
        const isos = Array.isArray(items) ? items : [];
        setMedia(isos);
        const firstIso = isos.find((item) => item.media_type === "linux_iso" && item.validation_state === "valid");
        setMediaId((current) => current || firstIso?.id || "");
      })
      .catch((cause) => {
        if (active) error("Linux Image Builder", cause?.message || String(cause));
      })
      .finally(() => {
        if (active) setMediaLoading(false);
      });
    return () => { active = false; };
  }, [isOpen, error]);

  const invalidatePreflight = () => {
    setPreflight(null);
    setConfirmed(false);
    setOperationError("");
  };

  const checkIso = async () => {
    const id = newProgressId();
    pendingId.current = id;
    setCheckId(id);
    invalidatePreflight();
    try {
      const result = await preflightLinuxImageBuild({
        media_id: mediaId,
        size_gb: numericSize,
        progress_id: id,
      });
      setPreflight(result);
    } catch (cause) {
      setOperationError(cause?.message || String(cause));
    } finally {
      pendingId.current = null;
      setCheckId(null);
    }
  };

  const build = async () => {
    const id = newProgressId();
    const imageName = name.trim();
    pendingId.current = id;
    closesDialog.current = id;
    setOwnBuild({ id, name: imageName });
    setOperationError("");
    try {
      const image = await buildLinuxImage({
        media_id: mediaId,
        name: imageName,
        size_gb: numericSize,
        username: username.trim(),
        password,
        sudo_user: sudoUser,
        confirm_create: true,
        progress_id: id,
      });
      announceBuild({ id, image_name: image.name });
    } catch (cause) {
      // The request can end before the build does, for example when the
      // connection drops, so the server's record decides.
      const current = await loadOperations().catch(() => null);
      const operation = current?.find((item) => item.id === id);
      if (!current || operation?.state === "running") {
        // Still building, or the server cannot be asked right now. Polling
        // follows the build from here and announces how it ends.
        runningBuilds.current.set(id, operation ?? { id, image_name: imageName });
      } else if (operation) {
        announceBuild(operation);
      } else {
        const failure = cause?.message || String(cause);
        setOperationError(failure);
        announceBuild({ id, image_name: imageName, error: failure });
      }
    }
    void reload();
  };

  const close = () => {
    if (checking) return;
    closesDialog.current = null;
    setPassword("");
    setMediaLoading(true);
    onClose?.();
  };

  return (
    <Modal isOpen={isOpen} onClose={close} title="Build Linux iSCSI Image" size="lg">
      <div className="space-y-4">
        {building && !ownBuildListed && (
          <LinuxImageProgress label={`Build of ${ownBuild.name}`} operation={null} />
        )}
        {shownBuilds.map((build) => (
          <LinuxImageProgress key={build.id} label={`Build of ${build.image_name}`} operation={build} />
        ))}
        {(building || checking || shownBuilds.some((build) => build.state === "running")) && progressError && (
          <p className="text-xs text-muted-foreground">
            Progress could not be updated and may be out of date. Trying again…
          </p>
        )}
        {building && (
          <p className="text-sm text-muted-foreground">
            The server builds the image on its own. You can close this dialog or the browser and come back later.
          </p>
        )}

        {!building && (
          <>
            <div className="space-y-1.5">
              <label className="text-sm font-medium" htmlFor="linux-builder-iso">Linux ISO</label>
              <NativeSelect
                id="linux-builder-iso"
                value={mediaId}
                disabled={mediaLoading || checking || linuxIsos.length === 0}
                onChange={(event) => { setMediaId(event.target.value); invalidatePreflight(); }}
              >
                <NativeSelectOption value="">{mediaLoading ? "Loading installer media…" : "Select an uploaded Linux ISO"}</NativeSelectOption>
                {linuxIsos.map((item) => <NativeSelectOption key={item.id} value={item.id}>{item.display_name}</NativeSelectOption>)}
              </NativeSelect>
              {linuxIsos.length === 0 && !mediaLoading && (
                <p className="text-xs text-muted-foreground">Upload a structurally valid Linux ISO under Installer Media first.</p>
              )}
            </div>

            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <label className="text-sm font-medium" htmlFor="linux-builder-name">Image name</label>
                <Input
                  id="linux-builder-name"
                  value={name}
                  onChange={(event) => { setName(event.target.value); setConfirmed(false); }}
                  placeholder="ubuntu-workstations"
                  disabled={checking}
                />
              </div>
              <div className="space-y-1.5">
                <label className="text-sm font-medium" htmlFor="linux-builder-size">Size (GiB)</label>
                <Input
                  id="linux-builder-size"
                  type="number"
                  min="20"
                  step="1"
                  value={sizeGb}
                  onChange={(event) => { setSizeGb(event.target.value); invalidatePreflight(); }}
                  disabled={checking}
                />
              </div>
            </div>

            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <label className="text-sm font-medium" htmlFor="linux-builder-username">First-boot username</label>
                <Input
                  id="linux-builder-username"
                  autoComplete="username"
                  value={username}
                  onChange={(event) => { setUsername(event.target.value); setConfirmed(false); }}
                  disabled={checking}
                />
              </div>
              <div className="space-y-1.5">
                <label className="text-sm font-medium" htmlFor="linux-builder-password">First-boot password</label>
                <Input
                  id="linux-builder-password"
                  type="password"
                  autoComplete="new-password"
                  value={password}
                  onChange={(event) => { setPassword(event.target.value); setConfirmed(false); }}
                  disabled={checking}
                />
              </div>
            </div>
            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                className="accent-primary"
                checked={sudoUser}
                disabled={checking}
                onChange={(event) => { setSudoUser(event.target.checked); setConfirmed(false); }}
              />
              Grant this account sudo access
            </label>

            <div className="rounded-lg border border-border bg-muted/30 p-3 text-sm text-muted-foreground">
              The builder supports Ubuntu/Kubuntu, Pop!_OS, Fedora/Nobara, and CachyOS live ISOs. Secure Boot must be disabled on clients.
              The resulting image uses the client's iBFT data, so it does not store a client NIC or iSCSI identity.
            </div>

            {preflight && (
              <p role="status" className="rounded-lg border border-success/30 bg-success/5 p-3 text-sm">
                ISO preflight passed: {preflight.distro} · target size {preflight.target_size_gb} GiB.
              </p>
            )}
            {checking && (
              <LinuxImageProgress
                label="ISO check"
                operation={operations.find((operation) => operation.id === checkId) ?? null}
              />
            )}
            {operationError && <p role="alert" className="text-sm text-destructive">{operationError}</p>}

            <Button variant="outline" onClick={checkIso} disabled={!canCheck} loading={checking}>
              {checking ? "Checking ISO…" : "Check ISO"}
            </Button>

            {preflight && (
              <label className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/5 p-3 text-sm">
                <input
                  type="checkbox"
                  className="mt-1 accent-destructive"
                  checked={confirmed}
                  onChange={(event) => setConfirmed(event.target.checked)}
                />
                <span>
                  Create a new {sizeGb} GiB ZFS image named <strong>{name.trim() || "(enter a name)"}</strong> with login <strong>{username.trim() || "(enter a username)"}</strong>{sudoUser ? " and sudo access" : ""}. The builder will partition and format that new image. If the build fails, the partial image will remain listed so it can be deleted.
                </span>
              </label>
            )}

          </>
        )}

        <DialogFooter>
          <Button variant="ghost" onClick={close} disabled={checking}>
            {building ? "Keep building in the background" : "Cancel"}
          </Button>
          {!building && (
            <Button variant="primary" onClick={build} disabled={!canBuild}>Build Image</Button>
          )}
        </DialogFooter>
      </div>
    </Modal>
  );
}
