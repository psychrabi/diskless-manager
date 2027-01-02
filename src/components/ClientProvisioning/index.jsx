import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { isOnlineStatus } from "@/lib/clientStatus";
import { Button, Input, PageHeader } from "@/components/ui";
import { Textarea } from "@/components/ui/textarea";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Badge } from "@/components/ui/badge";
import { Progress } from "@/components/ui/progress";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { useConfirm } from "@/contexts/confirmDialog";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import {
  listInstallations, startInstallation, previewInstallation, clearInstallations, cancelInstallation, closeInstallationRecovery, retryInstallation,
  getHardwareIdentity, captureHardwareIdentity, applyHardwareIdentity,
  removeHardwareIdentity, requestHardwareInventory, getServerBuild, startServerBuild,
} from "@/api/modules/clientProvisioning";
import { getStorageOrderedSnapshots, listMasters } from "@/api/modules/images";
import { listNetworkCards } from "@/api/modules/networkCards";
import { listInstallerMedia, listWindowsEditions } from "@/api/modules/installerMedia";
import { ArrowRight, CheckCircle2, Circle, Disc3, HardDrive, MonitorCheck } from "lucide-react";
import WinPeConsole from "./WinPeConsole";
import WindowsProfileFields from "./WindowsProfileFields";
import { emptyWindowsProfile, windowsProfileComplete, windowsProfilePayload } from "./windowsProfile";
import { cn } from "@/lib/utils";

const recipes = [
  ["interactive", "Interactive ISO boot"], ["windows", "Windows installation"],
  ["windows_raw_capture", "Capture whole Windows disk"],
  ["windows_capture", "Capture local Windows volume"],
  ["windows_adapt", "Adapt existing Windows image"],
  ["windows_super_verify", "Verify Super Client update"],
  ["windows_super", "Prepare and verify Super Client update"],
  ["ubuntu", "Ubuntu unattended installation"], ["rhel", "RHEL / compatible unattended installation"],
  ["fedora", "Fedora unattended installation"],
  ["debian", "Debian unattended installation"],
];
// Stands for a temporary virtual machine on the server; it has no client yet.
const SERVER_BUILD = "server-build";
const serverRecipes = ["windows", "windows_adapt"];
const windowsRecipes = ["windows", "windows_adapt", "windows_capture", "windows_raw_capture", "windows_super"];
const MAX_SAVED_CARDS = 16;
const factoryPhases = ["Prepare", "Install", "Adapt", "Save", "Verify", "Publish"];
const factoryPhaseIndex = { preparing: 0, waiting: 1, installing: 1, adapting: 2, saving: 3, verifying: 4, published: 5 };
const runningStates = new Set(["installing", "adapting", "saving", "verifying"]);
const activeIdentityStates = new Set(["preparing", "applying", "deleting"]);
const canClearSession = (session) =>
  Boolean(session?.closed_at) &&
  session.cleanup_state === "complete" &&
  session.assignment_state !== "pending";
const emptyProfile = { hostname: "", timezone: "", locale: "", keyboard: "", sshKey: "", packages: "", postCommands: "" };

export default function ClientProvisioning() {
  const clients = useAppStore((state) => state.clients);
  const fetchClients = useAppStore((state) => state.fetchClients);
  const { success, error: toastError } = useToastStore();
  const confirm = useConfirm();
  const [clientId, setClientId] = useState("");
  const [recipe, setRecipe] = useState("interactive");
  const [username, setUsername] = useState("");
  const [passwordHash, setPasswordHash] = useState("");
  const [profile, setProfile] = useState(emptyProfile);
  const [windowsProfile, setWindowsProfile] = useState(emptyWindowsProfile);
  const [preview, setPreview] = useState(null);
  const [images, setImages] = useState([]);
  const [sourceImageId, setSourceImageId] = useState("");
  const [sourceSnapshots, setSourceSnapshots] = useState([]);
  const [regressionClients, setRegressionClients] = useState([]);
  const [installSuperTools, setInstallSuperTools] = useState(false);
  const [superClientId, setSuperClientId] = useState("");
  const [sourceSnapshot, setSourceSnapshot] = useState("");
  const [media, setMedia] = useState([]);
  const [mediaId, setMediaId] = useState("");
  const [editions, setEditions] = useState(null);
  const [edition, setEdition] = useState("");
  const [imageName, setImageName] = useState("");
  const [sizeGb, setSizeGb] = useState("");
  const [rawSource, setRawSource] = useState("");
  const [sparseCapture, setSparseCapture] = useState(false);
  const [assignOnReady, setAssignOnReady] = useState(false);
  const [consoleId, setConsoleId] = useState(null);
  const [sessions, setSessions] = useState([]);
  const [identity, setIdentity] = useState(null);
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(false);
  const selectedClient = useRef(clientId);
  const loadGeneration = useRef(0);
  const buildImage = useRef(null);
  const [serverBuild, setServerBuild] = useState(null);
  const [savedCards, setSavedCards] = useState([]);
  const [chosenCards, setChosenCards] = useState([]);
  const onServer = clientId === SERVER_BUILD;
  const buildClientId = serverBuild?.client_id;
  const watchingBuild = Boolean(buildClientId) && clientId === buildClientId;
  const client = onServer
    ? { name: "This server" }
    : clients.find((item) => item.id === clientId)
      ?? (watchingBuild ? { id: buildClientId, name: "Build machine on this server" } : undefined);
  const directVerification = recipe === "windows_super_verify";
  const superMaintenance = directVerification || recipe === "windows_super";
  const adapting = recipe === "windows_adapt";
  const capturing = recipe === "windows_capture";
  const rawCapturing = recipe === "windows_raw_capture";
  const sourceImage = images.find((image) => image.id === sourceImageId);
  useEffect(() => {
    if (!adapting || !sourceImageId) return;
    let cancelled = false;
    getStorageOrderedSnapshots(sourceImageId).then((snapshots) => {
      if (cancelled) return;
      setSourceSnapshots(snapshots);
      setSourceSnapshot(snapshots.at(-1)?.name ?? "");
    }).catch((error) => {
      if (!cancelled) toastError("Source snapshot", error.message);
    });
    return () => { cancelled = true; };
  }, [adapting, sourceImageId, toastError]);
  const editionMediaId = recipe === "windows" && media.find((item) => item.id === mediaId)?.media_type === "windows_iso" ? mediaId : "";
  const currentEditions = editionMediaId && editions?.mediaId === editionMediaId ? editions : null;
  useEffect(() => {
    if (!editionMediaId) return;
    let cancelled = false;
    listWindowsEditions(editionMediaId).then((items) => {
      if (cancelled) return;
      setEditions({ mediaId: editionMediaId, items });
      setEdition(String(items[0]?.index ?? ""));
    }).catch(() => { if (!cancelled) setEditions({ mediaId: editionMediaId, items: [] }); });
    return () => { cancelled = true; };
  }, [editionMediaId]);
  const editionPayload = currentEditions?.items.length ? { windows_image_index: Number(edition) } : {};
  const offerCards = windowsRecipes.includes(recipe);
  const cardsPayload = offerCards && chosenCards.length ? { saved_network_cards: chosenCards } : {};
  const linux = ["ubuntu", "rhel", "fedora", "debian"].includes(recipe);
  const newWindows = recipe === "windows";
  const profileAnswers = newWindows ? windowsProfilePayload(windowsProfile) : {};
  const updateWindowsProfile = (field, value) => {
    setPreview(null);
    setWindowsProfile((current) => field === "enabled" && !value ? emptyWindowsProfile : { ...current, [field]: value });
  };
  // The server has the password once a request was sent; the page drops it.
  const forgetPassword = () => setWindowsProfile((current) => ({ ...current, password: "" }));
  const updateProfile = (field, value) => setProfile((current) => ({ ...current, [field]: value }));
  const profilePayload = () => {
    const value = {};
    if (profile.hostname.trim()) value.hostname = profile.hostname.trim();
    if (profile.timezone.trim()) value.timezone = profile.timezone.trim();
    if (profile.locale.trim()) value.locale = profile.locale.trim();
    if (profile.keyboard.trim()) value.keyboard = profile.keyboard.trim();
    if (profile.sshKey.trim()) value.ssh_authorized_key = profile.sshKey.trim();
    const packages = profile.packages.split(",").map((item) => item.trim()).filter(Boolean);
    if (packages.length) value.packages = packages;
    const commands = profile.postCommands.split("\n").map((item) => item.trim()).filter(Boolean);
    if (commands.length) value.post_install_commands = commands;
    return Object.keys(value).length ? value : undefined;
  };
  const assignedImage = Boolean(client?.master) && client.master !== "pending";
  const showDraftFields = recipe !== "interactive" || !assignedImage;
  const draftSize = showDraftFields && !adapting && !superMaintenance ? sizeGb : "";
  const buildRequest = () => {
    const installerProfile = linux ? profilePayload() : undefined;
    return {
      recipe: superMaintenance || adapting || capturing || rawCapturing ? "windows" : recipe,
      ...(capturing ? { capture_windows: true } : { media_id: directVerification ? "" : mediaId }),
      ...editionPayload,
      ...cardsPayload,
      ...profileAnswers,
      ...(rawCapturing ? { raw_capture_source: rawSource.trim(), ...(sparseCapture ? { raw_capture_sparse: true } : {}) } : {}),
      ...(adapting ? { source_image_id: sourceImageId, source_snapshot: sourceSnapshot } : {}),
      // An adaptation names the snapshot it adds; a fresh install names an image.
      ...(superMaintenance ? { super_client_id: superClientId, ...(directVerification ? { super_verify_only: true } : installSuperTools ? { super_client_tools: true } : {}) } : {}),
      ...(recipe !== "interactive" && !superMaintenance ? { [adapting ? "publish_snapshot" : "image_name"]: imageName } : {}),
      ...(draftSize ? { size_gb: Number(draftSize) } : {}),
      ...((adapting || superMaintenance) && regressionClients.length ? { regression_clients: regressionClients } : {}),
      assign_on_ready: !superMaintenance && recipe !== "interactive" && assignOnReady && (!adapting || !regressionClients.length),
      confirm_erase: true,
      ...(linux ? { username, password_hash: passwordHash, ...(installerProfile ? { profile: installerProfile } : {}) } : {}),
    };
  };
  const canPreview = !busy && !loading && clientId && imageName && username && passwordHash;

  useEffect(() => {
    void fetchClients();
    void listMasters().then((items) => setImages(items.filter((item) => item.os_type === "windows" && item.status === "ready"))).catch(() => { setImages([]); toastError("Source images", "Could not load ready Windows images."); });
    void listNetworkCards().then(setSavedCards).catch(() => { setSavedCards([]); toastError("Saved network cards", "Could not load the saved network cards."); });
    void listInstallerMedia().then((items) => setMedia(items.filter((item) => item.validation_state === "valid"))).catch(() => setMedia([]));
  }, [fetchClients, toastError]);
  useEffect(() => { selectedClient.current = clientId; }, [clientId]);
  const loadServerBuild = useCallback(() => getServerBuild().then(setServerBuild).catch(() => {
    setServerBuild({ unavailable: "Could not check whether this server can run a virtual machine.", client_id: null });
  }), []);
  useEffect(() => { void loadServerBuild(); }, [loadServerBuild]);
  useEffect(() => { if (watchingBuild && sessions[0]?.session) buildImage.current = sessions[0].session.image_name; }, [watchingBuild, sessions]);
  const load = useCallback(async (notify = true) => {
    if (!clientId || clientId === SERVER_BUILD || selectedClient.current !== clientId) return;
    const requestedClient = clientId;
    const generation = ++loadGeneration.current;
    const isCurrent = () => generation === loadGeneration.current && selectedClient.current === requestedClient;
    try {
      const [installations, hardware] = await Promise.all([listInstallations(requestedClient), getHardwareIdentity(requestedClient)]);
      if (!isCurrent()) return;
      setSessions(installations);
      setIdentity(hardware);
    } catch (err) {
      if (notify && isCurrent()) toastError("Client provisioning", err.message || "Could not load client operations.");
    } finally { if (isCurrent()) setLoading(false); }
  }, [clientId, toastError]);
  // Poll until every session is closed: recovery cleanup can outlast the
  // request that started it. A selected but idle client must not issue two
  // requests every five seconds.
  const hasActiveWork = useMemo(
    () =>
      consoleId !== null ||
      sessions.some(({ session }) => session && !session.closed_at) ||
      activeIdentityStates.has(identity?.cache?.state),
    [consoleId, sessions, identity]
  );
  useEffect(() => {
    if (!clientId || clientId === SERVER_BUILD) return;
    const initial = setTimeout(() => { void load(); }, 0);
    if (!hasActiveWork) return () => clearTimeout(initial);
    let polling = false;
    const timer = setInterval(async () => {
      if (polling) return;
      polling = true;
      try { await load(false); }
      finally { polling = false; }
    }, 5000);
    return () => { clearTimeout(initial); clearInterval(timer); };
  }, [clientId, load, hasActiveWork]);

  const chooseClient = useCallback((id) => {
    loadGeneration.current += 1;
    selectedClient.current = id;
    setClientId(id); setRegressionClients([]); setConsoleId(null); setIdentity(null); setSessions([]); setPasswordHash(""); setProfile(emptyProfile); setWindowsProfile(emptyWindowsProfile); setPreview(null); setImageName(""); setChosenCards([]); setAssignOnReady(false); setLoading(!!id && id !== SERVER_BUILD);
    if (id === SERVER_BUILD) { setRecipe("windows"); setMediaId(""); }
  }, []);
  // The machine and its client disappear once the build has closed.
  useEffect(() => {
    if (!watchingBuild) return;
    let checking = false;
    const timer = setInterval(async () => {
      if (checking) return;
      checking = true;
      try {
        const current = await getServerBuild();
        if (current.client_id === buildClientId || selectedClient.current !== buildClientId) return;
        // A new image is named alone, an added snapshot as image@snapshot.
        const name = buildImage.current;
        const [imageName, snapshotName] = (name ?? "").split("@");
        const masters = name ? await listMasters() : [];
        const built = masters.find((image) => image.status === "ready" && [image.name, image.name.split("/").at(-1)].includes(imageName));
        if (built && (!snapshotName || (await getStorageOrderedSnapshots(built.id)).some((item) => item.name === snapshotName))) {
          success("Build on this server", `Windows image ${name} was verified and published.`);
        }
        setServerBuild(current);
        chooseClient("");
        void fetchClients();
      } catch { /* The next check retries. */ }
      finally { checking = false; }
    }, 5000);
    return () => clearInterval(timer);
  }, [watchingBuild, buildClientId, chooseClient, fetchClients, success]);

  const run = async (action, message, question) => {
    if (question && !await confirm({ title: question.title, description: question.description, confirmText: "Continue", confirmVariant: question.destructive ? "destructive" : "default" })) return;
    setBusy(true);
    try { await action(); success("Client provisioning", message); }
    catch (err) { toastError("Client provisioning", err.message || "The operation failed."); }
    // A failed or timed-out request can still have changed the session.
    finally { await load(); setBusy(false); }
  };
  const startOnServer = async () => {
    if (!await confirm({
      title: "Build on this server",
      description: `The server starts a temporary virtual machine, ${adapting ? "adds the chosen network cards to a private copy of the image" : "installs Windows on a new private image"}, and boots it once to verify it. The virtual machine is removed when the build closes. It uses 4 GB of memory while it runs.`,
      confirmText: "Continue",
      confirmVariant: "default",
    })) return;
    setBusy(true);
    forgetPassword();
    try {
      const { client_id } = await startServerBuild({
        media_id: mediaId,
        ...(adapting
          ? { source_image_id: sourceImageId, source_snapshot: sourceSnapshot, publish_snapshot: imageName }
          : { image_name: imageName, size_gb: Number(sizeGb), ...editionPayload, ...profileAnswers }),
        ...cardsPayload,
      });
      setServerBuild({ unavailable: null, client_id });
      chooseClient(client_id);
      void fetchClients();
      success("Build on this server", adapting ? "The virtual machine is adding the network cards." : "The virtual machine is installing Windows.");
    } catch (err) {
      toastError("Build on this server", err.message || "The build could not start.");
      await loadServerBuild();
    } finally { setBusy(false); }
  };
  const start = () => onServer ? startOnServer() : run(async () => {
    const request = buildRequest();
    forgetPassword();
    await startInstallation(clientId, request);
    setPasswordHash("");
  }, "Installation prepared. Boot the selected client to continue.", {
    title: capturing || rawCapturing ? "Capture Windows from this PC" : "Prepare client installation", destructive: !capturing && !rawCapturing,
    description: directVerification ? "The selected clients will boot Windows from disposable copies of the Super working disk. After verification, publish from the maintenance client with Super Save." : superMaintenance ? "WinPE will prepare the existing Super working disk and verify its Windows boot. After verification, publish from the maintenance client with Super Save." : rawCapturing ? "The Linux capture stage reads the selected physical disk and copies every partition into a private draft. Use a fully shut-down reference installation. The draft preserves the partition layout and data on the selected disk." : capturing ? "WinPE will copy the local Windows volume, including its files and installed applications, into a private draft. Use a dedicated reference PC that has shut down fully. The image is published only after a normal network boot succeeds." : adapting ? `${client?.name} will adapt a private copy of the selected snapshot. After all selected clients verify a normal boot, the result is added to the source image as a new snapshot; earlier snapshots stay unchanged. It is assigned only if you explicitly opt in.` : `${client?.name} will install to a new private draft image. Its current assignment and storage remain untouched. The draft is published only after a successful normal boot verification.`,
  });

  const loadPreview = async () => {
    setBusy(true);
    const request = buildRequest();
    // The preview hides the password, so it does not need the real one.
    if (request.windows_profile) request.windows_profile.password = "preview";
    try { setPreview(await previewInstallation(clientId, request)); }
    catch (err) { toastError("Installer preview", err.message || "Could not render the installer files."); }
    finally { setBusy(false); }
  };
  const validSize = Number.isSafeInteger(Number(draftSize)) && Number(draftSize) >= 8;
  const validDraftSize = draftSize ? validSize : assignedImage && !capturing && !rawCapturing;
  const validMedia = directVerification || (rawCapturing
    ? rawSource.trim() && media.some((item) => item.id === mediaId && item.media_type === "linux_iso")
    : capturing || mediaId);
  const canStart = !busy && !loading && validMedia && (!editionMediaId || currentEditions) && !(onServer && (serverBuild?.unavailable || buildClientId || (adapting && !chosenCards.length)))
    && (superMaintenance ? superClientId : (recipe === "interactive" || imageName) && (adapting ? sourceImage && sourceSnapshot : validDraftSize))
    && (!linux || (username && passwordHash)) && (!newWindows || windowsProfileComplete(windowsProfile));

  const previewFiles = preview && (
    <div className="mt-3 grid gap-2">
      {Object.entries(preview.files || {}).map(([name, content]) => (
        <details key={name} open={["user-data", "ks.cfg", "preseed.cfg", "unattend.xml"].includes(name)}>
          <summary className="cursor-pointer text-xs font-medium text-muted-foreground">{name}</summary>
          <pre className="mt-1 max-h-72 overflow-auto rounded-lg bg-muted/40 p-3 text-[11px] leading-5">{content}</pre>
        </details>
      ))}
    </div>
  );

  return (
    <div className="flex flex-col gap-5">
      <PageHeader
        title="Image factory"
        description="Build a private image, adapt it for diskless boot, and publish it only after a successful verification boot."
      />

      <div className="hidden rounded-2xl border border-border/80 bg-card p-5 shadow-xs md:block">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <p className="text-xs font-medium text-muted-foreground">Pipeline</p>
            <p className="mt-1.5 text-[13px] text-muted-foreground">Nothing reaches the fleet until the result has booted once.</p>
          </div>
          <Badge variant="outline">Offline client or this server</Badge>
        </div>
        <ol className="mt-4 grid grid-cols-3 gap-2 xl:grid-cols-6">
          {factoryPhases.map((phase, index) => (
            <li key={phase} className="flex items-center gap-2 rounded-xl border border-border bg-muted/45 px-3 py-2">
              <span className="flex size-5 shrink-0 items-center justify-center rounded-md border border-border/70 bg-card font-mono-data text-xs font-semibold text-muted-foreground">{index + 1}</span>
              <span className="text-xs font-medium text-foreground">{phase}</span>
              {index < factoryPhases.length - 1 && <ArrowRight className="ml-auto hidden size-3 text-muted-foreground xl:block" aria-hidden="true" />}
            </li>
          ))}
        </ol>
      </div>

      <div className={cn("grid gap-5", !client && "xl:grid-cols-[minmax(0,1.35fr)_minmax(0,0.65fr)]")}>
        <Card>
          <CardHeader>
            <CardTitle>Target client</CardTitle>
            <CardDescription>Choose a client, then power it off before starting the build. It will boot again to verify the image. A Windows image can also be built on this server, without a client.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-3">
            <label htmlFor="factory-client" className="text-xs font-medium text-muted-foreground">Client</label>
            <div className="max-w-md">
              <NativeSelect id="factory-client" value={clientId} onChange={(event) => chooseClient(event.target.value)} disabled={busy}>
                <NativeSelectOption value="">Select a client</NativeSelectOption>
                <NativeSelectOption value={buildClientId || SERVER_BUILD}>This server (temporary virtual machine){buildClientId ? " · Building" : ""}</NativeSelectOption>
                {clients.filter((item) => item.id !== buildClientId).map((item) => <NativeSelectOption key={item.id} value={item.id}>{item.name} · {item.status || "Status unknown"} ({item.ip || item.mac})</NativeSelectOption>)}
              </NativeSelect>
            </div>
            {(onServer || watchingBuild) && (
              <div className="rounded-xl border border-border/70 bg-muted/20 p-3 text-xs text-muted-foreground">
                {onServer && serverBuild?.unavailable
                  ? <p role="alert" className="text-destructive">Not available: {serverBuild.unavailable}</p>
                  : <p>A temporary virtual machine takes the place of the client and is removed when the build closes. The check proves that the image boots on its virtual network card; real PCs with other cards may still need a driver adaptation.</p>}
              </div>
            )}
            {client && !onServer && !watchingBuild && (
              <div className="rounded-xl border border-border/70 bg-muted/20 p-3">
                <p className="break-all text-[12px] text-muted-foreground">Assigned image: {client.master || "None"} · Firmware: {client.pxe_mode} · Status: {client.status}</p>
              </div>
            )}
            {loading && <p role="status" className="text-xs text-muted-foreground">Loading client operations…</p>}
          </CardContent>
        </Card>
        {!client && (
          <Card className="bg-muted/15">
            <CardHeader>
              <CardTitle>Before you begin</CardTitle>
              <CardDescription>Requirements checked when you prepare an installation.</CardDescription>
            </CardHeader>
            <CardContent className="grid gap-3">
              {[
                ["Client is powered off", "The factory verifies the target is idle before it starts."],
                ["Media is validated", "Unverified or incomplete installer media is filtered out."],
                ["Current image is safe", "Builds always happen in a private draft, never in place."],
              ].map(([title, body]) => (
                <div key={title} className="flex gap-2.5">
                  <Circle className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
                  <div>
                    <p className="text-[12px] font-medium text-foreground">{title}</p>
                    <p className="mt-0.5 text-xs leading-4 text-muted-foreground">{body}</p>
                  </div>
                </div>
              ))}
            </CardContent>
          </Card>
        )}
      </div>

      <details className="rounded-xl border border-border bg-card px-4 py-3 md:hidden">
        <summary className="cursor-pointer text-sm font-semibold">How image publishing works</summary>
        <ol className="mt-2 grid grid-cols-2 gap-x-4 gap-y-2 text-sm text-muted-foreground">
          {factoryPhases.map((phase, index) => <li key={phase}>{index + 1}. {phase}</li>)}
        </ol>
      </details>

      {client && (
        <>
          {!onServer && !watchingBuild && <div className="grid gap-3 sm:grid-cols-3">
            {[
              ["Assigned image", client.master || "None"],
              ["Firmware", client.pxe_mode || "Unknown"],
              ["Status", client.status || "Unknown"],
            ].map(([label, value]) => (
              <div key={label} className="rounded-2xl border border-border/80 bg-card p-4">
                <p className="text-xs font-medium text-muted-foreground">{label}</p>
                <p className="mt-1.5 truncate font-mono-data text-[12px] font-medium text-foreground">{value}</p>
              </div>
            ))}
          </div>}

          <Card>
            <CardHeader>
              <CardTitle>{watchingBuild ? "Image build" : "New image"}</CardTitle>
              <CardDescription>{watchingBuild ? "The server switches the virtual machine on and off by itself. You can leave this page." : onServer ? "Windows is installed from the selected ISO without questions. Choose a size of at least 64 GiB for Windows 11." : rawCapturing ? "Copy an internal GPT disk over PXE, then prepare and verify Windows before publishing." : capturing ? "Capture one accessible local Windows installation over PXE, then verify it before publishing." : "The client’s assigned disk, writeback, and game storage are not used. Unattended recipes require compatible full installation media and UEFI."}</CardDescription>
            </CardHeader>
            <CardContent className="grid gap-4">
              {!watchingBuild && <>
              <div className="grid gap-3 sm:grid-cols-2">
                {!capturing && !directVerification && <div className="grid gap-1.5">
                  <label htmlFor="factory-media" className="text-xs font-medium text-muted-foreground">{rawCapturing ? "Ubuntu Server 24.04 live ISO" : "Installer media"}</label>
                  <NativeSelect id="factory-media" value={mediaId} onChange={(event) => setMediaId(event.target.value)} disabled={busy}>
                    <NativeSelectOption value="">Select validated media</NativeSelectOption>
                    {media.filter((item) => onServer ? item.media_type === "windows_iso" : !rawCapturing || item.media_type === "linux_iso").map((item) => <NativeSelectOption key={item.id} value={item.id}>{item.display_name} ({item.media_type})</NativeSelectOption>)}
                  </NativeSelect>
                </div>}
                <div className="grid gap-1.5">
                  <label htmlFor="factory-method" className="text-xs font-medium text-muted-foreground">Installation method</label>
                  <NativeSelect id="factory-method" value={recipe} onChange={(event) => { setRecipe(event.target.value); setWindowsProfile(emptyWindowsProfile); setPreview(null); setSourceSnapshot(""); setSourceSnapshots([]); }} disabled={busy}>
                    {recipes.filter(([value]) => !onServer || serverRecipes.includes(value)).map(([value, label]) => <NativeSelectOption key={value} value={value}>{label}</NativeSelectOption>)}
                  </NativeSelect>
                </div>
              </div>

              {editionMediaId && (
                <div className="grid gap-1.5">
                  <label htmlFor="factory-edition" className="text-xs font-medium text-muted-foreground">Windows edition</label>
                  <NativeSelect id="factory-edition" value={currentEditions?.items.length ? edition : ""} onChange={(event) => setEdition(event.target.value)} disabled={busy || !currentEditions?.items.length}>
                    {currentEditions?.items.length
                      ? currentEditions.items.map(({ index, name }) => <NativeSelectOption key={index} value={index}>{name}</NativeSelectOption>)
                      : <NativeSelectOption value="">{currentEditions ? "First edition on the ISO" : "Reading the ISO…"}</NativeSelectOption>}
                  </NativeSelect>
                  {currentEditions && !currentEditions.items.length && <p className="text-xs text-muted-foreground">The editions on this ISO could not be read, so the first one is installed.</p>}
                </div>
              )}

              {rawCapturing && (
                <div className="grid gap-1.5">
                  <label htmlFor="factory-raw-source" className="text-xs font-medium text-muted-foreground">Source disk ID</label>
                  <Input id="factory-raw-source" value={rawSource} onChange={(event) => setRawSource(event.target.value)} placeholder="nvme-eui.0025380000000000" />
                  <p className="text-xs text-muted-foreground">Enter the whole-disk name from /dev/disk/by-id on the reference PC. Size the draft for the entire disk, including free space.</p>
                  <label className="mt-1 flex items-center gap-2 text-sm">
                    <input type="checkbox" checked={sparseCapture} onChange={(event) => setSparseCapture(event.target.checked)} disabled={busy} />
                    Skip unused NTFS clusters
                  </label>
                  {sparseCapture && <p className="text-xs text-muted-foreground">Shut Windows down fully before capture. If the copy is interrupted, close this session and start a new draft.</p>}
                </div>
              )}

              {adapting && (
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="grid gap-1.5">
                    <label htmlFor="factory-source-image" className="text-xs font-medium text-muted-foreground">Source Windows image</label>
                    <NativeSelect id="factory-source-image" value={sourceImageId} onChange={(event) => { setSourceImageId(event.target.value); setSourceSnapshot(""); setSourceSnapshots([]); }} disabled={busy}>
                      <NativeSelectOption value="">Select ready Windows image</NativeSelectOption>
                      {images.map((image) => <NativeSelectOption key={image.id} value={image.id}>{image.name}</NativeSelectOption>)}
                    </NativeSelect>
                  </div>
                  <div className="grid gap-1.5">
                    <label htmlFor="factory-source-snapshot" className="text-xs font-medium text-muted-foreground">Source snapshot</label>
                    <NativeSelect id="factory-source-snapshot" value={sourceSnapshot} onChange={(event) => setSourceSnapshot(event.target.value)} disabled={busy}>
                      <NativeSelectOption value="">Select source snapshot</NativeSelectOption>
                      {/* ZFS adds a new snapshot only on top of the newest one. */}
                      {sourceSnapshots.slice(-1).map(({ name }) => <NativeSelectOption key={name} value={name}>{name}</NativeSelectOption>)}
                    </NativeSelect>
                    {sourceSnapshots.length > 1 && (
                      <p className="text-xs text-muted-foreground">Only the newest snapshot can be adapted. To use an older one, apply it as a new image on the Images page and adapt that image.</p>
                    )}
                  </div>
                </div>
              )}

              {superMaintenance && (
                <div className="grid gap-1.5">
                  <label htmlFor="factory-super-client">Maintenance client</label>
                  <NativeSelect id="factory-super-client" value={superClientId} onChange={(event) => setSuperClientId(event.target.value)} disabled={busy}>
                    <NativeSelectOption value="">Select an active Super Client</NativeSelectOption>
                    {clients.filter((item) => item.mode?.toLowerCase() === "super").map((item) => (
                      <NativeSelectOption key={item.id} value={item.id}>{item.name}</NativeSelectOption>
                    ))}
                  </NativeSelect>
                  {!directVerification && <label className="flex items-center gap-2 text-sm">
                    <input type="checkbox" checked={installSuperTools} onChange={(event) => setInstallSuperTools(event.target.checked)} disabled={busy} />
                    Install Diskless Client tools on the working disk
                  </label>}
                  <p className="text-xs text-muted-foreground">Shut down the maintenance client before starting. {directVerification ? "Boot each selected client when the verification session names it." : "Boot the selected client above into WinPE."}</p>
                </div>
              )}

              {offerCards && (savedCards.length > 0 || (onServer && adapting)) && (
                <fieldset className="grid gap-1.5">
                  <legend className="text-xs font-medium text-muted-foreground">Add saved network cards</legend>
                  {savedCards.length > 0
                    ? <p className="text-xs text-muted-foreground">The image also gets these cards, without their PCs. The verification does not boot them, so start one PC with each card before you roll the image out.</p>
                    : <p className="text-xs text-muted-foreground">No cards are saved yet. Save them from a working image on the Network Drivers page.</p>}
                  {savedCards.map((card) => (
                    <label key={card.id} className="flex items-start gap-2 text-sm">
                      <input type="checkbox" className="mt-1" checked={chosenCards.includes(card.id)}
                        disabled={busy || (chosenCards.length >= MAX_SAVED_CARDS && !chosenCards.includes(card.id))}
                        onChange={(event) => setChosenCards(event.target.checked
                          ? [...chosenCards, card.id]
                          : chosenCards.filter((id) => id !== card.id))} />
                      <span>{card.name}<span className="block break-all font-mono-data text-xs text-muted-foreground">{card.instance_id}</span></span>
                    </label>
                  ))}
                </fieldset>
              )}

              {(superMaintenance || (adapting && !onServer)) && clients.some((item) => item.id !== clientId && item.enabled !== false) && (
                <fieldset className="grid gap-1.5">
                  <legend className="text-xs font-medium text-muted-foreground">Recheck existing boot NICs</legend>
                  <p className="text-xs text-muted-foreground">Select up to eight powered-off clients. Boot each when the session names it, then shut it down. Groups following the latest snapshot can pick up the release on reboot.</p>
                  {clients.filter((item) => item.id !== clientId && item.enabled !== false).map((item) => (
                    <label key={item.id} className="flex items-center gap-2 text-sm">
                      <input type="checkbox" checked={regressionClients.includes(item.id)}
                        disabled={busy || (regressionClients.length >= 8 && !regressionClients.includes(item.id))}
                        onChange={(event) => setRegressionClients(event.target.checked
                          ? [...regressionClients, item.id]
                          : regressionClients.filter((id) => id !== item.id))} />
                      {item.name}
                    </label>
                  ))}
                </fieldset>
              )}

              {showDraftFields && !superMaintenance && (
                <div className="grid gap-3 sm:grid-cols-2">
                  {recipe !== "interactive" && (
                    <div className="grid gap-1.5">
                      <label htmlFor="factory-image-name" className="text-xs font-medium text-muted-foreground">{adapting ? "New snapshot name" : "Published image name"}</label>
                      <Input id="factory-image-name" value={imageName} onChange={(event) => setImageName(event.target.value)} placeholder={adapting ? "driver-update-2" : "ubuntu-workstations"} className="h-10" />
                    </div>
                  )}
                  <div className="grid gap-1.5">
                    <label htmlFor="factory-size" className="text-xs font-medium text-muted-foreground">Size in GiB</label>
                    <Input id="factory-size" type="number" min="8" disabled={adapting} value={adapting ? "" : sizeGb} onChange={(event) => setSizeGb(event.target.value)} placeholder={adapting ? "Inferred from source snapshot" : client.master && client.master !== "pending" ? "Use assigned image size" : "At least 8"} className="h-10" />
                  </div>
                </div>
              )}

              {newWindows && <WindowsProfileFields profile={windowsProfile} onChange={updateWindowsProfile} disabled={busy} />}
              {newWindows && windowsProfile.enabled && !onServer && (
                <div className="grid gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Button variant="outline" size="sm" onClick={loadPreview} disabled={busy || loading || !imageName || !windowsProfileComplete({ ...windowsProfile, password: "preview" })}>Preview answer file</Button>
                    {preview && <Button variant="ghost" size="sm" onClick={() => setPreview(null)}>Clear preview</Button>}
                  </div>
                  {previewFiles}
                </div>
              )}

              {linux && (
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="grid gap-1.5">
                    <label htmlFor="factory-username" className="text-xs font-medium text-muted-foreground">Linux username</label>
                    <Input id="factory-username" value={username} onChange={(event) => setUsername(event.target.value)} autoComplete="off" className="h-10" />
                  </div>
                  <div className="grid gap-1.5">
                    <label htmlFor="factory-password-hash" className="text-xs font-medium text-muted-foreground">SHA-512 password hash</label>
                    <Input id="factory-password-hash" type="password" value={passwordHash} onChange={(event) => setPasswordHash(event.target.value)} autoComplete="new-password" placeholder="$6$…" className="h-10" />
                  </div>
                </div>
              )}

              {linux && (
                <details className="rounded-xl border border-border/70 bg-muted/10 p-3">
                  <summary className="cursor-pointer text-[12px] font-medium text-foreground">Installer profile (optional)</summary>
                  <p className="mt-1 text-xs leading-4 text-muted-foreground">Validated fields for the Linux installer answer file. Empty fields keep the defaults; the disk gate and finalize steps are always kept.</p>
                  <div className="mt-3 grid gap-3 sm:grid-cols-2">
                    <div className="grid gap-1.5">
                      <label htmlFor="factory-profile-hostname" className="text-xs font-medium text-muted-foreground">Hostname</label>
                      <Input id="factory-profile-hostname" value={profile.hostname} onChange={(event) => updateProfile("hostname", event.target.value)} placeholder="diskless-client" className="h-10" disabled={busy} />
                    </div>
                    <div className="grid gap-1.5">
                      <label htmlFor="factory-profile-timezone" className="text-xs font-medium text-muted-foreground">Timezone</label>
                      <Input id="factory-profile-timezone" value={profile.timezone} onChange={(event) => updateProfile("timezone", event.target.value)} placeholder="UTC" className="h-10" disabled={busy} />
                    </div>
                    <div className="grid gap-1.5">
                      <label htmlFor="factory-profile-locale" className="text-xs font-medium text-muted-foreground">Locale</label>
                      <Input id="factory-profile-locale" value={profile.locale} onChange={(event) => updateProfile("locale", event.target.value)} placeholder="en_US.UTF-8" className="h-10" disabled={busy} />
                    </div>
                    <div className="grid gap-1.5">
                      <label htmlFor="factory-profile-keyboard" className="text-xs font-medium text-muted-foreground">Keyboard layout</label>
                      <Input id="factory-profile-keyboard" value={profile.keyboard} onChange={(event) => updateProfile("keyboard", event.target.value)} placeholder="us" className="h-10" disabled={busy} />
                    </div>
                    <div className="grid gap-1.5 sm:col-span-2">
                      <label htmlFor="factory-profile-ssh" className="text-xs font-medium text-muted-foreground">SSH public key</label>
                      <Input id="factory-profile-ssh" value={profile.sshKey} onChange={(event) => updateProfile("sshKey", event.target.value)} placeholder="ssh-ed25519 AAAA… operator@example" className="h-10" disabled={busy} />
                    </div>
                    <div className="grid gap-1.5">
                      <label htmlFor="factory-profile-packages" className="text-xs font-medium text-muted-foreground">Extra packages</label>
                      <Input id="factory-profile-packages" value={profile.packages} onChange={(event) => updateProfile("packages", event.target.value)} placeholder="htop, git" className="h-10" disabled={busy} />
                    </div>
                    <div className="grid gap-1.5 sm:col-span-2">
                      <label htmlFor="factory-profile-commands" className="text-xs font-medium text-muted-foreground">Post-install commands (one per line)</label>
                      <Textarea id="factory-profile-commands" rows={3} value={profile.postCommands} onChange={(event) => updateProfile("postCommands", event.target.value)} placeholder="systemctl enable --now sshd" disabled={busy} />
                    </div>
                  </div>
                  <div className="mt-3 flex flex-wrap items-center gap-2">
                    <Button variant="outline" size="sm" onClick={loadPreview} disabled={!canPreview}>Preview generated files</Button>
                    {preview && <Button variant="ghost" size="sm" onClick={() => setPreview(null)}>Clear preview</Button>}
                  </div>
                  {previewFiles}
                </details>
              )}

              {recipe !== "interactive" && !superMaintenance && !onServer && (
                <label className="flex items-center gap-2 text-[12px] text-muted-foreground">
                  <input type="checkbox" checked={assignOnReady && (!adapting || !regressionClients.length)} disabled={adapting && regressionClients.length > 0} onChange={(event) => setAssignOnReady(event.target.checked)} />
                  Assign to this client after verification
                </label>
              )}

              <div className="flex flex-col gap-3 border-t border-border/60 pt-4 sm:flex-row sm:items-center sm:justify-between">
                <p className="text-xs leading-5 text-muted-foreground">
                  {superMaintenance ? "The maintenance client’s working disk is used for this update." : adapting ? "Only a private clone is changed. The source snapshot remains untouched." : onServer ? "A private draft is created first. It is published only after it has booted." : "A private draft is created first. The current assignment is not replaced."}
                </p>
                <Button variant="primary" className="w-full sm:w-auto" disabled={!canStart} onClick={start}>
                  {directVerification ? "Start verification" : superMaintenance ? "Prepare Super update" : recipe === "interactive" ? "Start manual boot" : capturing || rawCapturing ? "Prepare PXE capture" : "Create verified image"}
                </Button>
              </div>
              </>}
              {watchingBuild && !sessions.length && <p role="status" className="text-xs text-muted-foreground">Closing the build…</p>}

              {sessions.length > 0 && (
                <div className="grid gap-3 border-t border-border/60 pt-4">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <p className="text-xs font-medium text-muted-foreground">Installation sessions</p>
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={busy || !sessions.some(({ session }) => canClearSession(session))}
                      onClick={() => run(() => clearInstallations(clientId), "Installation history cleared.", {
                        title: "Clear installation history",
                        description: "Removes closed sessions whose cleanup is complete and that have no pending image assignment. Open sessions, active recovery, and pending assignments are kept; storage is released only by clearing recovery.",
                        destructive: true,
                      })}
                    >Clear history</Button>
                  </div>
                  {sessions.map(({ session, events, actions = [], console_available, capture_windows, raw_capture, verification_client_id, super_client_id }) => {
                    const verificationClient = clients.find((item) => item.id === verification_client_id) || client;
                    // A retry (an administrator's saving event) makes an older check's message wrong.
                    const latestCheck = events?.find((event) => event.actor === "verification" || (event.actor === "admin" && event.state === "saving"));
                    const previousCheck = latestCheck?.actor === "verification" ? latestCheck : undefined;
                    // Until a verified first boot has shut down, its image is still private.
                    const phase = session.first_boot_state ? factoryPhaseIndex.verifying : factoryPhaseIndex[session.state];
                    const phases = super_client_id ? [...factoryPhases.slice(0, -1), "Ready to publish"] : factoryPhases;
                    return (
                      <article key={session.id} className="grid gap-3 rounded-xl border border-border/80 bg-muted/10 p-4">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <p className="text-[13px] font-medium text-foreground">
                            {super_client_id ? "Super Client maintenance" : raw_capture ? "Capture whole Windows disk" : capture_windows ? "Capture local Windows volume" : recipes.find(([value]) => value === session.recipe)?.[1] || session.recipe}: {super_client_id && session.state === "published" ? "verified" : session.state} · {session.progress}%
                          </p>
                          <Badge variant={session.state === "failed" ? "destructive" : "outline"}>
                            {session.kind === "factory" ? "Factory" : "Installer"}
                          </Badge>
                        </div>
                        {session.kind === "factory" && phase !== undefined && (
                          <ol aria-label="Image factory phase" className="flex flex-wrap gap-1.5 text-xs">
                            {phases.map((name, index) => (
                              <li key={name} aria-current={index === phase ? "step" : undefined} className={index <= phase ? "rounded-md border border-primary/15 bg-primary/10 px-2 py-1 font-medium text-primary" : "rounded-md border border-border/60 px-2 py-1 text-muted-foreground"}>{index + 1}. {name}</li>
                            ))}
                          </ol>
                        )}
                        {session.kind === "factory" && <p className="break-all font-mono-data text-xs text-muted-foreground">Image: {session.image_name || "preparing"} · Verification attempt: {session.attempt} · Cleanup: {session.cleanup_state}</p>}
                        {runningStates.has(session.state) && <Progress value={session.progress} aria-label="Installation progress" />}
                        {/* The newest event names the step; its percentage is not announced. */}
                        {(session.state === "installing" || session.state === "adapting") && events?.[0]?.message && <p role="status" className="text-xs">{events[0].message}</p>}
                        {session.state === "verifying" && <p className="text-xs">{events?.find((event) => event.state === "verifying")?.message}</p>}
                        {session.state === "saving" && <p className="text-xs">{previousCheck?.message || (watchingBuild ? "Preparing the verification disk." : `Preparing the verification disk. Do not power on ${verificationClient.name} yet.`)}</p>}
                        {session.phase_deadline && !session.closed_at && <p className="text-xs text-muted-foreground">Phase deadline: {new Date(session.phase_deadline).toLocaleString()}</p>}
                        {session.state === "verifying" && !watchingBuild && !isOnlineStatus(verificationClient?.status) && <p role="status" className="rounded-lg border border-info/20 bg-info/5 p-2.5 text-xs text-info">Power on {verificationClient.name} so it can PXE boot and report the verification result.</p>}
                        {super_client_id && session.state === "published" && <p className="text-xs">{session.closed_at ? "Verification passed. Publish from the maintenance client with Super Save." : "Verification passed. Shut down the verification client to finish cleanup."}</p>}
                        {!super_client_id && session.published_image_id && <p className="break-all text-[12px] text-foreground">Published image: {session.image_name || session.published_image_id} · Assignment: {session.assignment_state}{session.assignment_error ? ` — ${session.assignment_error}` : ""}</p>}
                        {session.error && <p className="text-[12px] text-destructive">{session.error}</p>}
                        <div className="flex flex-wrap gap-2">
                          {console_available && consoleId !== session.id && <Button variant="outline" size="sm" onClick={() => setConsoleId(session.id)}>Open WinPE console</Button>}
                          {actions.includes("retry") && <Button variant="outline" size="sm" disabled={busy} onClick={() => run(() => retryInstallation(session.id), "Installation retry started.", { title: "Retry installation", description: "The server checks that the client is off and has no active session before starting the retry." })}>Retry</Button>}
                          {actions.includes("cancel") && session.state === "verifying" && <Button variant="outline" size="sm" disabled={busy} onClick={() => run(() => cancelInstallation(session.id), "Verification stopped. Shut down the client, then retry or clear recovery.", { title: "Stop verification", description: "The image will not be published. You can verify it again or discard it once the client is shut down.", destructive: true })}>Stop verification</Button>}
                          {actions.includes("cancel") && session.state !== "verifying" && <Button variant="outline" size="sm" disabled={busy} onClick={() => run(() => cancelInstallation(session.id), watchingBuild ? "The build is being cancelled." : "New installer requests stopped. Shut down the client before clearing recovery.", { title: "Cancel installation session", description: watchingBuild ? "The virtual machine is switched off, and the unfinished image is deleted." : "An installer already running can continue writing. Shut down the client and clear recovery only after it has stopped.", destructive: true })}>Cancel session</Button>}
                          {actions.includes("close") && <Button variant="outline" size="sm" disabled={busy} onClick={() => run(() => closeInstallationRecovery(session.id), "Installation recovery closed.", { title: "Close installation recovery", description: "Confirm the client is shut down and its installer has stopped. The server checks for active storage sessions before releasing this operation." })}>Clear recovery</Button>}
                          {actions.includes("retry_cleanup") && <Button variant="outline" size="sm" disabled={busy} onClick={() => run(() => closeInstallationRecovery(session.id), "Cleanup retry started.", { title: "Retry cleanup", description: "The server will retry cleanup only when the client and session targets are offline." })}>Retry cleanup</Button>}
                        </div>
                        {console_available && consoleId === session.id && <WinPeConsole sessionId={session.id} onClose={() => setConsoleId(null)} />}
                        {events?.length > 0 && <details><summary className="cursor-pointer text-xs text-muted-foreground">Installation events</summary><ol className="mt-2 space-y-1 font-mono-data text-xs text-muted-foreground">{events.map((event, index) => <li key={event.id || index}>{event.created_at}: {event.message || event.state}</li>)}</ol></details>}
                      </article>
                    );
                  })}
                </div>
              )}
            </CardContent>
          </Card>

          {!onServer && !watchingBuild && <Card>
            <CardHeader>
              <CardTitle>Hardware identity</CardTitle>
              <CardDescription>Capture a working Windows client after a clean shutdown. Apply its saved identity only to the same client, hardware profile, and source revision.</CardDescription>
            </CardHeader>
            <CardContent className="grid gap-3">
              {identity?.profile ? <p className="break-all font-mono-data text-xs text-muted-foreground">Observed profile: {identity.profile.architecture} · {identity.profile.firmware}<br />Boot NIC IDs: {identity.profile.boot_nic_ids}</p> : <p className="text-[12px] text-muted-foreground">Collect a WinPE hardware profile before capturing this client.</p>}
              <div className="flex flex-wrap gap-2">
                <Button variant="outline" size="sm" disabled={busy} onClick={() => run(() => requestHardwareInventory(clientId), "Hardware inventory requested. Reboot the client into WinPE.")}>Collect hardware profile</Button>
                <Button variant="outline" size="sm" disabled={busy || !identity?.profile} onClick={() => run(() => captureHardwareIdentity(clientId), "Client identity captured.", { title: "Capture Windows client identity", description: "Confirm Windows was working on this client and has shut down cleanly. The server checks exclusive ownership and retains an immutable baseline." })}>Capture identity</Button>
                <Button variant="outline" size="sm" disabled={busy || !identity?.cache || identity.cache.state !== "ready"} onClick={() => run(() => applyHardwareIdentity(clientId), "Saved identity applied.", { title: "Apply saved client identity", description: "The client's current disk is retained for recovery. A replacement disk is created from this client's saved identity.", destructive: true })}>Apply identity</Button>
                <Button variant="outline" size="sm" disabled={busy || !identity?.cache} onClick={() => run(() => removeHardwareIdentity(clientId), "Original client disk restored and identity cache removed.", { title: "Remove saved identity", description: "Restore the original client disk and remove the identity cache. The client must be shut down.", destructive: true })}>Remove identity</Button>
              </div>
              {identity?.cache && <div className="rounded-xl border border-border/70 bg-muted/15 p-3 text-xs"><p>Cache: {identity.cache.state}</p><p className="break-all font-mono-data text-muted-foreground">Source: {identity.cache.source_revision}</p>{identity.cache.last_error && <p className="text-destructive">{identity.cache.last_error}</p>}</div>}
            </CardContent>
          </Card>}
        </>
      )}
    </div>
  );
}
