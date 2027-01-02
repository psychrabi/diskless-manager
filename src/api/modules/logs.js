import { apiRequest } from "../client";

export async function getLogs(unit = null, lines = 50, date = "") {
  const params = new URLSearchParams({ lines });
  if (unit) params.set("unit", unit);
  if (date) params.set("date", date);
  return apiRequest(`/api/logs?${params}`);
}

export async function getLogDates() {
  return apiRequest("/api/logs/dates");
}

export async function clearLogs() {
  return apiRequest("/api/logs", { method: "DELETE" });
}
