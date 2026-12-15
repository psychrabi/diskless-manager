export const DEFAULTS = {
  host: "",
  username: "",
  password: "",
  executablePath: "",
  imageId: "",
  snapshot: "",
  newName: "",
  portal: "",
  imagePath: "",
  driverRoot: "",
  imageIndex: 1,
  allowDirtyHive: false,
  increaseDiskTimeout: true,
  disableTaskOffload: false,
  disableCrashDump: false,
  clearPagingFiles: false,
  computerName: "",
  convertStaticIpv4ToDhcp: false,
  clearStaleDriveLetters: false,
};

export const REMEMBER_KEY = "diskless.windows-servicing";

// Mirrors the server's NetBIOS rule so an invalid name is caught before a
// clone is created, without replacing the server-side validation.
export function validateComputerName(value) {
  const name = value.trim();
  if (!name) return "";
  if (name.length > 15) return "Use at most 15 characters.";
  if (!/^[A-Za-z0-9-]+$/.test(name)) {
    return "Use letters, digits and hyphens only.";
  }
  if (name.startsWith("-") || name.endsWith("-")) {
    return "Do not start or end with a hyphen.";
  }
  if (/^[0-9]+$/.test(name)) return "Do not use digits only.";
  return "";
}

// Restores the browser-saved form. SSH credentials are never persisted.
export function rememberedSettings(defaultDriverInstallStrategy) {
  try {
    const saved = JSON.parse(localStorage.getItem(REMEMBER_KEY));
    if (!saved || typeof saved !== "object") return null;
    const form = { ...DEFAULTS };
    for (const key of Object.keys(DEFAULTS)) {
      if (key !== "username" && key !== "password" && typeof saved.form?.[key] === typeof DEFAULTS[key]) {
        form[key] = saved.form[key];
      }
    }
    return {
      form,
      imageMode: saved.imageMode === "wim" ? "wim" : "managed",
      driverSource: saved.driverSource === "remote" ? "remote" : "catalog",
      driverInstallStrategy:
        saved.driverInstallStrategy === "nexboot_boot_time"
          ? "nexboot_boot_time"
          : saved.driverInstallStrategy === "offline_dism"
            ? "offline_dism"
            : defaultDriverInstallStrategy,
      selectedDriverIds: Array.isArray(saved.selectedDriverIds)
        ? saved.selectedDriverIds.filter((id) => typeof id === "string") : [],
    };
  } catch {
    return null;
  }
}

/**
 * Returns why Dry Run / Prepare and Commit cannot start, or `null` when they
 * can. A `null` result is exactly the condition the actions require, so the
 * explanation shown next to a disabled action never disagrees with it.
 */
export function getRunBlocker({
  worker,
  form,
  imageMode,
  driverSource,
  selectedDriverIds,
  personalizationPlan,
  computerNameError,
  updateProblem,
}) {
  if (!form.host.trim() || !form.username.trim()) {
    return "Enter the Windows host and SSH username, then check the worker.";
  }
  if (!worker) return "Check the worker before running a preparation.";
  if (!worker.available) return "The worker's DISM/reg.exe servicing dependencies are unavailable.";
  if (!worker.elevated) return "The worker SSH session is not elevated.";
  if (imageMode === "managed") {
    if (!worker.iscsi_volume_servicing) {
      return "Update the Windows helper to enable managed image servicing.";
    }
    if (!worker.personalization && personalizationPlan) {
      return "This worker helper does not support personalization. Update the helper or clear the plan.";
    }
    if (!form.imageId || !form.snapshot) return "Select a source Windows image and snapshot.";
    if (!form.newName.trim()) return "Enter a new image name.";
    if (!form.portal.trim()) return "Enter the server iSCSI address.";
  } else {
    if (!form.imagePath.trim()) return "Enter the WIM image path on the worker.";
    if (!(Number(form.imageIndex) > 0)) return "Enter a WIM index of 1 or more.";
  }
  if (computerNameError) return "Fix the computer name.";
  if (updateProblem) return updateProblem;
  if (driverSource === "catalog") {
    if (imageMode !== "managed" && selectedDriverIds.length === 0) {
      return "Select at least one imported driver package.";
    }
  } else if (!form.driverRoot.trim()) {
    return "Enter the driver package root on the worker.";
  }
  return null;
}

/** Commit-only restriction on top of {@link getRunBlocker}. */
export function getCommitBlocker({ imageMode, driverSource }) {
  if (imageMode === "managed" && driverSource === "remote") {
    return "Prepare and Commit needs imported packages for managed images: worker folder packages cannot be recorded in a tested revision. Use Dry Run, or switch to Imported packages.";
  }
  return null;
}

/** Returns why Publish Version cannot run, or `null` when it can. */
export function getPublishBlocker({ imageMode, form, computerNameError }) {
  if (imageMode !== "managed") return "Publishing a version applies to managed image snapshots only.";
  if (!form.newName.trim()) return "Enter a new image name to publish a version.";
  if (computerNameError) return "Fix the computer name before publishing.";
  return null;
}
