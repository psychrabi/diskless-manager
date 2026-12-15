import { windowsUpdates } from "@/schema/windowsUpdates";
import {
  getDriverReadiness,
  listMasters,
  publishImageVersion,
  validateWindowsComputerName,
} from "@/api/modules/images";
import { listBootTests, listDriverRevisions, listNetworkDrivers } from "@/api/modules/networkDrivers";
import {
  getRemoteWindowsServicingCapabilities,
  prepareWindowsImageManaged,
  prepareWindowsImageRemote,
  prepareWindowsImageRemoteCatalog,
} from "@/api/modules/windowsServicing";
import { Modal } from "@/components/ui";
import { useConfirm } from "@/contexts/confirmDialog";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { Network } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { ActionFooter } from "./WindowsServicing/ActionFooter";
import { DriversSection } from "./WindowsServicing/DriversSection";
import { ImageSection } from "./WindowsServicing/ImageSection";
import { BootPolicySection, PersonalizationSection } from "./WindowsServicing/PolicySection";
import { ResultSection } from "./WindowsServicing/ResultSection";
import { WorkerSection } from "./WindowsServicing/WorkerSection";
import {
  DEFAULTS,
  REMEMBER_KEY,
  getCommitBlocker,
  getPublishBlocker,
  getRunBlocker,
  rememberedSettings,
  validateComputerName,
} from "./WindowsServicing/settings";

export default function WindowsServicingModal({ isOpen, onClose, onPrepared }) {
  const configuredDriverInstallStrategy = useAppStore(
    (state) =>
      state.appConfig?.settings?.windows_servicing?.driver_install_strategy ??
      "offline_dism",
  );
  const [saved] = useState(() =>
    rememberedSettings(configuredDriverInstallStrategy),
  );
  // User choices; everything except the SSH credentials can be remembered.
  const [remember, setRemember] = useState(Boolean(saved));
  const [form, setForm] = useState(saved?.form ?? DEFAULTS);
  const [imageMode, setImageMode] = useState(saved?.imageMode ?? "managed");
  const [driverSource, setDriverSource] = useState(saved?.driverSource ?? "catalog");
  const [driverInstallStrategy, setDriverInstallStrategy] = useState(
    saved?.driverInstallStrategy ?? configuredDriverInstallStrategy,
  );
  const [selectedDriverIds, setSelectedDriverIds] = useState(saved?.selectedDriverIds ?? []);
  const [updatePlan, setUpdatePlan] = useState(null);
  // Server and worker data loaded for the current choices.
  const [worker, setWorker] = useState(null);
  const [images, setImages] = useState([]);
  const [drivers, setDrivers] = useState([]);
  const [driversLoading, setDriversLoading] = useState(true);
  const [readiness, setReadiness] = useState(null);
  const [revisions, setRevisions] = useState([]);
  const [testStates, setTestStates] = useState({});
  // Operation progress and outcome.
  const [checking, setChecking] = useState(false);
  const [preparing, setPreparing] = useState(false);
  const [publishSubmitting, setPublishSubmitting] = useState(false);
  const [result, setResult] = useState(null);
  const resultRef = useRef(null);
  const { success, error } = useToastStore();
  const confirm = useConfirm();

  useEffect(() => {
    // `form` changes on every keystroke: debounce the synchronous localStorage
    // write instead of serializing the whole form per character.
    const timer = setTimeout(() => {
      try {
        if (remember) {
          const fields = Object.fromEntries(Object.entries(form).filter(([key]) => key !== "username" && key !== "password"));
          localStorage.setItem(REMEMBER_KEY, JSON.stringify({ form: fields, imageMode, driverSource, driverInstallStrategy, selectedDriverIds }));
        } else {
          localStorage.removeItem(REMEMBER_KEY);
        }
      } catch {
        // Storage may be unavailable; keep the current form in memory.
      }
    }, 300);
    return () => clearTimeout(timer);
  }, [remember, form, imageMode, driverSource, driverInstallStrategy, selectedDriverIds]);

  useEffect(() => {
    if (!isOpen) return undefined;

    let active = true;
    listMasters().then((items) => {
      if (active) setImages(items.filter((image) => image.os_type === "windows" && image.status === "ready"));
    }).catch((err) => {
      if (active) error("Windows Servicing", "Failed to load images: " + (err?.message || String(err)));
    });
    listNetworkDrivers()
      .then((items) => {
        if (active) setDrivers(Array.isArray(items) ? items : []);
      })
      .catch((err) => {
        if (active) {
          setDrivers([]);
          error(
            "Windows Servicing",
            "Failed to load imported network drivers: " +
              (err?.message || String(err))
          );
        }
      })
      .finally(() => {
        if (active) setDriversLoading(false);
      });

    return () => {
      active = false;
    };
  }, [isOpen, error]);

  useEffect(() => {
    if (!isOpen || imageMode !== "managed" || !form.imageId) {
      return undefined;
    }
    let active = true;
    getDriverReadiness(form.imageId)
      .then((value) => {
        if (active) setReadiness(value);
      })
      .catch(() => {
        if (active) setReadiness(null);
      });
    listDriverRevisions(form.imageId)
      .then(async (items) => {
        if (!active) return;
        const list = Array.isArray(items) ? items : [];
        setRevisions(list);
        const states = {};
        for (const revision of list.filter((item) => item.status === "awaiting-test")) {
          try {
            const tests = await listBootTests(revision.id);
            const latest = Array.isArray(tests) ? tests[tests.length - 1] : null;
            states[revision.id] = latest?.status ?? "untested";
          } catch {
            states[revision.id] = "unknown";
          }
        }
        if (active) setTestStates(states);
      })
      .catch(() => {
        if (active) setRevisions([]);
      });
    return () => {
      active = false;
    };
  }, [isOpen, imageMode, form.imageId]);

  const computerNameError = useMemo(
    () => validateComputerName(form.computerName),
    [form.computerName],
  );

  const personalizationPlan = useMemo(() => {
    if (imageMode !== "managed" || computerNameError) return null;
    const computerName = form.computerName.trim();
    if (!computerName && !form.convertStaticIpv4ToDhcp && !form.clearStaleDriveLetters) {
      return null;
    }
    return {
      ...(computerName ? { computer_name: computerName } : {}),
      convert_static_ipv4_to_dhcp: form.convertStaticIpv4ToDhcp,
      clear_stale_drive_letters: form.clearStaleDriveLetters,
    };
  }, [
    imageMode,
    computerNameError,
    form.computerName,
    form.convertStaticIpv4ToDhcp,
    form.clearStaleDriveLetters,
  ]);

  const updates = imageMode === "wim" ? updatePlan : null;
  const validation = updates && windowsUpdates.safeParse({ image: form.imagePath.trim(), ...updates });
  const updateProblem = updates && (!worker?.wim_updates
    ? "The selected worker must support WIM updates."
    : validation.error?.issues[0]?.message);

  const runBlocker = getRunBlocker({
    worker,
    form,
    imageMode,
    driverSource,
    selectedDriverIds,
    personalizationPlan,
    computerNameError,
    updateProblem,
  });
  const canRun = !runBlocker;
  const commitBlocker = getCommitBlocker({ imageMode, driverSource });
  const publishBlocker = getPublishBlocker({ imageMode, form, computerNameError });
  const versionCanPublish = !publishBlocker && !preparing;

  // A new result renders at the end of the scrolling body; bring it into
  // view so the outcome is not hidden below the fold.
  useEffect(() => {
    if (result?.preparation) resultRef.current?.scrollIntoView?.({ block: "start" });
  }, [result]);

  const update = (field, value) => {
    setForm((current) => ({ ...current, [field]: value }));
    if (["host", "username", "executablePath", "imagePath"].includes(field)) setUpdatePlan(null);
    if (["host", "username", "password", "executablePath"].includes(field)) {
      setWorker(null);
    }
  };

  const remoteIdentity = () => ({
    host: form.host.trim(),
    username: form.username.trim(),
    ...(form.password ? { password: form.password } : {}),
    ...(form.executablePath.trim()
      ? { executable_path: form.executablePath.trim() }
      : {}),
  });

  const bootArm = () => ({
    allow_dirty_hive: form.allowDirtyHive,
    increase_disk_timeout: form.increaseDiskTimeout,
    disable_task_offload: form.disableTaskOffload,
    disable_crash_dump: form.disableCrashDump,
    clear_paging_files: form.clearPagingFiles,
  });

  const manualPreparation = (commit) => ({
    ...(updates && { updates }),
    image_path: form.imagePath.trim(),
    driver_root: form.driverRoot.trim(),
    image_index: Number(form.imageIndex),
    recursive: true,
    commit,
    boot_arm: bootArm(),
  });

  const toggleDriver = (id) => {
    setSelectedDriverIds((current) =>
      current.includes(id)
        ? current.filter((existing) => existing !== id)
        : [...current, id]
    );
  };

  const handlePublishVersion = async () => {
    if (!versionCanPublish || publishSubmitting) return;
    setPublishSubmitting(true);
    try {
      const validation = await validateWindowsComputerName(form.computerName);
      if (!validation.valid) {
        throw new Error(validation.error || "Computer name validation failed.");
      }

      const published = await publishImageVersion({
        image_id: form.imageId,
        version_name: form.newName.trim(),
        source_description: "Committed Windows servicing result",
        comment: null,
        parent_version_id: null,
      });
      setResult((previous) => (previous ? { ...previous, publishedVersion: published } : null));
      success(
        "Windows Servicing",
        "Published image version " + published.name + " @ " + published.version
      );
    } catch (err) {
      error("Windows Servicing", err?.message || String(err));
    } finally {
      setPublishSubmitting(false);
    }
  };

  const checkWorker = async () => {
    if (!form.host.trim() || !form.username.trim()) {
      error("Windows Servicing", "Host and username are required.");
      return;
    }

    setChecking(true);
    setResult(null);
    try {
      const capabilities = await getRemoteWindowsServicingCapabilities(
        remoteIdentity()
      );
      setWorker(capabilities);
      if (!capabilities.available) {
        error(
          "Windows Servicing",
          "Worker responded, but DISM/reg.exe servicing dependencies are unavailable."
        );
      } else if (!capabilities.elevated) {
        error(
          "Windows Servicing",
          "Worker tools are available, but the SSH session is not elevated. Use an administrator account/token."
        );
      } else {
        success(
          "Windows Servicing",
          "Worker ready (" +
            capabilities.platform +
            ", protocol " +
            capabilities.protocol_version +
            ", elevated)."
        );
      }
    } catch (err) {
      setWorker(null);
      error("Windows Servicing", err?.message || String(err));
    } finally {
      setChecking(false);
    }
  };

  const runPreparation = async (commit) => {
    if (!canRun || preparing) return;

    if (commit) {
      const ok = await confirm({
        title: "Commit Windows Image Preparation",
        description:
          imageMode === "managed"
            ? "This will clone the selected snapshot, prepare its NIC drivers, and save a new image and snapshot after disconnecting the worker. The source image stays intact. Continue?"
            : updates ? `This will apply ${updates.packages.length} update package(s), install drivers and commit the WIM. Continue?`
            : "This will install the selected driver package(s), arm the offline SYSTEM hive for network boot, and commit the WIM. Test with Dry Run first. Continue?",
        confirmText: "Prepare and Commit",
        cancelText: "Cancel",
        confirmVariant: "destructive",
        size: "2xl",
      });
      if (!ok) return;
    }

    setPreparing(true);
    setResult(null);
    try {
      let response;
      if (imageMode === "managed") {
        response = await prepareWindowsImageManaged({
          ...remoteIdentity(), image_id: form.imageId, source_snapshot: form.snapshot,
          new_name: form.newName.trim(), portal: form.portal.trim(), commit, boot_arm: bootArm(),
          driver_install_strategy: driverInstallStrategy,
          ...(personalizationPlan ? { personalization: personalizationPlan } : {}),
          ...(commit ? { report_server_url: window.location.origin } : {}),
          ...(driverSource === "catalog" ? { driver_ids: selectedDriverIds } : { driver_root: form.driverRoot.trim() }),
        });
        if (commit) onPrepared?.();
      } else if (driverSource === "catalog") {
        response = await prepareWindowsImageRemoteCatalog({
          ...remoteIdentity(),
          ...(updates && { updates }),
          image_path: form.imagePath.trim(),
          image_index: Number(form.imageIndex),
          commit,
          boot_arm: bootArm(),
          driver_ids: selectedDriverIds,
        });
      } else {
        response = await prepareWindowsImageRemote({
          ...remoteIdentity(),
          preparation: manualPreparation(commit),
        });
      }

      const preparation = response.preparation || response;
      setResult({
        revision: response.revision,
        preparation,
        image: response.image,
        snapshot: response.snapshot,
        staging: response.preparation && response.staged_package_count > 0
          ? {
              packageCount: response.staged_package_count,
              uploadedBytes: response.uploaded_bytes,
              cleanupSucceeded: response.staging_cleanup_succeeded,
            }
          : null,
      });

      success(
        "Windows Servicing",
        commit
          ? "Windows image preparation committed successfully."
          : imageMode === "managed"
            ? "Dry run completed; the temporary clone was deleted."
            : "Dry run completed; all DISM changes were discarded."
      );
    } catch (err) {
      error("Windows Servicing", err?.message || String(err));
    } finally {
      setPreparing(false);
    }
  };

  const resetAndClose = () => {
    if (preparing || checking) return;
    setWorker(null);
    setUpdatePlan(null);
    setResult(null);
    if (!remember) {
      setForm(DEFAULTS);
      setImageMode("managed");
      setDriverSource("catalog");
      setDriverInstallStrategy(configuredDriverInstallStrategy);
      setSelectedDriverIds([]);
    }
    onClose?.();
  };

  const handleImageChange = (imageId) => {
    update("imageId", imageId);
    update("snapshot", "");
    setReadiness(null);
    setRevisions([]);
    setTestStates({});
  };

  return (
    <Modal
      isOpen={isOpen}
      onClose={resetAndClose}
      title="Prepare Windows Network-Boot Image"
      size="4xl"
      className="flex max-h-[90vh] flex-col overflow-hidden"
    >
      <div className="-mx-4 min-h-0 flex-1 space-y-6 overflow-y-auto px-4">
        <div className="rounded-md border border-border/60 bg-muted/30 p-4 text-sm">
          <div className="flex items-start gap-2">
            <Network className="mt-0.5 size-4 shrink-0" />
            <div>
              <p className="font-medium">Remote Windows servicing worker</p>
              <p className="mt-1 text-muted-foreground">
                The Linux server can stage imported driver packages over verified
                SSH/SFTP, run DISM and SYSTEM-hive arming on the Windows worker,
                then remove the temporary staging directory.
              </p>
            </div>
          </div>
        </div>

        <fieldset disabled={preparing} className="space-y-6 border-0 p-0">
          <WorkerSection
            form={form}
            update={update}
            remember={remember}
            onRememberChange={setRemember}
            worker={worker}
            checking={checking}
            onCheckWorker={checkWorker}
            disabled={preparing}
          />
          <ImageSection
            form={form}
            update={update}
            disabled={preparing}
            imageMode={imageMode}
            onImageModeChange={setImageMode}
            images={images}
            onImageChange={handleImageChange}
            driverInstallStrategy={driverInstallStrategy}
            onDriverInstallStrategyChange={setDriverInstallStrategy}
            readiness={readiness}
            revisions={revisions}
            testStates={testStates}
            worker={worker}
            updates={updates}
            onUpdatesChange={setUpdatePlan}
            updateProblem={updateProblem}
          />
          <DriversSection
            driverSource={driverSource}
            onDriverSourceChange={setDriverSource}
            drivers={drivers}
            driversLoading={driversLoading}
            selectedDriverIds={selectedDriverIds}
            onToggleDriver={toggleDriver}
            onSelectDrivers={setSelectedDriverIds}
            driverRoot={form.driverRoot}
            onDriverRootChange={(value) => update("driverRoot", value)}
            disabled={preparing}
          />
          <BootPolicySection form={form} update={update} disabled={preparing} />
          {imageMode === "managed" && (
            <PersonalizationSection
              form={form}
              update={update}
              disabled={preparing}
              computerNameError={computerNameError}
              worker={worker}
              personalizationPlan={personalizationPlan}
            />
          )}
        </fieldset>

        <ResultSection ref={resultRef} result={result} />
      </div>

      <ActionFooter
        preparing={preparing}
        publishSubmitting={publishSubmitting}
        updates={updates}
        runBlocker={runBlocker}
        commitBlocker={commitBlocker}
        publishBlocker={publishBlocker}
        onDryRun={() => runPreparation(false)}
        onCommit={() => runPreparation(true)}
        onPublish={() => handlePublishVersion()}
        onClose={resetAndClose}
      />
    </Modal>
  );
}
