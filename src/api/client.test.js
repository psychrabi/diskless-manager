import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { apiRequest, apiUpload, setAuthToken } from "./client";

let xhr;

class FakeUpload {
  headers = {};
  upload = {};

  constructor() {
    xhr = this;
  }

  open(method, url) {
    this.method = method;
    this.url = url;
  }

  setRequestHeader(name, value) {
    this.headers[name] = value;
  }

  getResponseHeader(name) {
    return name === "content-type" ? this.contentType : null;
  }

  send(body) {
    this.body = body;
  }

  respond({ status, statusText, body, contentType }) {
    this.status = status;
    this.statusText = statusText;
    this.responseText = body;
    this.contentType = contentType;
    this.onload();
  }
}

const fromFetch = (response) => {
  fetch.mockResolvedValue(new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers: { "Content-Type": response.contentType },
  }));
  return apiRequest("/api/test");
};

const fromUpload = (response) => {
  const request = apiUpload("/api/test", new FormData());
  xhr.respond(response);
  return request;
};

beforeEach(() => {
  setAuthToken(null);
  vi.stubGlobal("fetch", vi.fn());
  vi.stubGlobal("XMLHttpRequest", FakeUpload);
});

afterEach(() => {
  setAuthToken(null);
  vi.unstubAllGlobals();
});

describe.each([["fetch", fromFetch], ["upload", fromUpload]])("%s HTTP failures", (_name, request) => {
  it("retains diagnostic fields from the server error contract", async () => {
    const payload = {
      code: "state_conflict",
      message: "Client has an active session",
      operation_id: "test-operation",
      details: { client_id: "test-client" },
    };
    await expect(request({
      status: 409, statusText: "Conflict", body: JSON.stringify(payload), contentType: "application/json",
    })).rejects.toMatchObject({ status: 409, ...payload });
  });

  it.each([
    ['{"error":"Legacy error"}', "Legacy error"],
    ['{"message":{}}', "API request failed: 403 Forbidden"],
    ['not json', "API request failed: 403 Forbidden"],
  ])("keeps the HTTP status for body %s", async (body, message) => {
    await expect(request({
      status: 403, statusText: "Forbidden", body, contentType: "application/json",
    })).rejects.toMatchObject({ status: 403, message });
  });
});

it("uses the explicit request token and allows opting out of stored auth", async () => {
  setAuthToken("stored-token");
  fetch.mockImplementation(() => Promise.resolve(new Response("{}", {
    headers: { "Content-Type": "application/json" },
  })));
  const body = new FormData();
  await apiRequest("/api/test", { method: "POST", body, authToken: "override-token" });
  await apiRequest("/api/test", { authToken: null });
  expect(fetch).toHaveBeenNthCalledWith(1, "/api/test", {
    method: "POST", body, headers: { Authorization: "Bearer override-token" },
  });
  expect(fetch).toHaveBeenNthCalledWith(2, "/api/test", {
    headers: { "Content-Type": "application/json" },
  });
});

it("sends the upload body with bearer auth and reports completion", async () => {
  setAuthToken("stored-token");
  const body = new FormData();
  const onProgress = vi.fn();
  const request = apiUpload("/api/test", body, { onProgress });
  expect(xhr).toMatchObject({
    method: "POST", url: "/api/test", headers: { Authorization: "Bearer stored-token" }, body,
  });
  xhr.upload.onprogress({ lengthComputable: true, loaded: 20, total: 100 });
  xhr.upload.onload();
  xhr.respond({ status: 201, body: '{"ok":true}', contentType: "application/json" });
  await expect(request).resolves.toEqual({ ok: true });
  expect(onProgress.mock.calls).toEqual([[0.2], [1]]);
});
