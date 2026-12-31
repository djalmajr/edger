import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
// Registers the shared bun-only union mocks (icon barrel + dropdown-menu)
// before any consumer loads; inert under the vite-backed runner.
import "./bun-ui-mocks";

// Imported after the bun mocks are registered: a static import would resolve
// the @edger/ui barrel (and its virtual ~icons modules) before the stubs
// exist — the same reason the sibling fixture files import dynamically.
let helpers: typeof import("./column-visibility");

// The column ids passed by the screens never include the actions column: it
// is not hideable, so a stored actions flag must be dropped on load.
const COLUMN_IDS = ["name", "permissions", "workers"] as const;
const KNOWN = new Set<string>(COLUMN_IDS);
const FALLBACK = { permissions: false };

beforeAll(async () => {
  if (!("happyDOM" in globalThis)) {
    GlobalRegistrator.register({ url: "http://localhost/cpanel/" });
  }
  helpers = await import("./column-visibility");
});

const KEYS_STORAGE = () => helpers.columnVisibilityStorageKey("keys");
const USERS_STORAGE = () => helpers.columnVisibilityStorageKey("users");

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

// Shadow the fixture window's localStorage getter with one that throws
// (blocked storage, private contexts) and restore the previous descriptor in
// finally. The read/write helpers access window.localStorage inside their
// try, so a throwing getter must look like "storage unavailable", never like
// a page error.
function withBlockedLocalStorageGetter<T>(run: () => T): T {
  const previous = Object.getOwnPropertyDescriptor(window, "localStorage");
  Object.defineProperty(window, "localStorage", {
    configurable: true,
    get() {
      throw new Error("SecurityError: localStorage access blocked");
    },
  });
  try {
    return run();
  } finally {
    if (previous) {
      Object.defineProperty(window, "localStorage", previous);
    } else {
      delete (window as { localStorage?: unknown }).localStorage;
    }
  }
}

describe("sanitizeVisibility", () => {
  it("keeps only known column ids with boolean flags", () => {
    expect(
      helpers.sanitizeVisibility(
        { permissions: true, workers: "yes", actions: false, bogus: 1 },
        KNOWN,
      ),
    ).toEqual({ permissions: true });
  });

  it("rejects non-object payloads", () => {
    expect(helpers.sanitizeVisibility(null, KNOWN)).toEqual({});
    expect(helpers.sanitizeVisibility("true", KNOWN)).toEqual({});
    expect(helpers.sanitizeVisibility(true, KNOWN)).toEqual({});
    expect(helpers.sanitizeVisibility([true], KNOWN)).toEqual({});
  });
});

describe("sanitizeOrder", () => {
  it("keeps only known ids, without repeats", () => {
    expect(
      helpers.sanitizeOrder(
        ["workers", "name", "workers", "bogus", 7],
        KNOWN,
      ),
    ).toEqual(["workers", "name"]);
  });

  it("rejects non-array payloads", () => {
    expect(helpers.sanitizeOrder(null, KNOWN)).toEqual([]);
    expect(helpers.sanitizeOrder("workers,name", KNOWN)).toEqual([]);
    expect(helpers.sanitizeOrder({ 0: "name" }, KNOWN)).toEqual([]);
  });
});

describe("stored columns (isolated read/write)", () => {
  it("round-trips a sanitized preference", () => {
    const key = KEYS_STORAGE();
    helpers.writeStoredColumns(
      key,
      { permissions: true, workers: false },
      ["workers", "name"],
    );
    expect(helpers.readStoredColumns(key, KNOWN, FALLBACK)).toEqual({
      order: ["workers", "name"],
      visibility: { permissions: true, workers: false },
    });
  });

  it("reads a value an older console wrote (bare visibility map)", () => {
    const key = KEYS_STORAGE();
    localStorage.setItem(
      key,
      JSON.stringify({ permissions: true, workers: false }),
    );
    expect(helpers.readStoredColumns(key, KNOWN, FALLBACK)).toEqual({
      order: [],
      visibility: { permissions: true, workers: false },
    });
  });

  it("falls back to the defaults when nothing is stored", () => {
    expect(helpers.readStoredColumns(KEYS_STORAGE(), KNOWN, FALLBACK)).toEqual({
      visibility: FALLBACK,
      order: [],
    });
  });

  it("keeps the defaults for an invalid payload or unknown ids only", () => {
    const key = KEYS_STORAGE();
    localStorage.setItem(key, "{not-json");
    expect(helpers.readStoredColumns(key, KNOWN, FALLBACK)).toEqual({
      visibility: FALLBACK,
      order: [],
    });
    localStorage.setItem(
      key,
      JSON.stringify({
        order: ["bogus"],
        visibility: { bogus: false, permissions: true },
      }),
    );
    expect(helpers.readStoredColumns(key, KNOWN, FALLBACK)).toEqual({
      order: [],
      visibility: { permissions: true },
    });
  });

  it("keeps the page working when the localStorage getter itself throws", () => {
    const key = KEYS_STORAGE();
    expect(
      withBlockedLocalStorageGetter(() =>
        helpers.readStoredColumns(key, KNOWN, FALLBACK),
      ),
    ).toEqual({ order: [], visibility: FALLBACK });
    expect(
      withBlockedLocalStorageGetter(() =>
        helpers.writeStoredColumns(key, { permissions: true }, []),
      ),
    ).toBeUndefined();
  });
});

describe("useColumnVisibility", () => {
  function renderVisibility(storageKey: string) {
    return renderHook(() =>
      helpers.useColumnVisibility({
        columnIds: COLUMN_IDS,
        defaultVisibility: FALLBACK,
        storageKey,
      }),
    );
  }

  it("falls back to the defaults when nothing is stored", () => {
    const { result } = renderVisibility(KEYS_STORAGE());
    expect(result.current.columnVisibility).toEqual(FALLBACK);
    expect(result.current.columnOrder).toEqual([]);
  });

  it("restores the stored preference on mount (reload)", () => {
    const key = KEYS_STORAGE();
    localStorage.setItem(
      key,
      JSON.stringify({
        order: ["workers", "permissions", "name"],
        visibility: { permissions: true, workers: false },
      }),
    );
    const { result } = renderVisibility(key);
    expect(result.current.columnVisibility).toEqual({
      permissions: true,
      workers: false,
    });
    expect(result.current.columnOrder).toEqual([
      "workers",
      "permissions",
      "name",
    ]);
  });

  it("drops a stored actions flag so the actions column stays visible", () => {
    const key = KEYS_STORAGE();
    localStorage.setItem(
      key,
      JSON.stringify({
        order: [],
        visibility: { actions: false, permissions: true },
      }),
    );
    const { result } = renderVisibility(key);
    expect(result.current.columnVisibility).toEqual({ permissions: true });
  });

  it("persists toggles and keeps the keys/users tables isolated", () => {
    const { result } = renderVisibility(KEYS_STORAGE());
    act(() => {
      result.current.onColumnVisibilityChange((previous) => ({
        ...previous,
        permissions: true,
      }));
    });
    expect(result.current.columnVisibility).toEqual({ permissions: true });
    expect(JSON.parse(localStorage.getItem(KEYS_STORAGE())!)).toEqual({
      order: [],
      visibility: { permissions: true },
    });
    const { result: users } = renderVisibility(USERS_STORAGE());
    expect(users.current.columnVisibility).toEqual(FALLBACK);
  });

  it("persists an order change and gives it back on a reload", () => {
    const { result } = renderVisibility(KEYS_STORAGE());
    act(() => {
      result.current.setColumnOrder(["workers", "name", "permissions"]);
    });
    expect(result.current.columnOrder).toEqual([
      "workers",
      "name",
      "permissions",
    ]);
    expect(
      JSON.parse(localStorage.getItem(KEYS_STORAGE())!).order,
    ).toEqual(["workers", "name", "permissions"]);
    const reloaded = renderVisibility(KEYS_STORAGE());
    expect(reloaded.result.current.columnOrder).toEqual([
      "workers",
      "name",
      "permissions",
    ]);
  });

  it("controls both slices through one state object", () => {
    const { result } = renderVisibility(KEYS_STORAGE());
    act(() => {
      result.current.setColumnOrder(["workers", "name"]);
    });
    expect(result.current.columnState).toEqual({
      columnOrder: ["workers", "name"],
      columnVisibility: FALLBACK,
    });
  });

  it("keeps the state working when storage reads or writes fail", () => {
    vi.spyOn(localStorage, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    const { result } = renderVisibility(KEYS_STORAGE());
    expect(result.current.columnVisibility).toEqual(FALLBACK);
    vi.spyOn(localStorage, "setItem").mockImplementation(() => {
      throw new Error("quota exceeded");
    });
    act(() => {
      result.current.onColumnVisibilityChange((previous) => ({
        ...previous,
        permissions: true,
      }));
    });
    expect(result.current.columnVisibility).toEqual({ permissions: true });
  });
});
