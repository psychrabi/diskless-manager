import { apiRequest } from "../client";

export function getClientIoMetrics(signal) {
  return apiRequest("/api/dashboard/clients/io-metrics", { signal });
}
