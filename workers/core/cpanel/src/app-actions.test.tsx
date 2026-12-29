import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// Root-app test under a simulated clock: importing ./main mounts the REAL app.
// Story: an action fails, or its answer comes late. Each test signs in again.
vi.useFakeTimers({ now: new Date("2026-12-26T12:00:00Z") });

const { act, fireEvent, screen, within } = await import("@testing-library/react");
const { SESSION_KEY } = await import("./lib/api");

const originalFetch = globalThis.fetch;
type Answer = (init?: RequestInit) => Promise<Response> | Response;
// The body of a real Response is read outside the simulated clock.
const json = (body: unknown, status = 200): Answer => () =>
  ({
    json: async () => body,
    ok: status < 400,
    status,
    statusText: "",
    text: async () => JSON.stringify(body),
  }) as Response;
const broken = json({ message: "store unavailable" }, 500);
const refused = json({ message: "unauthorized" }, 401);
const down: Answer = () => Promise.reject(new TypeError("Failed to fetch"));
/** An answer that waits for `release`. */
function held(answer: Answer) {
  let release!: () => void;
  const released = new Promise<void>((done) => (release = done));
  return { answer: () => released.then(() => answer()), release: () => release() };
}

const user = (id: number, username: string, disabled = false) => ({
  createdAt: 1, disabled, id, isRoot: false, lastLoginAt: null, manageable: true,
  mustChangePassword: false, namespaces: ["*"], permissions: ["workers:read"],
  role: "operator", username, workers: ["*"],
});
const key = (id: number, name: string, revokedAt: number | null = null) => ({
  createdAt: 1, id, keyPrefix: "egk_ab", name, namespaces: ["*"],
  permissions: ["workers:read"], revokedAt, role: "operator", workers: ["*"],
});
const session = (id: string, username: string) => ({
  createdAt: 1, current: false, expiresAt: 2_000_000_000, id, lastUsedAt: 1,
  revocable: true, role: "operator", username,
});
const worker = (version: string, status = "enabled") => ({
  kind: "fetch", name: "shop", origin: "user", source: "user", status, version,
});
const good: Record<string, Answer> = {
  "GET /api/admin/login-options": json({ passwordEnabled: true, rootSeeded: true }),
  "GET /api/admin/session": json({
    mustChangePassword: false,
    principal: { isRoot: true, name: "root", role: "admin" },
  }),
  "GET /api/admin/keys": json({ keys: [key(1, "deployer"), key(2, "reader")] }),
  "GET /api/admin/users": json({ users: [user(1, "olivia"), user(2, "bruno"), user(3, "carla", true)] }),
  "GET /api/admin/sessions": json({ sessions: [session("s1", "olivia"), session("s2", "bruno")] }),
  "GET /api/admin/settings": json({
    loginMaxFailures: 5, loginWindowSeconds: 300, passwordEnabled: true, passwordMaxLength: 64,
    passwordMinLength: 8, runtimeVersion: "0.9.1", sessionTtlSeconds: 86_400,
    tenantRoutingEnabled: false, weightedRoutingEnabled: false,
  }),
  "GET /api/admin/workers": json({ workers: [worker("1.0.0"), worker("1.1.0"), worker("1.2.0", "disabled")] }),
  "GET /api/admin/workers/shop/files": json({
    entries: [{ kind: "file", name: "a.txt", size: 1 }, { kind: "file", name: "b.txt", size: 1 }],
  }),
};
let api = { ...good };
const asked: string[] = [];
globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
  const { pathname } = new URL(String(input));
  const call = `${init?.method ?? "GET"} ${pathname}`;
  asked.push(call);
  return (api[call] ?? json({}))(init);
}) as typeof fetch;
const writes = () => asked.filter((call) => !call.startsWith("GET"));

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
await import("./main");

const pass = async (ms: number) => {
  for (let left = ms; left > 0; left -= 50)
    await act(() => vi.advanceTimersByTimeAsync(Math.min(left, 50)));
};
const click = async (element: HTMLElement) => {
  // As a person does: the button that was clicked has the focus.
  element.focus();
  fireEvent.click(element);
  await pass(100);
};
const text = () => document.body.textContent ?? "";
const alerts = () => screen.queryAllByRole("alert").map((alert) => alert.textContent);
const dialog = () => screen.queryByRole("dialog");
const inDialog = (name: string) => within(dialog()!).getByRole("button", { name });
const button = (name: string | RegExp) => screen.getByRole("button", { name });

async function open(path: string) {
  history.replaceState(null, "", path);
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(500);
}
async function signIn(token = "root-key") {
  const field = screen.queryByLabelText("Token");
  if (!field) await click(button("Sign in with token"));
  const input = screen.getByLabelText("Token");
  fireEvent.change(input, { target: { value: token } });
  fireEvent.submit(input.closest("form") as HTMLFormElement);
  await pass(500);
}
async function signOut() {
  if (!sessionStorage.getItem(SESSION_KEY)) return;
  api = { ...good, "GET /api/admin/session": refused };
  await pass(8000);
  expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
}

beforeAll(() => ensureAppDom());
beforeEach(async () => {
  await signOut();
  api = { ...good };
  history.replaceState(null, "", "/cpanel/");
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(50);
  await signIn();
  asked.length = 0;
});
afterAll(async () => {
  await signOut();
  globalThis.fetch = originalFetch;
  vi.useRealTimers();
});

const inRow = (name: string, label: string) => async () => {
  const row = screen.getAllByRole("row").find((row) => row.textContent?.includes(name))!;
  await click(within(row).getByRole("button", { name: label }));
};
const versionAction = (version: string, action: string) => async () => {
  if (!screen.queryByRole("table")) await click(button(/^shop/));
  await inRow(version, "Worker actions")();
  await click(screen.getByRole("menuitem", { name: action }));
};
const CONFIRMED = [
  ["the deletion of a key", "/cpanel/keys", inRow("deployer", "Delete deployer"), inRow("reader", "Delete reader"),
    "POST /api/admin/keys/1/revoke", "Delete", "The key “deployer” still works: it was not deleted. Reason: store unavailable"],
  ["the deletion of a user", "/cpanel/users", inRow("olivia", "Delete"), inRow("bruno", "Delete"),
    "DELETE /api/admin/users/1", "Confirm", "store unavailable"],
  ["the disabling of a user", "/cpanel/users", inRow("olivia", "Disable"), inRow("bruno", "Disable"),
    "PATCH /api/admin/users/1", "Confirm", "store unavailable"],
  ["the end of a session", "/cpanel/sessions", inRow("olivia", "Revoke"), inRow("bruno", "Revoke"),
    "DELETE /api/admin/sessions/s1", "Revoke", "store unavailable"],
  ["the deletion of a version", "/cpanel/workers", versionAction("1.0.0", "Delete version"), versionAction("1.1.0", "Delete version"),
    "DELETE /api/admin/workers/shop", "Delete", "store unavailable"],
  ["the deletion of a file", "/cpanel/workers/shop/1.0.0/files", inRow("a.txt", "Delete a.txt"), inRow("b.txt", "Delete b.txt"),
    "POST /api/admin/workers/shop/files/delete", "Delete", "store unavailable"],
] as const;

describe("an action that asks before", () => {
  it.each(CONFIRMED)("says in the dialog that %s failed, and can be tried again", async (_what, path, ask, askOther, call, confirm, said) => {
    await open(path);
    await ask();
    const answer = held(broken);
    api[call] = answer.answer;
    await click(inDialog(confirm));

    // While it runs, nothing closes the dialog that will say how it ended.
    expect(writes()).toEqual([call]);
    expect(inDialog("Cancel").hasAttribute("disabled")).toBe(true);
    fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });
    await click(inDialog("Close"));
    expect(dialog()).not.toBeNull();
    expect(alerts()).toEqual([]);

    answer.release();
    await pass(300);
    expect(alerts()).toEqual([said]);
    const alert = within(dialog()!).getByRole("alert");
    expect(document.activeElement).toBe(alert);

    // The error belongs to this target only.
    await click(inDialog("Cancel"));
    expect(dialog()).toBeNull();
    expect(alerts()).toEqual([]);
    await askOther();
    expect(dialog()).not.toBeNull();
    expect(alerts()).toEqual([]);
    await click(inDialog("Cancel"));

    await ask();
    api[call] = json({ entries: [], errors: [], ...user(1, "olivia", true) });
    await click(inDialog(confirm));
    await pass(300);
    expect(dialog()).toBeNull();
    expect(alerts()).toEqual([]);
  });

  it("fails at once without a network, and never runs later", async () => {
    await open("/cpanel/users");
    dispatchEvent(new Event("offline"));
    try {
      await inRow("olivia", "Delete")();
      api["DELETE /api/admin/users/1"] = down;
      await click(inDialog("Confirm"));
      expect(within(dialog()!).getByRole("alert").textContent).toBe("Failed to fetch");
      await click(inDialog("Cancel"));
    } finally {
      dispatchEvent(new Event("online"));
    }
    await pass(1000);
    expect(writes()).toEqual(["DELETE /api/admin/users/1"]);
  });
});

describe("a key that was not deleted", () => {
  const REVOKE = "POST /api/admin/keys/1/revoke";
  const DELETE = "DELETE /api/admin/keys/1";
  const LIST = "GET /api/admin/keys";
  const remove = async () => {
    await open("/cpanel/keys");
    await inRow("deployer", "Delete deployer")();
  };

  it("no longer works when only its removal failed, and the next try only removes it", async () => {
    await remove();
    api[DELETE] = broken;
    api[LIST] = json({ keys: [key(1, "deployer", 5), key(2, "reader")] });
    await click(inDialog("Delete"));
    await pass(300);
    expect(alerts()).toEqual([
      "The key “deployer” no longer works, but it is still in the list. Reason: store unavailable",
    ]);
    asked.length = 0;
    api[DELETE] = json({});
    await click(inDialog("Delete"));
    expect(writes()).toEqual([DELETE]);
    expect(dialog()).toBeNull();
  });

  it("may still work when nothing answers", async () => {
    await remove();
    for (const call of [REVOKE, LIST]) api[call] = down;
    await click(inDialog("Delete"));
    await pass(300);
    expect(within(dialog()!).getByRole("alert").textContent).toBe(
      "The key “deployer” may still work: the deletion could not be confirmed. Reason: Failed to fetch",
    );
  });

  const EXPIRED = { ...key(1, "deployer"), expiresAt: 5 };
  const ENDED = "The key “deployer” no longer works, but it is still in the list. Reason: store unavailable";
  const NOT_CONFIRMED =
    "The key “deployer” no longer works, but its removal from the list could not be confirmed. Reason: ";
  it.each([
    ["expired", EXPIRED, [REVOKE], good[LIST], ENDED],
    ["expired, with no list", EXPIRED, [REVOKE], down, `${NOT_CONFIRMED}store unavailable`],
    ["already revoked, with no list", key(1, "deployer", 5), [DELETE], down, `${NOT_CONFIRMED}store unavailable`],
    ["revoked just now, with no list", key(1, "deployer"), [DELETE], down, `${NOT_CONFIRMED}store unavailable`],
  ] as const)("no longer works when it is %s", async (_what, first, fails, list, said) => {
    api[LIST] = json({ keys: [first] });
    await remove();
    if (list === down) api[LIST] = down;
    for (const call of fails) api[call] = broken;
    await click(inDialog("Delete"));
    await pass(300);
    expect(within(dialog()!).getByRole("alert").textContent).toBe(said);

    // The next failure, with nothing to read, does not take that back.
    for (const call of [REVOKE, DELETE, LIST]) api[call] = down;
    await click(inDialog("Delete"));
    await pass(300);
    expect(within(dialog()!).getByRole("alert").textContent).toBe(`${NOT_CONFIRMED}Failed to fetch`);
  });

  it("says it once, however long the list takes", async () => {
    await remove();
    const list = held(good[LIST]);
    api[REVOKE] = broken;
    api[LIST] = list.answer;
    await click(inDialog("Delete"));
    await pass(5000);
    expect(alerts()).toEqual([]);
    expect(inDialog("Cancel").hasAttribute("disabled")).toBe(true);
    list.release();
    await pass(300);
    const said = "The key “deployer” still works: it was not deleted. Reason: store unavailable";
    expect(alerts()).toEqual([said]);
    api[LIST] = down;
    await pass(20_000);
    expect(within(dialog()!).getByRole("alert").textContent).toBe(said);
  });

  it.each([[{}], [null], [{ keys: null }], [{ status: "ok" }]])("is not gone because the answer to the list was %j", async (body) => {
    await remove();
    api[REVOKE] = broken;
    api[LIST] = json(body);
    await click(inDialog("Delete"));
    await pass(300);
    expect(within(dialog()!).getByRole("alert").textContent).toBe(
      "The key “deployer” may still work: the deletion could not be confirmed. Reason: store unavailable",
    );
  });

  it("is not missing from a screen whose list has no keys", async () => {
    api[LIST] = json({});
    await open("/cpanel/keys");
    await pass(1500);
    expect(alerts()).toEqual(["Could not load API keys."]);
    expect(text()).not.toContain("No API keys yet");
  });

  it("is not a failure when only the answer was lost", async () => {
    await remove();
    api[DELETE] = down;
    api[LIST] = json({ keys: [key(2, "reader")] });
    await click(inDialog("Delete"));
    await pass(300);
    expect(dialog()).toBeNull();
    expect(alerts()).toEqual([]);
    expect(text()).not.toContain("deployer");
  });
});

describe("an action of the page", () => {
  const FILES = "/cpanel/workers/shop/1.0.0/files";
  const choose = async (name: string) => {
    const input = document.querySelector<HTMLInputElement>('input[type="file"]')!;
    const file = new File(["x"], name);
    Object.defineProperty(file, "arrayBuffer", {
      value: async () => {
        if (name === "gone.txt") throw new Error("The file could not be read");
        return new ArrayBuffer(1);
      },
    });
    Object.defineProperty(input, "files", { configurable: true, value: [file] });
    fireEvent.change(input);
    await pass(200);
  };
  // The header and the screen have one each, and both do the same.
  const refresh = () => click(screen.getAllByRole("button", { name: "Refresh" })[0]);
  it.each([
    ["a new default version", "/cpanel/workers", "POST /api/admin/workers/shop/promote", versionAction("1.0.0", "Set as default"), "store unavailable"],
    ["a version turned off", "/cpanel/workers", "POST /api/admin/workers/shop/disable", versionAction("1.0.0", "Disable version"), "store unavailable"],
    ["a user turned on", "/cpanel/users", "PATCH /api/admin/users/3", inRow("carla", "Enable"), "store unavailable"],
    ["files sent", FILES, "POST /api/admin/workers/shop/files", () => choose("c.txt"), "store unavailable"],
    ["a download", FILES, "GET /api/admin/workers/shop/files/download", inRow("a.txt", "Download a.txt"), "store unavailable"],
    ["a refresh", "/cpanel/keys", "POST /api/admin/workers/rescan", () => refresh(),
      "EdgeR did not read the apps on disk again. Reason: store unavailable"],
  ] as const)("says that %s failed, with the focus on the message", async (_what, path, call, run, said) => {
    await open(path);
    const answer = held(broken);
    api[call] = answer.answer;
    await run();
    // By then the menu that started it is closed.
    await pass(300);
    answer.release();
    await pass(500);
    expect(alerts()).toEqual([said]);
    expect(document.activeElement).toBe(screen.getByRole("alert"));
    api[call] = json(user(3, "carla"));
    await run();
    await pass(500);
    if (!call.endsWith("download")) expect(alerts()).toEqual([]);
  });

  it("says that a file of this computer could not be read", async () => {
    await open(FILES);
    await choose("gone.txt");
    expect(alerts()).toEqual(["The file could not be read"]);
    expect(writes()).toEqual([]);
  });

  it("forgets the errors of a version when another one opens", async () => {
    await open(FILES);
    api["POST /api/admin/workers/shop/files"] = broken;
    api["GET /api/admin/workers/shop/files/download"] = broken;
    await choose("c.txt");
    await inRow("a.txt", "Download a.txt")();
    await pass(300);
    expect(alerts()).toEqual(["store unavailable", "store unavailable"]);
    await open(FILES.replace("1.0.0", "1.1.0"));
    expect(text()).toContain("a.txt");
    expect(alerts()).toEqual([]);

    // Nor does it get the ones that come late.
    const late = held(broken);
    api["POST /api/admin/workers/shop/files"] = late.answer;
    api["GET /api/admin/workers/shop/files/download"] = late.answer;
    await choose("c.txt");
    await inRow("a.txt", "Download a.txt")();
    await open(FILES);
    late.release();
    await pass(300);
    expect(alerts()).toEqual([]);
  });

  it("says which files were not deleted", async () => {
    await open(FILES);
    api["POST /api/admin/workers/shop/files/delete"] = json({
      entries: [{ kind: "file", name: "a.txt", size: 1 }],
      errors: [{ code: "FORBIDDEN", message: "reserved", path: "a.txt" }],
    });
    await inRow("a.txt", "Delete a.txt")();
    await click(inDialog("Delete"));
    await pass(300);
    expect(dialog()).toBeNull();
    expect(alerts()).toEqual(["a.txt: reserved"]);
  });

  it("shows a dash for the Health of a disabled version", async () => {
    await open("/cpanel/workers");
    if (!screen.queryByRole("table")) await click(button(/^shop/));
    const disabledRow = screen.getAllByRole("row").find((row) => row.textContent?.includes("1.2.0"))!;
    const enabledRow = screen.getAllByRole("row").find((row) => row.textContent?.includes("1.0.0"))!;
    const cells = (row: HTMLElement) =>
      [...row.querySelectorAll("td")].map((cell) => cell.textContent);
    // Version, Pathname, Routing, Health, Processes, Actions.
    expect(cells(disabledRow)[3]).toBe("—");
    expect(cells(enabledRow)[3]).toBe("unobserved");
  });

  it("does not take the focus from where the person writes", async () => {
    await open("/cpanel/users");
    const answer = held(broken);
    api["PATCH /api/admin/users/3"] = answer.answer;
    await inRow("carla", "Enable")();
    const search = screen.getByLabelText("Search users");
    search.focus();
    answer.release();
    await pass(300);
    expect(alerts()).toEqual(["store unavailable"]);
    expect(document.activeElement).toBe(search);
  });

  it("without the permission to read the disk again, Refresh only reads the data", async () => {
    await open("/cpanel/keys");
    api["POST /api/admin/workers/rescan"] = json({ message: "forbidden" }, 403);
    await refresh();
    await pass(300);
    expect(alerts()).toEqual([]);
    expect(asked).toContain("GET /api/admin/keys");
  });

  it("says that the browser did not copy a new key", async () => {
    await open("/cpanel/keys");
    api["POST /api/admin/keys"] = json({ key: key(9, "fresh"), rawKey: "egk_fixture" });
    await click(button("New key"));
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "fresh" } });
    await click(inDialog("Create"));
    await pass(300);
    const clipboard = vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(new Error("denied"));
    await click(inDialog("Copy key"));
    expect(alerts()).toEqual(["The browser did not copy the key. Select the text and copy it."]);
    clipboard.mockRestore();
    await click(inDialog("Done"));
  });
});

describe("a form in a dialog", () => {
  it("stays until its answer, says the failure and forgets it when it closes", async () => {
    await open("/cpanel/keys");
    await click(button("New key"));
    const answer = held(broken);
    api["POST /api/admin/keys"] = answer.answer;
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "fresh" } });
    await click(inDialog("Create"));
    await click(inDialog("Close"));
    expect(dialog()).not.toBeNull();
    answer.release();
    await pass(300);
    expect(document.activeElement).toBe(within(dialog()!).getByRole("alert"));
    await click(inDialog("Cancel"));
    await pass(300);
    await click(button("New key"));
    expect(alerts()).toEqual([]);
    await click(inDialog("Cancel"));
  });
});

describe("a late answer to a session that ended", () => {
  const leave = async () => {
    await click(button("Account"));
    await click(screen.getByRole("menuitem", { name: "Log out" }));
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
  };

  it.each([
    ["Users", "/cpanel/users", "GET /api/admin/users", "olivia"],
    ["Settings", "/cpanel/settings", "GET /api/admin/settings", "0.9.1"],
    ["Active sessions", "/cpanel/sessions", "GET /api/admin/sessions", "olivia"],
    ["API Keys", "/cpanel/keys", "GET /api/admin/keys", "deployer"],
  ])("does not take the data of %s from the next one", async (_name, path, call, data) => {
    const late = held(refused);
    api[call] = late.answer;
    await open(path);
    await leave();
    api[call] = good[call];
    await signIn("another-key");
    await open(path);
    expect(text()).toContain(data);
    late.release();
    await pass(1000);
    expect(text()).toContain(data);
    expect(alerts()).toEqual([]);
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("another-key");
  });

  it("does not end the next one after a change of password", async () => {
    await signOut();
    api = { ...good };
    await signIn("ses-olivia");
    const late = held(json({}));
    api["POST /api/admin/me/password"] = late.answer;
    await click(button("Account"));
    await click(screen.getByRole("menuitem", { name: "Change password" }));
    fireEvent.change(screen.getByLabelText("Current password"), { target: { value: "temp0!Senha123" } });
    fireEvent.change(screen.getByLabelText("New password"), { target: { value: "n0va!Senha456" } });
    await click(inDialog("Change password"));
    expect(writes()).toContain("POST /api/admin/me/password");
    // The server ends the session before it answers.
    api["GET /api/admin/session"] = refused;
    await pass(8000);
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
    api["GET /api/admin/session"] = good["GET /api/admin/session"];
    await signIn("another-key");
    late.release();
    await pass(1000);
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("another-key");
    expect(screen.getByRole("heading", { name: "Overview" })).toBeTruthy();
  });
});

describe("the deploy dialog checks the package first", () => {
  const INSPECT = "POST /api/admin/workers/inspect";
  const accepted = (name: string, warnings: unknown[] = []) =>
    json({
      adapter: null,
      base: null,
      currentDefault: null,
      entrypoint: "index.ts",
      expandedBytes: 10,
      files: 2,
      hosts: [],
      kind: "FetchHandler",
      name,
      namespace: null,
      version: "1.0.0",
      visibility: "public",
      warnings,
    });
  const choose = async (name: string) => {
    const input = document.querySelector('input[type="file"]') as HTMLInputElement;
    fireEvent.change(input, {
      target: { files: [new File(["x"], name, { type: "application/zip" })] },
    });
    await pass(300);
  };
  const openDeploy = async () => {
    await open("/cpanel/workers");
    await click(button("Deploy app"));
    expect(dialog()).not.toBeNull();
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(true);
  };

  it("keeps Deploy disabled while the check runs, then enables it", async () => {
    await openDeploy();
    const heldAnswer = held(accepted("heldy"));
    api[INSPECT] = heldAnswer.answer;
    await choose("heldy.zip");
    expect(screen.getByText("Checking the package…")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(true);
    heldAnswer.release();
    await pass(300);
    expect(text()).toContain("heldy@1.0.0");
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(false);
  });

  it("shows accepted warnings as plain text, with the names of missing secrets", async () => {
    await openDeploy();
    api[INSPECT] = accepted("warned", [
      { code: "RUNS_RELEASE", message: "the package declares a release command" },
      { code: "MISSING_SECRETS", message: "secrets not in the vault", names: ["API_TOKEN"] },
    ]);
    await choose("warned.zip");
    expect(screen.getByText("The package declares a release command.")).toBeTruthy();
    expect(screen.getByText("Declared secrets are missing from the vault.: API_TOKEN")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(false);
  });

  it("shows the server refusal and keeps Deploy disabled", async () => {
    await openDeploy();
    api[INSPECT] = json({ message: "package is missing the file declared in entrypoint" }, 400);
    await choose("broken.zip");
    expect(text()).toContain("package is missing the file declared in entrypoint");
    expect(text()).toContain("broken.zip");
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(true);
  });

  it("names the file of a refusal that the console makes by itself", async () => {
    await openDeploy();
    const big = new File(["x"], "big.zip", { type: "application/zip" });
    Object.defineProperty(big, "size", { value: 64 * 1024 * 1024 + 1 });
    const input = document.querySelector('input[type="file"]') as HTMLInputElement;
    fireEvent.change(input, { target: { files: [big] } });
    await pass(100);
    expect(text()).toContain("big.zip");
    const zone = screen.getByRole("button", { name: /Drop a zip package/ });
    fireEvent.drop(zone, { dataTransfer: { files: [new File(["x"], "notes.txt")] } });
    await pass(100);
    expect(text()).toContain("notes.txt");
    expect(text()).not.toContain("big.zip");
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(true);
  });

  it("ignores a stale answer when the file changes", async () => {
    await openDeploy();
    let calls = 0;
    const signals: AbortSignal[] = [];
    const first = held(accepted("firsty"));
    api[INSPECT] = (init) => {
      calls += 1;
      if (init?.signal) signals.push(init.signal);
      return calls === 1 ? first.answer() : Promise.resolve(accepted("secondy")());
    };
    await choose("firsty.zip");
    await choose("secondy.zip");
    expect(signals[0]?.aborted).toBe(true);
    expect(text()).toContain("secondy@1.0.0");
    first.release();
    await pass(300);
    expect(text()).toContain("secondy@1.0.0");
    expect(text()).not.toContain("firsty@1.0.0");
  });

  it("stops the check when the person leaves the page", async () => {
    await openDeploy();
    const answer = held(accepted("lefty"));
    let signal: AbortSignal | null | undefined;
    api[INSPECT] = (init) => {
      signal = init?.signal;
      return answer.answer();
    };
    await choose("lefty.zip");
    expect(signal?.aborted).toBe(false);
    await open("/cpanel/logs");
    expect(signal?.aborted).toBe(true);
    answer.release();
    await pass(300);
  });

  it("does not deploy the accepted package while another file is read", async () => {
    await openDeploy();
    api[INSPECT] = accepted("firsty");
    await choose("firsty.zip");
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(false);
    const slow = new File(["x"], "slow.zip", { type: "application/zip" });
    let read!: () => void;
    slow.arrayBuffer = () => new Promise((done) => (read = () => done(new ArrayBuffer(1))));
    const input = document.querySelector('input[type="file"]') as HTMLInputElement;
    fireEvent.change(input, { target: { files: [slow] } });
    await pass(100);
    expect(text()).not.toContain("firsty@1.0.0");
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(true);
    api[INSPECT] = accepted("slow");
    read();
    await pass(300);
    expect(text()).toContain("slow@1.0.0");
    expect(screen.getByRole("button", { name: "Deploy" }).hasAttribute("disabled")).toBe(false);
  });
});
