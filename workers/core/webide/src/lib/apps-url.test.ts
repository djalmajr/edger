import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { removeServiceWorkers } from "./service-workers";
import { appsUrlQuery, loadAppsUrl, previewAddress } from "./apps-url";

vi.mock("./service-workers", () => ({ removeServiceWorkers: vi.fn() }));

const fetchMock = vi.fn();
const principal = { name: "root" };
const answer = (body: unknown, status = 200) =>
  fetchMock.mockResolvedValue(new Response(JSON.stringify(body), { status }));

beforeEach(() => {
  vi.stubGlobal("fetch", fetchMock);
  vi.stubGlobal("document", {
    baseURI: "https://console.example.com/prefix/webide/",
  });
  vi.stubGlobal("sessionStorage", { getItem: () => "key" });
});
afterEach(() => {
  vi.unstubAllGlobals();
  fetchMock.mockReset();
  vi.mocked(removeServiceWorkers).mockReset();
});

describe("the address of the apps", () => {
  it("comes from the session, asked at the root of the runtime", async () => {
    answer({ appsUrl: "https://apps.example.com", principal });
    expect(await loadAppsUrl()).toBe("https://apps.example.com");
    const [url, init] = fetchMock.mock.calls[0];
    expect(String(url)).toBe(
      "https://console.example.com/prefix/api/admin/session",
    );
    expect(init.headers).toEqual({ "x-api-key": "key" });
    expect(removeServiceWorkers).toHaveBeenCalledOnce();
  });

  it("is null without the option, and with an EdgeR that does not know it", async () => {
    for (const body of [{ appsUrl: null }, {}, { appsUrl: "" }, { appsUrl: 1 }]) {
      answer({ ...body, principal });
      expect(await loadAppsUrl()).toBeNull();
    }
    expect(removeServiceWorkers).not.toHaveBeenCalled();
  });

  it("is never taken from an answer that is not the one of EdgeR", async () => {
    for (const body of ["<h1>Sign in</h1>", "null", "{}", '{"appsUrl":null}', '{"principal":null}']) {
      fetchMock.mockResolvedValue(new Response(body));
      await expect(loadAppsUrl()).rejects.toThrow("The answer did not come from EdgeR.");
    }
  });

  it.each([
    ["the answer", () => new Promise<Response>(() => {})],
    ["the body of the answer", () => Promise.resolve({ json: () => new Promise(() => {}), ok: true, status: 200 })],
  ])("waits 30 s for %s, ends the request and does not ask again", async (_what, never) => {
    vi.useFakeTimers();
    try {
      fetchMock.mockImplementation(never);
      let reason: Error | undefined;
      loadAppsUrl().catch((error: Error) => (reason = error));
      await vi.advanceTimersByTimeAsync(29_900);
      expect(reason).toBeUndefined();
      expect(fetchMock.mock.calls[0][1].signal.aborted).toBe(false);
      await vi.advanceTimersByTimeAsync(200);
      expect(reason?.message).toBe("No answer from EdgeR after 30 seconds.");
      expect(fetchMock.mock.calls[0][1].signal.aborted).toBe(true);
      expect(appsUrlQuery.retry(0, reason!)).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("ends the request when the page no longer wants it, and leaves no timer", async () => {
    vi.useFakeTimers();
    try {
      const page = new AbortController();
      fetchMock.mockImplementation(
        (_url, { signal }: { signal: AbortSignal }) =>
          new Promise((_done, fail) => signal.addEventListener("abort", () => fail(signal.reason))),
      );
      const read = loadAppsUrl(page.signal);
      page.abort(new Error("left"));
      await expect(read).rejects.toThrow("left");
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("asks again after a failure, but not after a refused credential", async () => {
    const reasonOf = async (status: number) => {
      answer({}, status);
      return loadAppsUrl().then(
        () => expect.unreachable(),
        (reason: Error) => reason,
      );
    };
    expect(appsUrlQuery.retry(0, await reasonOf(503))).toBe(true);
    expect(appsUrlQuery.retry(2, await reasonOf(503))).toBe(false);
    for (const status of [401, 403])
      expect(appsUrlQuery.retry(0, await reasonOf(status))).toBe(false);
  });

  it("goes before the path that the project keeps", () => {
    const path = "/app@1.0.0";
    expect(previewAddress(path, "https://apps.example.com")).toBe(
      "https://apps.example.com/app@1.0.0",
    );
    expect(previewAddress(path, null)).toBe(path);
    expect(previewAddress(path, undefined)).toBe(path);
    expect(previewAddress("", "https://apps.example.com")).toBe("");
  });
});
