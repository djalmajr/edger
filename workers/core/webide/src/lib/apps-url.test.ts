import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { removeServiceWorkers } from "./service-workers";
import { appsUrlQuery, loadAppsUrl, previewAddress } from "./apps-url";

vi.mock("./service-workers", () => ({ removeServiceWorkers: vi.fn() }));

const fetchMock = vi.fn();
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
    answer({ appsUrl: "https://apps.example.com" });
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
      answer(body);
      expect(await loadAppsUrl()).toBeNull();
    }
    expect(removeServiceWorkers).not.toHaveBeenCalled();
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
