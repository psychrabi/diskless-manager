import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import {
  addClient,
  clearClientPersonalization,
  deleteClientWriteback,
  enterSuper,
  getClientNvmeOfStatus,
  getClientPersonalization,
  prepareClientNvmeOf,
  removeClientNvmeOf,
  rotateChapSecret,
  saveClientPersonalization,
  updateClient,
} from "@/api/modules/clients";
import {
  normalizePersonalizationPlan,
  personalizationPlanIsEmpty,
  personalizationPlansMatch,
  validateComputerName,
} from "@/lib/windowsPersonalization";
import { prepareWindowsAssignment } from "@/api/modules/windowsServicing";
import { listGameDisks } from "@/api/modules/zfs";
import { readConfig } from "@/api/modules/config";
import ClientGameDiskPicker from "./ClientGameDiskPicker";
import BootDiagnosticsSection from "./BootDiagnosticsSection";
import { clientSchema } from "@/schema";
import { useAuth } from "@/contexts/auth";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { zodResolver } from "@hookform/resolvers/zod";
import { Save } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { useForm, useWatch } from "react-hook-form";
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Field,
  FieldContent,
  FieldDescription,
  FieldError,
  FieldLabel,
} from "@/components/ui/field";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Checkbox } from "@/components/ui/checkbox";
import { Spinner } from "@/components/ui/spinner";
import { Progress } from "@/components/ui/progress";
import { useConfirm } from "@/contexts/confirmDialog";
import { ChapSection } from "./ClientForm/ChapSection";
import { DangerZone } from "./ClientForm/DangerZone";
import { FormSection } from "./ClientForm/FormSection";
import { NvmeSection } from "./ClientForm/NvmeSection";
import { WindowsIdentitySection } from "./ClientForm/WindowsIdentitySection";

// Each opened client owns its form and asynchronous status state. Responses
// belonging to an unmounted client cannot overwrite another client's dialog.
const ClientFormModal = (props) => (
  <ClientFormModalContent key={`${props.client?.id ?? "new"}:${props.isOpen}`} {...props} />
);

// Explicit form defaults: a new client starts enabled with CHAP off, the
// game switch off and an empty selection, instead of `undefined` values.
const formDefaults = {
  enabled: true,
  keep_writeback: false,
  chap_enabled: false,
  use_game_disk: false,
  game_disks: [],
};

const ClientFormModalContent = ({ client, masters, isOpen, onClose, refresh }) => {
  const { success, error } = useToastStore();
  const { user } = useAuth();
  const chapFeatureEnabled = useAppStore(
    (state) => state.appConfig?.settings?.client_features?.enable_chap_authentication === true,
  );
  const nvmeFeatureEnabled = useAppStore(
    (state) => state.appConfig?.settings?.client_features?.enable_experimental_nvme_target === true,
  );
  // The persisted store copy goes stale as soon as the worker is configured
  // elsewhere, and a stale profile silently skips driver preparation. Read the
  // live settings whenever the dialog opens instead of trusting the cache.
  const storedWindowsServicingProfile = useAppStore(
    (state) => state.appConfig?.settings?.windows_servicing,
  );
  const [liveWindowsServicingProfile, setLiveWindowsServicingProfile] = useState(null);
  const windowsServicingProfile =
    liveWindowsServicingProfile ?? storedWindowsServicingProfile;
  const windowsServicingConfigured = Boolean(
    windowsServicingProfile?.worker_host?.trim() &&
    windowsServicingProfile?.worker_username?.trim() &&
    windowsServicingProfile?.iscsi_portal?.trim() &&
    windowsServicingProfile?.report_server_url?.trim(),
  );
  const checkWindowsDrivers = windowsServicingConfigured ||
    windowsServicingProfile?.driver_install_strategy === "nexboot_boot_time";
  const confirm = useConfirm();
  const [nvmeStatus, setNvmeStatus] = useState(null);
  const [nvmeLoading, setNvmeLoading] = useState(Boolean(isOpen && client?.id && nvmeFeatureEnabled));
  const [nvmeAction, setNvmeAction] = useState(null);
  const [nvmeError, setNvmeError] = useState("");
  // `null` means not fetched yet (loading); an array may be empty.
  const [gameDisks, setGameDisks] = useState(null);
  const [deletingWriteback, setDeletingWriteback] = useState(false);
  const [preparingWindowsDrivers, setPreparingWindowsDrivers] = useState(false);
  // An existing assignment can need driver preparation without any form field
  // changing: a client that reported a new Boot NIC after a WinPE inventory
  // boot is the common case. The tick makes that an explicit request.
  const [refreshBootDrivers, setRefreshBootDrivers] = useState(false);
  // Per-client Windows identity. `saved` is the stored plan; `draft` is the
  // dialog's copy, submitted only when it differs.
  const [personalizationDraft, setPersonalizationDraft] = useState(null);
  const [personalizationSaved, setPersonalizationSaved] = useState(null);
  const [personalizationStatus, setPersonalizationStatus] = useState(null);

  const {
    register,
    handleSubmit,
    formState: { errors, isSubmitting, isDirty, isValid, dirtyFields },
    setValue,
    control,
    reset,
  } = useForm({
    mode: "onChange",
    resolver: zodResolver(clientSchema),
    defaultValues: { ...formDefaults, ...client },
  });

  useEffect(() => {
    if (isOpen && client) {
      reset({
        ...formDefaults,
        ...client,
      });
    }
  }, [client, isOpen, reset]);

  // Game masters power the per-client picker. A failed fetch degrades to
  // the zero-state hint instead of breaking the form. State updates only
  // happen in the async continuations, never synchronously in the effect.
  useEffect(() => {
    if (!isOpen) return;
    let cancelled = false;
    listGameDisks().then(
      (data) => {
        if (cancelled) return;
        setGameDisks(data?.disks ?? []);
      },
      () => {
        if (cancelled) return;
        setGameDisks([]);
      },
    );
    return () => {
      cancelled = true;
    };
  }, [isOpen]);

  useEffect(() => {
    if (!isOpen) return;
    let cancelled = false;
    readConfig().then(
      (config) => {
        if (!cancelled) setLiveWindowsServicingProfile(config?.settings?.windows_servicing ?? {});
      },
      () => {},
    );
    return () => { cancelled = true; };
  }, [isOpen]);

  // The dialog remounts per client and per open state, so every state starts
  // empty; this effect only fills it in, and a failure leaves the section
  // hidden instead of blocking the rest of the form.
  useEffect(() => {
    if (!isOpen || !client?.id) return undefined;
    let cancelled = false;
    getClientPersonalization(client.id).then(
      (stored) => {
        if (cancelled) return;
        const plan = normalizePersonalizationPlan(stored);
        setPersonalizationDraft(plan);
        setPersonalizationSaved(plan);
        setPersonalizationStatus({
          last_applied_at: stored?.last_applied_at ?? null,
          last_error: stored?.last_error ?? null,
        });
      },
      () => {},
    );
    return () => {
      cancelled = true;
    };
  }, [client?.id, isOpen]);

  const loadNvmeStatus = useCallback(async () => {
    if (!isOpen || !client?.id || !nvmeFeatureEnabled) {
      setNvmeStatus(null);
      setNvmeError("");
      return;
    }

    setNvmeLoading(true);
    setNvmeError("");
    try {
      const status = await getClientNvmeOfStatus(client.id);
      setNvmeStatus(status);
    } catch (e) {
      setNvmeStatus(null);
      setNvmeError(e?.message || String(e));
    } finally {
      setNvmeLoading(false);
    }
  }, [client, isOpen, nvmeFeatureEnabled]);

  useEffect(() => {
    if (!isOpen || !client?.id || !nvmeFeatureEnabled) return;
    let cancelled = false;
    getClientNvmeOfStatus(client.id).then(
      (status) => {
        if (cancelled) return;
        setNvmeStatus(status);
        setNvmeError("");
        setNvmeLoading(false);
      },
      (failure) => {
        if (cancelled) return;
        setNvmeStatus(null);
        setNvmeError(failure?.message || String(failure));
        setNvmeLoading(false);
      },
    );
    return () => { cancelled = true; };
  }, [client?.id, isOpen, nvmeFeatureEnabled]);

  const resolveNvmeServerIp = async () => {
    const config = await readConfig();
    return (
      config?.settings?.dhcp?.next_server_ip ||
      config?.settings?.server?.ip_address ||
      config?.settings?.http?.server_ip ||
      ""
    ).trim();
  };

  const handlePrepareNvme = async () => {
    if (!client?.id || !nvmeFeatureEnabled) return;

    setNvmeAction("prepare");
    setNvmeError("");
    try {
      const serverIp = await resolveNvmeServerIp();
      if (!serverIp) {
        throw new Error("No diskless server IP is configured.");
      }

      const preparation = await prepareClientNvmeOf(client.id, serverIp);
      setNvmeStatus(preparation.export);
      success(
        "NVMe/TCP",
        `NVMe/TCP target prepared for ${client.name} on ${serverIp}:4420.`
      );
    } catch (e) {
      const message = e?.message || String(e);
      setNvmeError(message);
      error("NVMe/TCP", e);
    } finally {
      setNvmeAction(null);
    }
  };

  const handleRemoveNvme = async () => {
    if (!client?.id) return;

    setNvmeAction("remove");
    setNvmeError("");
    try {
      await removeClientNvmeOf(client.id);
      success("NVMe/TCP", `NVMe/TCP target removed for ${client.name}.`);
      await loadNvmeStatus();
    } catch (e) {
      const message = e?.message || String(e);
      setNvmeError(message);
      error("NVMe/TCP", e);
    } finally {
      setNvmeAction(null);
    }
  };

  const onSubmit = async (data) => {
    let request = {
      name: data.name,
      mac: data.mac,
      ip: data.ip,
      master: data.master,
      snapshot: data.snapshot || null,
      keep_writeback: data.keep_writeback,
      use_game_disk: data.use_game_disk,
      game_disks: data.game_disks || [],
      enabled: data.enabled ?? true,
      ...(chapFeatureEnabled ? { chap_enabled: Boolean(data.chap_enabled) } : {}),
    };
    try {
      let driverMessage = "";
      // Driver preparation can hand back a different image than the one the form
      // shows. It must be part of the update even when the image fields were not
      // edited, or the client keeps booting an image without its Boot NIC driver.
      let preparedAssignment = false;
      const selectedImage = masters?.find((image) => image.name === data.master);
      // A rename, IP or writeback change cannot alter which Boot NIC drivers
      // the image needs, so only a new client, a changed image/snapshot/MAC or
      // the explicit re-prepare tick asks the worker to prepare one. Preparing
      // on every save made an offline servicing worker block unrelated edits.
      const assignmentChanged =
        !client?.id ||
        Boolean(dirtyFields.master) ||
        Boolean(dirtyFields.snapshot) ||
        Boolean(dirtyFields.mac);
      if (
        (assignmentChanged || refreshBootDrivers) &&
        checkWindowsDrivers &&
        selectedImage?.os_type === "windows"
      ) {
        setPreparingWindowsDrivers(true);
        try {
          const prepared = await prepareWindowsAssignment({
            image_name: data.master,
            snapshot: request.snapshot,
            mac: data.mac,
          });
          if (prepared.adaptation_session) {
            driverMessage = " Boot NIC adaptation started for this client. Power it on to continue; the adapted image is assigned after a normal-boot verification.";
          } else if (prepared.prepared) {
            request = { ...request, master: prepared.master, snapshot: prepared.snapshot };
            preparedAssignment = true;
            driverMessage = prepared.reused
              ? ` Reused the Windows revision prepared for this client in '${prepared.master}' with its own Boot NIC identity.`
              : ` Windows NIC drivers were prepared for this client in '${prepared.master}', including its own Boot NIC identity.`;
          } else if (prepared.already_covered) {
            driverMessage = ` '${prepared.master}' includes matching Boot NIC driver files. A real SAN boot test is still required.`;
          } else {
            throw new Error("The selected Windows image was not prepared with this client’s catalog drivers.");
          }
        } catch (prepareError) {
          const proceed = await confirm({
            title: "Windows driver preparation failed",
            description: `${prepareError?.message || String(prepareError)} You can assign the original image anyway, but Windows may not boot if its Boot NIC driver is missing.`,
            confirmText: "Assign original image",
            cancelText: "Cancel",
            size: "2xl",
          });
          if (!proceed) return;
          driverMessage = " Windows driver preparation failed; the original image was assigned.";
        } finally {
          setPreparingWindowsDrivers(false);
        }
      }
      // Start managed maintenance for a new assignment without a release snapshot.
      const masterOnlyAssignment =
        Boolean(request.master) &&
        request.master !== "pending" &&
        !request.snapshot;
      const masterOnlyAssignmentChanged =
        !client?.id ||
        Boolean(dirtyFields.master) ||
        Boolean(dirtyFields.snapshot) ||
        preparedAssignment;
      let startSuper = false;
      if (masterOnlyAssignment && masterOnlyAssignmentChanged) {
        startSuper = await confirm({
          title: "Boot in Super Session Mode",
          description: `${data.name} is assigned a master image with no snapshot, so Super mode will boot a private working disk. Saving publishes a release snapshot on the assigned image.`,
          confirmText: "Save and Start Super",
          cancelText: "Cancel",
          confirmVariant: "primary",
          size: "2xl",
        });
        if (!startSuper) return;
      }
      let savedClientId = client?.id ?? null;
      if (!client?.id) {
        const created = await addClient(request);
        savedClientId = created?.id ?? null;
        success("Client Management", `Client ${data.name} added successfully.${driverMessage}`);
      } else {
        const editableFields = [
          "name",
          "mac",
          "ip",
          "keep_writeback",
          "use_game_disk",
          "game_disks",
          "chap_enabled",
          "enabled",
        ];
        const update = Object.fromEntries(
          editableFields
            .filter((field) => dirtyFields[field])
            .map((field) => [field, request[field]]),
        );
        if (
          preparedAssignment ||
          dirtyFields.master ||
          dirtyFields.snapshot
        ) {
          update.master = request.master;
          update.snapshot = request.snapshot;
        }
        await updateClient(client.id, update);
        // The plan lives in its own endpoint, so it is submitted only when the
        // dialog changed it and only for a Windows-assigned client.
        if (
          personalizationDraft &&
          selectedImage?.os_type === "windows" &&
          !personalizationPlansMatch(personalizationDraft, personalizationSaved)
        ) {
          const nameError = validateComputerName(personalizationDraft.computer_name);
          if (nameError) {
            throw new Error(`Windows computer name: ${nameError}`);
          }
          if (personalizationPlanIsEmpty(personalizationDraft)) {
            await clearClientPersonalization(client.id);
          } else {
            await saveClientPersonalization(client.id, {
              computer_name: personalizationDraft.computer_name || null,
              convert_static_ipv4_to_dhcp: personalizationDraft.convert_static_ipv4_to_dhcp,
              clear_stale_drive_letters:
                personalizationDraft.clear_stale_drive_letters,
            });
          }
        }
        success(
          "Client Management",
          `Client ${data.name} updated successfully.${driverMessage}`
        );
      }
      if (startSuper && savedClientId) {
        try {
          await enterSuper(savedClientId, { verification_only: false, confirmed: true });
          success("Client Management", "Super session started with a private working disk.");
        } catch (superError) {
          // The assignment is already saved. Report the failed session without
          // pretending the save itself failed or rolling the assignment back.
          error(
            "Client Management",
            `Client saved, but the Super session could not start: ${superError?.message || String(superError)}`
          );
        }
      }
      // The explicit re-prepare request is consumed by this save; keeping it
      // ticked would silently prepare again on the next edit.
      setRefreshBootDrivers(false);
      onClose();
      reset();
      await refresh();
    } catch (e) {
      error("Client Management", e);
    }
  };

  const selectedMaster = useWatch({
    control,
    name: "master",
  });

  const selectedMasterOs = masters?.find((master) => master.name === selectedMaster)?.os_type;

  const updatePersonalization = (field, value) => {
    setPersonalizationDraft((current) => ({
      ...(current ?? normalizePersonalizationPlan()),
      [field]: value,
    }));
  };
  const personalizationNameError = validateComputerName(
    personalizationDraft?.computer_name,
  );
  // The identity plan has its own endpoint, so editing it alone must still
  // enable Save even though no react-hook-form field became dirty.
  const personalizationChanged =
    Boolean(personalizationDraft) &&
    !personalizationPlansMatch(personalizationDraft, personalizationSaved);

  const keepWriteback = useWatch({
    control,
    name: "keep_writeback",
  });

  const clientEnabled = useWatch({
    control,
    name: "enabled",
  });

  const chapEnabled = useWatch({
    control,
    name: "chap_enabled",
  });

  const [chapSecret, setChapSecret] = useState(null);
  const [chapUsername, setChapUsername] = useState(null);
  const [chapRevealed, setChapRevealed] = useState(false);
  const [chapRotating, setChapRotating] = useState(false);

  const handleRotateChap = async () => {
    if (!client?.id || chapRotating) return;
    setChapRotating(true);
    try {
      const result = await rotateChapSecret(client.id);
      setChapSecret(result?.password ?? null);
      setChapUsername(result?.username ?? null);
      setChapRevealed(true);
      success("Client Management", result?.message || "CHAP secret rotated.");
    } catch (e) {
      error("Client Management", e);
    } finally {
      setChapRotating(false);
    }
  };

  const handleCopyChapSecret = async () => {
    if (!chapSecret) return;
    try {
      await navigator.clipboard.writeText(chapSecret);
      success("Client Management", "CHAP secret copied to clipboard.");
    } catch {
      error("Client Management", "Could not access the clipboard.");
    }
  };

  const handleDeleteWriteback = async () => {
    const ok = await confirm({
      title: "Delete Writeback",
      description: "All changes in this client's boot and game clones will be lost. Storage will be recreated from its configured sources on the next PXE boot.",
      confirmText: "Delete Writeback",
      cancelText: "Cancel",
      confirmVariant: "destructive",
      size: "2xl",
    });
    if (!ok || deletingWriteback) return;
    setDeletingWriteback(true);
    try {
      const result = await deleteClientWriteback(client.id);
      success("Client Management", result?.message || "Writeback storage deleted.");
      await refresh?.();
    } catch (e) {
      error("Client Management", e);
    } finally {
      setDeletingWriteback(false);
    }
  };

  const useGameDisk = useWatch({
    control,
    name: "use_game_disk",
  });

  const selectedGameDisks = useWatch({
    control,
    name: "game_disks",
  });

  const toggleGameDisk = (dataset) => {
    const current = selectedGameDisks ?? [];
    const next = current.includes(dataset)
      ? current.filter((disk) => disk !== dataset)
      : [...current, dataset];
    setValue("game_disks", next, {
      shouldValidate: true,
      shouldDirty: true,
    });
  };

  const handleGameDiskSwitch = (checked) => {
    const enabled = Boolean(checked);
    setValue("use_game_disk", enabled, {
      shouldValidate: true,
      shouldDirty: true,
    });
    if (enabled) {
      // Pre-check every discovered master when enabling with an empty
      // selection; the user can deselect from there.
      const discovered = gameDisks ?? [];
      if ((selectedGameDisks ?? []).length === 0 && discovered.length > 0) {
        setValue(
          "game_disks",
          discovered.map((disk) => disk.dataset),
          { shouldValidate: true, shouldDirty: true },
        );
      }
    } else {
      setValue("game_disks", [], {
        shouldValidate: true,
        shouldDirty: true,
      });
    }
  };

  const nvmeReady = Boolean(
    nvmeStatus?.subsystem_present &&
      nvmeStatus?.namespace_enabled &&
      nvmeStatus?.port_attached
  );

  const masterReg = register("master");
  const { onChange: masterRegOnChange, ...masterRegRest } = masterReg;

  const canDeleteWriteback =
    user?.role === "admin" && client?.id && client?.snapshot && client?.writeback;

  return (
    <Dialog
      open={isOpen}
      onOpenChange={(open) => {
        if (!open && !deletingWriteback) onClose();
      }}
    >
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>{client?.id ? "Edit Client" : "Add Client"}</DialogTitle>
        </DialogHeader>

        <form onSubmit={handleSubmit(onSubmit)} className="flex flex-col gap-4">
          {preparingWindowsDrivers && (
            <Alert aria-live="polite">
              <AlertDescription className="space-y-2">
                Preparing a Windows image with catalog NIC drivers. This can take several minutes.
                <Progress value={null} aria-label="Preparing Windows NIC drivers" />
              </AlertDescription>
            </Alert>
          )}
          <FormSection title="Identity" className="border-t-0 pt-0">
            <Field>
              <FieldLabel htmlFor="name">Client Name</FieldLabel>
              <FieldContent>
                <Input
                  id="name"
                  type="text"
                  placeholder="enter client name"
                  aria-invalid={!!errors.name}
                  {...register("name")}
                />
                <FieldError>{errors.name?.message}</FieldError>
              </FieldContent>
            </Field>

            <Field>
              <FieldLabel htmlFor="mac">MAC Address</FieldLabel>
              <FieldContent>
                <Input
                  id="mac"
                  type="text"
                  placeholder="XX:XX:XX:XX:XX:XX"
                  aria-invalid={!!errors.mac}
                  {...register("mac")}
                />
                <FieldError>{errors.mac?.message}</FieldError>
              </FieldContent>
            </Field>

            <Field>
              <FieldLabel htmlFor="ip">IP Address</FieldLabel>
              <FieldContent>
                <Input
                  id="ip"
                  type="text"
                  placeholder="X.X.X.X"
                  aria-invalid={!!errors.ip}
                  {...register("ip")}
                />
                <FieldError>{errors.ip?.message}</FieldError>
              </FieldContent>
            </Field>

            <Field orientation="horizontal">
              <Checkbox
                id="client-enabled"
                checked={clientEnabled ?? true}
                onCheckedChange={(checked) =>
                  setValue("enabled", Boolean(checked), {
                    shouldValidate: true,
                    shouldDirty: true,
                  })
                }
              />
              <FieldContent>
                <FieldLabel htmlFor="client-enabled" className="cursor-pointer">
                  Enabled
                </FieldLabel>
                <FieldDescription>
                  If unchecked, this machine is denied at boot even when it is fully provisioned
                </FieldDescription>
              </FieldContent>
            </Field>
          </FormSection>

          <FormSection title="Boot image">
            <Field>
              <FieldLabel htmlFor="master">Select Image</FieldLabel>
              <FieldContent>
                <NativeSelect
                  id="master"
                  aria-invalid={!!errors.master}
                  {...masterRegRest}
                  onChange={(e) => {
                    masterRegOnChange(e);
                    setValue("snapshot", "", {
                      shouldValidate: true,
                      shouldDirty: true,
                    });
                  }}
                >
                  <NativeSelectOption value="">Select image ...</NativeSelectOption>
                  {masters?.map((master) => (
                    <NativeSelectOption key={master.name} value={master.name}>
                      {master.name}
                    </NativeSelectOption>
                  ))}
                </NativeSelect>
                <FieldError>{errors.master?.message}</FieldError>
                {selectedMasterOs === "windows" && !client?.id && (
                  <p className="text-xs text-muted-foreground" data-testid="windows-driver-hint">
                    Boot tests do not block assignment. {checkWindowsDrivers
                      ? "Saving checks existing Boot NIC driver coverage first. Missing drivers require Windows servicing or WinPE adaptation."
                      : "Configure the Windows servicing worker in System Settings to prepare catalog NIC drivers automatically."}
                  </p>
                )}
              </FieldContent>
            </Field>

            <Field>
              <FieldLabel htmlFor="snapshot">Select Snapshot</FieldLabel>
              <FieldContent>
                <NativeSelect
                  id="snapshot"
                  aria-invalid={!!errors.snapshot}
                  disabled={!selectedMaster}
                  {...register("snapshot")}
                >
                  <NativeSelectOption value="">Use master directly</NativeSelectOption>
                  {masters?.find((m) => m.name === selectedMaster)
                    ?.snapshots?.map((snap) => {
                      const label = snap.name.includes("@")
                        ? snap.name.split("@").pop()
                        : snap.name;
                      const snapshotSource = snap.name.includes("@")
                        ? snap.name
                        : `${selectedMaster}@${snap.name}`;
                      return (
                        <NativeSelectOption key={snap.name} value={snapshotSource}>
                          {label} ({snap.created}, {snap.size})
                        </NativeSelectOption>
                      );
                    })}
                </NativeSelect>
                <FieldError>{errors.snapshot?.message}</FieldError>
              </FieldContent>
            </Field>

            {client?.id && selectedMasterOs === "windows" && checkWindowsDrivers && (
              <Field orientation="horizontal">
                <Checkbox
                  id="refresh-windows-boot-drivers"
                  checked={refreshBootDrivers}
                  onCheckedChange={(checked) => setRefreshBootDrivers(Boolean(checked))}
                />
                <FieldContent>
                  <FieldLabel htmlFor="refresh-windows-boot-drivers" className="cursor-pointer">
                    Prepare Windows Boot NIC drivers again
                  </FieldLabel>
                  <FieldDescription>
                    Use this after the client records new hardware inventory, for example a new
                    machine with a different network adapter that boots this image. This client's
                    own prepared revision is reused instead of built again.
                  </FieldDescription>
                </FieldContent>
              </Field>
            )}
          </FormSection>

          {client?.id && selectedMasterOs === "windows" && personalizationDraft && (
            <WindowsIdentitySection
              draft={personalizationDraft}
              nameError={personalizationNameError}
              status={personalizationStatus}
              onChange={updatePersonalization}
            />
          )}

          {client?.id && user?.role === "admin" && (
            <BootDiagnosticsSection clientId={client.id} />
          )}

          <FormSection title="Storage">
            <Field orientation="horizontal">
              <Checkbox
                id="keep-writeback"
                checked={Boolean(keepWriteback)}
                onCheckedChange={(checked) =>
                  setValue("keep_writeback", Boolean(checked), {
                    shouldValidate: true,
                    shouldDirty: true,
                  })
                }
              />
              <FieldContent>
                <FieldLabel htmlFor="keep-writeback" className="cursor-pointer">
                  Keep Writeback (Persistent Mode)
                </FieldLabel>
                <FieldDescription>
                  If unchecked, the clone resets after the offline delay configured in Settings
                  (non-persistent mode)
                </FieldDescription>
              </FieldContent>
            </Field>

            <div>
              <Field orientation="horizontal">
                <Checkbox
                  id="use-game-disk"
                  checked={Boolean(useGameDisk)}
                  onCheckedChange={handleGameDiskSwitch}
                />
                <FieldContent>
                  <FieldLabel htmlFor="use-game-disk" className="cursor-pointer">
                    Use Game Disk
                  </FieldLabel>
                  <FieldDescription>
                    If checked, each selected game disk gets a private writable
                    clone attached to this client via iSCSI
                  </FieldDescription>
                </FieldContent>
              </Field>
              {Boolean(useGameDisk) && (
                <div className="mt-3">
                  <ClientGameDiskPicker
                    masters={gameDisks ?? []}
                    loading={gameDisks === null}
                    selected={selectedGameDisks ?? []}
                    onToggle={toggleGameDisk}
                    onNavigateAway={onClose}
                  />
                </div>
              )}
            </div>
          </FormSection>

          {chapFeatureEnabled && (
            <ChapSection
              showSecret={Boolean(client?.id)}
              enabled={chapEnabled ?? false}
              onEnabledChange={(checked) =>
                setValue("chap_enabled", checked, {
                  shouldValidate: true,
                  shouldDirty: true,
                })
              }
              username={chapUsername}
              secret={chapSecret}
              revealed={chapRevealed}
              onToggleRevealed={() => setChapRevealed((value) => !value)}
              onCopy={handleCopyChapSecret}
              canRotate={user?.role === "admin"}
              rotating={chapRotating}
              onRotate={handleRotateChap}
            />
          )}

          {client?.id && nvmeFeatureEnabled && (
            <NvmeSection
              client={client}
              status={nvmeStatus}
              loading={nvmeLoading}
              ready={nvmeReady}
              error={nvmeError}
              action={nvmeAction}
              onPrepare={handlePrepareNvme}
              onRefresh={loadNvmeStatus}
              onRemove={handleRemoveNvme}
            />
          )}

          {canDeleteWriteback && (
            <DangerZone
              online={client.status?.toLowerCase() === "online"}
              deleting={deletingWriteback}
              onDeleteWriteback={handleDeleteWriteback}
            />
          )}

          <DialogFooter className="pt-2">
            <Button type="button" variant="ghost" disabled={deletingWriteback} onClick={() => onClose()}>
              Cancel
            </Button>
            <Button
              type="submit"
              disabled={
                deletingWriteback ||
                isSubmitting ||
                !(isDirty || personalizationChanged || refreshBootDrivers) ||
                !isValid
              }
            >
              {isSubmitting ? (
                <Spinner data-icon="inline-start" />
              ) : (
                <Save data-icon="inline-start" />
              )}
              {preparingWindowsDrivers ? "Preparing Windows drivers..." : isSubmitting ? "Saving..." : "Save"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
};

export default ClientFormModal;
