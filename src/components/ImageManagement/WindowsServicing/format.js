const BOOT_NIC_BINDING_STATES = {
  device_instance:
    "A recorded device instance can bind this NIC before PnP runs.",
  critical_device_database:
    "Only a CriticalDeviceDatabase entry covers this NIC; the image records no device instance for it.",
  class_binding:
    "Only a network-class binding exists; it does not start the NIC before the iSCSI root.",
  missing:
    "No device instance, class binding or CriticalDeviceDatabase entry covers this NIC.",
};

export function describeBootNicBinding(binding) {
  const description = BOOT_NIC_BINDING_STATES[binding?.state] || "";
  if (binding?.planned_critical_device_database) {
    return `${description} This run adds a CriticalDeviceDatabase entry for it.`.trim();
  }
  return description;
}

export function formatRegistryValue(value) {
  if (!value || typeof value !== "object") return String(value ?? "");
  if (value.type === "dword") return "DWORD " + value.value;
  if (value.type === "multi_string") {
    return value.value?.length ? value.value.join(", ") : "(empty multi-string)";
  }
  return JSON.stringify(value);
}

export function formatBytes(value) {
  if (!Number.isFinite(value)) return "";
  if (value < 1024) return value + " B";
  if (value < 1024 * 1024) return (value / 1024).toFixed(1) + " KiB";
  if (value < 1024 * 1024 * 1024) {
    return (value / (1024 * 1024)).toFixed(1) + " MiB";
  }
  return (value / (1024 * 1024 * 1024)).toFixed(2) + " GiB";
}
