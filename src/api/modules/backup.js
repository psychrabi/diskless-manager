import { apiFetch, apiRequest } from "../client";

export async function downloadBackup() {
  const response = await apiFetch("/api/system/backup");
  const url = URL.createObjectURL(await response.blob());
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = response.headers.get("content-disposition")?.match(/filename="?([^";]+)"?/i)?.[1] || "diskless-backup.json";
  document.body.appendChild(anchor);
  try {
    anchor.click();
  } finally {
    anchor.remove();
    URL.revokeObjectURL(url);
  }
}

export function restoreBackup(file) {
  return apiRequest("/api/system/restore", { method: "POST", body: file });
}
