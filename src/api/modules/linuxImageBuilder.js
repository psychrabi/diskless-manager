import { apiRequest } from "../client";

/** Running and recently finished ISO checks and image builds, newest first. */
export function listLinuxImageOperations() {
  return apiRequest("/api/images/linux-builder/operations");
}

export function preflightLinuxImageBuild(request) {
  return apiRequest("/api/images/linux-builder/preflight", {
    method: "POST",
    body: JSON.stringify(request),
  });
}

export function buildLinuxImage(request) {
  return apiRequest("/api/images/linux-builder/build", {
    method: "POST",
    body: JSON.stringify(request),
  });
}
