import { getSettings, saveSettings } from "@/api/modules/system";
import { configureService } from "@/api/modules/services";
import { getNetworkInterfaces, detectServerNetwork, applyNetworkSettings as applyNetworkSettingsApi } from "@/api/modules/network";
import { updateAdminPassword } from "@/api/modules/auth";
import { activateLicense as activateLicenseApi } from "@/api/modules/license";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { useCallback } from "react";

export const useSettings = () => {
  const { error, success } = useToastStore();
  const fetchConfig = useAppStore((state) => state.fetchConfig);

  const withLoading = useCallback(async (task) => {
    return await task();
  }, []);

  const updateSettingsSection = useCallback(
    async ({
      section,
      config,
      toastTitle,
      successMessage,
      serviceName,
      getErrorMessage = (err) => err?.message || String(err),
    }) =>
      withLoading(async () => {
        try {
          const currentSettings = await getSettings();
          const updatedSettings = {
            ...currentSettings,
            [section]: {
              ...currentSettings[section],
              ...config,
            },
          };

          await saveSettings(updatedSettings);

          if (serviceName) {
            await configureService(serviceName);
          }

          await fetchConfig();
          success(toastTitle, successMessage);
          return true;
        } catch (err) {
          error(toastTitle, getErrorMessage(err));
          return false;
        }
      }),
    [error, fetchConfig, success, withLoading]
  );

  const updateDhcp = useCallback(
    (config) =>
      updateSettingsSection({
        section: "dhcp",
        config,
        toastTitle: "DHCP Settings",
        successMessage: "DHCP configuration saved successfully",
        serviceName: config.enabled === false ? null : "dhcp",
        getErrorMessage: (err) =>
          `Failed to configure DHCP server: ${err?.message ?? err}`,
      }),
    [updateSettingsSection]
  );

  const updateTftp = useCallback(
    (tftpConfig) =>
      updateSettingsSection({
        section: "tftp",
        config: tftpConfig,
        toastTitle: "TFTP Settings",
        successMessage: "TFTP configuration saved successfully",
        serviceName: "tftp",
      }),
    [updateSettingsSection]
  );

  const updateHttp = useCallback(
    (httpConfig) =>
      updateSettingsSection({
        section: "http",
        config: httpConfig,
        toastTitle: "HTTP Settings",
        successMessage: "HTTP configuration saved successfully",
        serviceName: "http",
        getErrorMessage: (err) =>
          err?.message || err || "Failed to configure HTTP server",
      }),
    [updateSettingsSection]
  );
  const updateIscsi = useCallback(
    (iscsiConfig) =>
      updateSettingsSection({
        section: "iscsi",
        config: iscsiConfig,
        toastTitle: "ISCSI Settings",
        successMessage: "ISCSI configuration saved successfully",
        serviceName: "iscsi",
        getErrorMessage: (err) =>
          err?.message || err || "Failed to configure ISCSI server",
      }),
    [updateSettingsSection]
  );

  const updateSamba = useCallback(
    (sambaConfig) =>
      updateSettingsSection({
        section: "samba",
        config: sambaConfig,
        toastTitle: "Samba Settings",
        successMessage: "Samba configuration saved successfully",
        serviceName: "samba",
      }),
    [updateSettingsSection]
  );
  const updateServer = useCallback(
    (serverConfig) =>
      updateSettingsSection({
        section: "server",
        config: serverConfig,
        toastTitle: "Server Settings",
        successMessage: "Server configuration saved successfully",
      }),
    [updateSettingsSection]
  );

  const fetchInterfaces = useCallback(async () => {
    try {
      return await getNetworkInterfaces();
    } catch {
      error("Network Interfaces", "Failed to fetch network interfaces");
      return [];
    }
  }, [error]);

  const detectNetwork = useCallback(async () => {
    try {
      return await detectServerNetwork();
    } catch {
      error("Network Detection", "Failed to auto-detect network settings");
      return null;
    }
  }, [error]);
  const applyNetworkSettings = useCallback(async () => {
    return withLoading(async () => {
      try {
        const response = await applyNetworkSettingsApi({});
        success("Network Applied", response);
        return true;
      } catch (err) {
        error("Network Apply Failed", err.message || String(err));
        return false;
      }
    });
  }, [error, success, withLoading]);

  const updatePassword = useCallback(
    (oldPassword, newPassword) =>
      withLoading(async () => {
        try {
          const response = await updateAdminPassword({
            old_password: oldPassword,
            new_password: newPassword,
          });
          if (response) success("Admin Password", response.message || response);
          return true;
        } catch (err) {
          error("Admin Password", err.message || "An unknown error occurred");
          return false;
        }
      }),
    [error, success, withLoading]
  );

  const activateLicense = useCallback(
    (key) =>
      withLoading(async () => {
        try {
          const resp = await activateLicenseApi(key);
          success(
            "License Activated",
            resp?.message || "License activated successfully"
          );
          return true;
        } catch (err) {
          error("License Activation Failed", err?.message || String(err));
          return false;
        }
      }),
    [error, success, withLoading]
  );

  return {
    updateClientFeatures: (config) => updateSettingsSection({
      section: "client_features", config, toastTitle: "Client Features",
      successMessage: "Client feature settings saved",
    }),
    updateLiveBoot: (config) => updateSettingsSection({
      section: "live_boot", config, toastTitle: "Live Boot",
      successMessage: "Live boot menu saved",
    }),
    updateClientLifecycle: (config) => updateSettingsSection({
      section: "client_lifecycle", config, toastTitle: "Client Storage Lifecycle",
      successMessage: "Offline deletion delay saved",
    }),
    updateStoragePrewarm: (config) => updateSettingsSection({
      section: "storage", config, toastTitle: "Storage Prewarming",
      successMessage: "Writeback prewarming settings saved",
    }),
    updateWindowsServicing: (config) => updateSettingsSection({
      section: "windows_servicing", config, toastTitle: "Windows Servicing",
      successMessage: "Windows servicing worker settings saved",
    }),
    updateEnrollment: (config) => updateSettingsSection({
      section: "enrollment", config, toastTitle: "Enrollment Settings",
      successMessage: "Enrollment window length saved",
    }),
    updateDhcp,
    updateTftp,
    updateHttp,
    updateIscsi,
    updateSamba,
    updateServer,
    fetchInterfaces,
    detectNetwork,
    applyNetworkSettings,
    updatePassword,
    activateLicense,
  };
};
