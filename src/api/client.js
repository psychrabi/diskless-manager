const API_BASE_URL = "";

let authToken = null;

export function setAuthToken(token) {
  authToken = token;
  if (token) {
    localStorage.setItem("authToken", token);
  } else {
    localStorage.removeItem("authToken");
  }
}

export function getAuthToken() {
  if (!authToken) {
    authToken = localStorage.getItem("authToken");
  }
  return authToken;
}

function bearerHeaders(token) {
  return token ? { Authorization: `Bearer ${token}` } : {};
}

function isJson(contentType) {
  return contentType?.includes("application/json");
}

function httpError(status, statusText, payload) {
  const message = [payload?.message, payload?.error].find(
    (value) => typeof value === "string" && value.length > 0,
  );
  const error = new Error(message ?? `API request failed: ${status} ${statusText}`);
  error.status = status;
  if (typeof payload?.code === "string") error.code = payload.code;
  if (typeof payload?.operation_id === "string") error.operation_id = payload.operation_id;
  if (payload && Object.hasOwn(payload, "details")) error.details = payload.details;
  return error;
}

async function tryErrorPayload(readJson) {
  try {
    return await readJson();
  } catch {
    // A malformed or non-JSON body must not hide the HTTP status.
    return undefined;
  }
}

/**
 * Uploads a request body with XMLHttpRequest so callers can report transfer
 * progress, which fetch does not expose. The request is owned by this module
 * and is not tied to a React component lifecycle.
 *
 * @param {string} endpoint API path.
 * @param {BodyInit} body Request body, typically FormData.
 * @param {{ onProgress?: (fraction: number) => void }} [options]
 *   `onProgress` receives a 0..1 fraction while the request body is sent.
 */
export function apiUpload(endpoint, body, { onProgress } = {}) {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", `${API_BASE_URL}${endpoint}`);

    for (const [name, value] of Object.entries(bearerHeaders(getAuthToken()))) {
      xhr.setRequestHeader(name, value);
    }

    if (onProgress) {
      xhr.upload.onprogress = (event) => {
        if (event.lengthComputable && event.total > 0) {
          onProgress(event.loaded / event.total);
        }
      };
      // Some browsers do not deliver a final 100% progress event.
      xhr.upload.onload = () => onProgress(1);
    }

    xhr.onload = async () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        if (isJson(xhr.getResponseHeader("content-type"))) {
          try {
            resolve(JSON.parse(xhr.responseText));
          } catch {
            reject(new Error("The server returned an invalid JSON response."));
          }
        } else {
          resolve(xhr.responseText);
        }
        return;
      }
      const payload = await tryErrorPayload(() => JSON.parse(xhr.responseText));
      reject(httpError(xhr.status, xhr.statusText, payload));
    };
    xhr.onerror = () => reject(new Error("Network error during upload."));
    xhr.ontimeout = () => reject(new Error("The upload timed out."));

    xhr.send(body);
  });
}

/** Return a successful raw response for callers that need headers or a download body. */
export async function apiFetch(endpoint, options = {}) {
  const { authToken, ...fetchOptions } = options;
  const token = authToken === undefined ? getAuthToken() : authToken;
  const response = await fetch(`${API_BASE_URL}${endpoint}`, {
    ...fetchOptions,
    headers: { ...fetchOptions.headers, ...bearerHeaders(token) },
  });
  if (!response.ok) {
    const payload = await tryErrorPayload(() => response.json());
    throw httpError(response.status, response.statusText, payload);
  }
  return response;
}

export async function apiRequest(endpoint, options = {}) {
  const response = await apiFetch(endpoint, {
    ...options,
    headers: {
      ...(options.body instanceof FormData ? {} : { "Content-Type": "application/json" }),
      ...options.headers,
    },
  });
  return isJson(response.headers.get("content-type")) ? response.json() : response.text();
}
