import { afterEach, describe, expect, it, vi } from "vitest";

import { removeServiceWorkers } from "./service-workers";

afterEach(() => vi.unstubAllGlobals());

describe("removing the service workers of the origin", () => {
  it("removes each one", async () => {
    const entries = [{ unregister: vi.fn() }, { unregister: vi.fn() }];
    const getRegistrations = vi.fn().mockResolvedValue(entries);
    vi.stubGlobal("navigator", { serviceWorker: { getRegistrations } });
    await removeServiceWorkers();
    for (const entry of entries) expect(entry.unregister).toHaveBeenCalledOnce();
  });

  it("does nothing without the API, as on a plain HTTP address, or when it is refused", async () => {
    vi.stubGlobal("navigator", {});
    await removeServiceWorkers();
    const getRegistrations = vi.fn().mockRejectedValue(new Error("denied"));
    vi.stubGlobal("navigator", { serviceWorker: { getRegistrations } });
    await removeServiceWorkers();
    expect(getRegistrations).toHaveBeenCalledOnce();
  });
});
