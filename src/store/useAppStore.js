import { create } from "zustand";
import { createJSONStorage, persist } from "zustand/middleware";
import { shallow } from "zustand/shallow";
import { listClients } from "../api/modules/clients";
import { listMasters, listImages } from "../api/modules/images";
import { listDatasets, createZfsDataset, deleteZfsDataset, getZpoolList, listZpools } from "../api/modules/zfs";
import { listServices, startService, stopService, restartService, enableServiceBoot, disableServiceBoot } from "../api/modules/services";
import { getSystemInfo, getServerStatus, checkDependencies, getRamUsage, getZfsArcstat } from "../api/modules/system";
import { getLicenseInfo } from "../api/modules/license";
import { readConfig } from "../api/modules/config";

// Export shallow comparison helper for consumers
export { shallow };

const normalizeServices = (servicesRes) => {
  if (Array.isArray(servicesRes)) return servicesRes;
  if (servicesRes) return Object.values(servicesRes);
  return [];
};

const updateServiceStatus = (services, name, status) =>
  services.map((service) =>
    service.name === name ? { ...service, status } : service
  );

const hasClientStatusChanges = (currentClients, newClients) => {
  if (currentClients.length !== newClients.length) {
    return true;
  }

  const newClientsMap = new Map();
  newClients.forEach((client) => {
    if (client.id) newClientsMap.set(client.id, client);
  });

  if (newClientsMap.size === 0) {
    return JSON.stringify(currentClients) !== JSON.stringify(newClients);
  }

  for (const oldClient of currentClients) {
    if (!oldClient.id) return true;

    const newClient = newClientsMap.get(oldClient.id);
    if (!newClient) return true;

    if (
      oldClient.status !== newClient.status ||
      oldClient.online !== newClient.online ||
      oldClient.ip !== newClient.ip
    ) {
      return true;
    }
  }

  return false;
};

export const useAppStore = create()(
  persist(
    (set, get) => {
      let clientRequest = 0;
      let pendingClientRefreshes = 0;
      const runRequest = async (request, onSuccess, errorPrefix) => {
        try {
          const result = await request();
          onSuccess(result);
          return result;
        } catch (err) {
          console.error(errorPrefix, err);
          return null;
        }
      };

      const runServiceAction = async ({
        name,
        action,
        status,
        errorPrefix,
        authToken,
      }) => {
        try {
          await action(name, authToken);
          set({
            services: updateServiceStatus(get().services, name, status),
          });
          await get().fetchServices();
        } catch (err) {
          console.error(errorPrefix, err);
          throw err;
        }
      };

      return {
        clients: [],
        clientsError: null,
        masters: [],
        imageCatalog: [],
        mastersError: null,
        // True once the first image-catalog request has finished, successfully
        // or not, so pages can tell "still loading" from "no images".
        mastersLoaded: false,
        images: [],
        services: [],
        servicesError: null,
        dependencies: [],
        services_status: {},
        zpoolStats: null,
        zpoolStatsFetchedAt: null,
        zpools: [],
        ramUsage: null,
        arcStat: null,
        appConfig: null, // Renamed from config to avoid conflict with service config string
        datasets: [],
        setDatasets: (datasets) => set({ datasets }),
        error: null,
        loading: true,
        selectedSnapshot: "",
        checkingConfig: true,

        setClients: (clients) => set({ clients }),
        setMasters: (masters) => set({ masters }),
        setServices: (services) => set({ services }),
        setDependencies: (dependencies) => set({ dependencies }),
        setAppConfig: (appConfig) => set({ appConfig }), // Added for global config
        setError: (error) => set({ error }),
        setLoading: (loading) => set({ loading }),
        setSelectedSnapshot: (selectedSnapshot) => set({ selectedSnapshot }),
        setCheckingConfig: (checkingConfig) => set({ checkingConfig }),

        saving: true,
        setSaving: (saving) => set({ saving }),

        serverInfo: null, // System information (hostname, OS, etc.)
        serverStatus: null, // Server status (services, clients, images counts)
        licenseInfo: null, // Added
        _pollIntervalId: null, // Added

        fetchClients: async () => {
          const request = ++clientRequest;
          pendingClientRefreshes += 1;
          try {
            const clientsData = await listClients();
            if (request === clientRequest) {
              set({ clients: clientsData || [], clientsError: null });
            }
            return clientsData;
          } catch (err) {
            console.error("Failed to fetch clients:", err);
            if (request === clientRequest) {
              set({ clientsError: err?.message || "Unable to load clients." });
            }
            return null;
          } finally {
            pendingClientRefreshes -= 1;
          }
        },

        fetchMasters: async () => {
          try {
            const imageCatalog = (await listMasters({ includeDependencies: true })) || [];
            const masters = imageCatalog.filter((image) => image.parent_id == null);
            set({ masters, imageCatalog, mastersError: null, mastersLoaded: true });
            return masters;
          } catch (err) {
            console.error("Failed to fetch masters:", err);
            set({ mastersError: err?.message || "Unable to load images.", mastersLoaded: true });
            return null;
          }
        },

        fetchImages: async () =>
          runRequest(
            () => listImages(),
            (imagesRes) => set({ images: imagesRes || [] }),
            "Failed to fetch images:"
          ),

        fetchDatasets: async (zpool) => {
          if (!zpool) {
            set({ datasets: [] });
            return;
          }

          await runRequest(
            () => listDatasets(zpool),
            (datasetsRes) => set({ datasets: datasetsRes || [] }),
            "Failed to fetch datasets:"
          );
        },

        createDataset: async (data) => {
          try {
            const result = await createZfsDataset({
              zpool: data.zpool,
              name: data.name,
              usage_type: data.usage_type,
              size: data.size ?? "",
            });
            return {
              success: true,
              // The backend resolves the effective dataset name (game
              // disks gain a `-games` suffix); prefer it over the input.
              dataset: result?.dataset,
              message:
                result?.message ||
                `Dataset ${data.name} created successfully.`,
            };
          } catch (err) {
            return {
              success: false,
              error: `Failed to create dataset: ${
                err.message || "An unknown error occurred"
              }`,
            };
          }
        },

        deleteDataset: async (name) => {
          try {
            const response = await deleteZfsDataset(name, true);
            return {
              success: true,
              message:
                response.message || `Dataset ${name} deleted successfully.`,
            };
          } catch (err) {
            return {
              success: false,
              // apiRequest throws Error with the server message in `message`
              // (e.g. the 409 dependency guard); surface it verbatim.
              error: `Failed to delete disk: ${
                err.message || "An unknown error occurred"
              }`,
            };
          }
        },

        fetchServices: async () => {
          try {
            const servicesRes = await listServices();
            set({
              services: normalizeServices(servicesRes),
              servicesError: null,
            });
            return servicesRes;
          } catch (err) {
            console.error("Failed to fetch services:", err);
            set({
              servicesError: err?.message || "Unable to load services.",
            });
            return null;
          }
        },

        startService: async (name, authToken) =>
          runServiceAction({
            name,
            action: startService,
            status: "running",
            errorPrefix: "Failed to start service:",
            authToken,
          }),

        stopService: async (name, authToken) =>
          runServiceAction({
            name,
            action: stopService,
            status: "stopped",
            errorPrefix: "Failed to stop service:",
            authToken,
          }),

        restartService: async (name, authToken) =>
          runServiceAction({
            name,
            action: restartService,
            status: "restarting",
            errorPrefix: "Failed to restart service:",
            authToken,
          }),

        enableServiceBoot: async (name) =>
          runServiceAction({
            name,
            action: enableServiceBoot,
            status: "running",
            errorPrefix: "Failed to enable service on boot:",
          }),

        disableServiceBoot: async (name) =>
          runServiceAction({
            name,
            action: disableServiceBoot,
            status: "stopped",
            errorPrefix: "Failed to disable service on boot:",
          }),

        fetchServerInfo: async () =>
          runRequest(
            () => getSystemInfo(),
            (serverInfoRes) => set({ serverInfo: serverInfoRes }),
            "Failed to fetch server info:"
          ),

        fetchServerStatus: async () =>
          runRequest(
            () => getServerStatus(),
            (serverStatusRes) => set({ serverStatus: serverStatusRes }),
            "Failed to fetch server status:"
          ),

        fetchDependencies: async () =>
          runRequest(
            () => checkDependencies(),
            (dependenciesRes) => set({ dependencies: dependenciesRes }),
            "Failed to fetch dependencies:"
          ),

        fetchLicenseInfo: async () =>
          runRequest(
            () => getLicenseInfo(),
            (licenseRes) => set({ licenseInfo: licenseRes }),
            "Failed to fetch license info:"
          ),

        fetchDisks: async () => {
          try {
            const [zpoolStatsRes, zpoolsRes] = await Promise.all([
              getZpoolList(),
              listZpools(),
            ]);
            set({
              zpoolStats: Array.isArray(zpoolStatsRes) ? zpoolStatsRes[0] : null,
              zpoolStatsFetchedAt: Date.now(),
              zpools: zpoolsRes || [],
            });
          } catch (err) {
            console.error("Failed to fetch disk info:", err);
          }
        },

        fetchRamUsage: async () =>
          runRequest(
            () => getRamUsage(),
            (ramUsageRes) => set({ ramUsage: ramUsageRes }),
            "Failed to fetch ram usage:"
          ),

        fetchArcStat: async () =>
          runRequest(
            () => getZfsArcstat(),
            (arcStatRes) => set({ arcStat: arcStatRes }),
            "Failed to fetch arc stat:"
          ),

        fetchData: async (showLoading = true) => {
          if (showLoading) set({ loading: true });
          set({ error: null });
          const {
            fetchClients,
            fetchImages,
            fetchMasters,
            fetchServices,
            fetchDependencies,
            fetchServerInfo,
            fetchServerStatus,
            fetchDisks,
            fetchLicenseInfo,
            fetchRamUsage,
            fetchArcStat,
          } = get();

          try {
            await Promise.allSettled([
              fetchClients(),
              fetchImages(),
              fetchMasters(),
              fetchServices(),
              fetchDependencies(),
              fetchServerInfo(),
              fetchServerStatus(),
              fetchDisks(),
              fetchLicenseInfo(),
              fetchRamUsage(),
              fetchArcStat(),
            ]);
          } catch (err) {
            set({ error: `Unexpected error loading data: ${err}` });
          } finally {
            if (showLoading) set({ loading: false });
          }
        },

        // Lightweight polling to keep client statuses fresh
        startClientStatusPolling: () => {
          const { _pollIntervalId } = get();
          if (_pollIntervalId) return; // already running

          let polling = false;
          const id = setInterval(async () => {
            if (polling || pendingClientRefreshes) return;
            polling = true;
            try {
              const request = clientRequest;
              const newClients = await listClients();
              if (request !== clientRequest || get()._pollIntervalId !== id) return;
              const { clients: currentClients } = get();

              if (hasClientStatusChanges(currentClients, newClients)) {
                set({ clients: newClients });
              }
            } catch (err) {
              // Log polling errors but don't set global error state to avoid UI flickering
              console.warn("Client status polling failed:", err);
            } finally {
              polling = false;
            }
          }, 30000);

          set({ _pollIntervalId: id });
        },

        stopClientStatusPolling: () => {
          const { _pollIntervalId } = get();
          if (_pollIntervalId) {
            clearInterval(_pollIntervalId);
            set({ _pollIntervalId: null });
          }
        },

        fetchConfig: async () => {
          set({ checkingConfig: true, loading: true });
          try {
            const cfg = await readConfig();
            set({ appConfig: cfg });
          } catch (err) {
            set({
              error: `Failed to load config: ${
                err.message ||
                "Check config file in the ~/.config/com.diskless-server."
              }`,
            });
          } finally {
            set({ checkingConfig: false, loading: false });
          }
        },
      };
    },
    {
      name: "diskless", // name of the item in the storage (must be unique)
      storage: createJSONStorage(() => localStorage), // (optional) by default, 'localStorage' is used
      partialize: (state) => ({
        appConfig: state.appConfig,
      }),
    }
  )
);
