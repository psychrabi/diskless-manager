import { apiRequest } from "../client";

export async function listServices() {
  const services = await apiRequest("/api/services");
  // Older servers include the storage implementation in the display name.
  return services?.map((service) =>
    service.name === "iscsi" && service.display_name === "iSCSI Target (LIO)"
      ? { ...service, display_name: "iSCSI Target" }
      : service,
  );
}

export async function startService(name, authToken) {
  return apiRequest(`/api/services/${name}/start`, { method: "POST", authToken });
}
export async function stopService(name, authToken) {
  return apiRequest(`/api/services/${name}/stop`, { method: "POST", authToken });
}

export async function restartService(name, authToken) {
  return apiRequest(`/api/services/${encodeURIComponent(name)}/restart`, {
    method: "POST",
    authToken,
  });
}

export async function enableServiceBoot(name) {
  return apiRequest(`/api/services/${encodeURIComponent(name)}/boot/enable`, {
    method: "POST",
  });
}

export async function disableServiceBoot(name) {
  return apiRequest(`/api/services/${encodeURIComponent(name)}/boot/disable`, {
    method: "POST",
  });
}

export async function getFirewallStatus() {
  return apiRequest("/api/system/firewall");
}

export async function startAllServices() {
  return apiRequest("/api/services/all/start", { method: "POST" });
}

export async function stopAllServices() {
  return apiRequest("/api/services/all/stop", { method: "POST" });
}

export async function restartManager() {
  return apiRequest("/api/system/restart-manager", { method: "POST" });
}

export async function restartAllServices() {
  return apiRequest("/api/services/all/restart", { method: "POST" });
}

export async function installService(service) {
  return apiRequest("/api/services/install", {
    method: "POST",
    body: JSON.stringify({ service }),
  });
}

export async function getServiceConfig(serviceName) {
  return apiRequest(`/api/services/${encodeURIComponent(serviceName)}/config`);
}

export async function saveServiceConfig(serviceName, config) {
  return apiRequest(
    `/api/services/${encodeURIComponent(serviceName)}/configure`,
    {
      method: "POST",
      body: JSON.stringify(config),
    },
  );
}

export async function configureService(serviceName) {
  return apiRequest(
    `/api/services/${encodeURIComponent(serviceName)}/configure`,
    {
      method: "POST",
    },
  );
}
