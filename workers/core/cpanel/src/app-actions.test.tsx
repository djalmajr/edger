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
  address: { path: `/shop@${version}` }, kind: "fetch", name: "shop", origin: "user", source: "user", status, version,
});
const blog = {
  address: { path: "/blog@2.0.0" }, kind: "fetch", name: "blog", origin: "user", source: "user",
  status: "disabled", version: "2.0.0",
};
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
  "GET /api/admin/deployments": json({ live: [] }),
  "GET /api/admin/observability/access": json({ apps: [] }),
  "GET /api/admin/workers": json({
    workers: [worker("1.0.0"), worker("1.1.0"), worker("1.2.0", "disabled"), blog],
  }),
  "GET /api/admin/workers/shop/deployments": json({
    defaultVersion: "1.1.0",
    deployments: [],
    name: "shop",
    next: null,
    unrecorded: ["1.0.0", "1.2.0"],
  }),
  "GET /api/admin/workers/shop/files": json({
    entries: [{ kind: "file", name: "a.txt", size: 1 }, { kind: "file", name: "b.txt", size: 1 }],
  }),
};
let api = { ...good };
const asked: string[] = [];
const searches: string[] = [];
globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
  const { pathname, search } = new URL(String(input));
  const call = `${init?.method ?? "GET"} ${pathname}`;
  asked.push(call);
  searches.push(search);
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
const APP_PAGE = "/cpanel/workers/shop/deployments";
/** The area of one version on the page of the app: its menu and, for an
 * installed version that does not answer, the way back to it. */
const line = async (version: string) => {
  // The clock is simulated: waitFor would never run its first poll, so the
  // screen is let to settle and the card is looked for directly.
  await pass(500);
  return screen.getByTestId(`deployment-line-${version}`);
};
const versionAction = (version: string, action: string) => async () => {
  await open(APP_PAGE);
  const area = await line(version);
  await click(within(area).getByRole("button", { name: "Worker actions" }));
  await click(screen.getByRole("menuitem", { name: action }));
};
/** Takes the app back to one version: the button of its line, then the
 * dialog that says what leaves the air. */
const goBackTo = (opened: boolean) => async () => {
  if (opened || !dialog()) {
    await pass(500);
    const area = screen.getByTestId("deployment-line-1.0.0");
    await click(within(area).getByRole("button", { name: "Go back to this one" }));
  }
  await click(inDialog("Go back"));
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
  ["the deletion of a version", APP_PAGE, versionAction("1.0.0", "Delete version"), versionAction("1.1.0", "Delete version"),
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
    ["a new default version", APP_PAGE, "POST /api/admin/workers/shop/promote", goBackTo(false), "store unavailable"],
    ["a version turned off", APP_PAGE, "POST /api/admin/workers/shop/disable", versionAction("1.0.0", "Disable version"), "store unavailable"],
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

  it("shows the health of the answering version, and an app that answers by no version", async () => {
    await open("/cpanel/workers");
    const cells = (name: string) => {
      const row = screen
        .getByRole("link", { name: `Deployments for ${name}` })
        .closest("tr")!;
      return [...row.querySelectorAll("td")].map((cell) => cell.textContent);
    };
    // Application, Status, Live, Visits in 24h: the health is of the
    // version answering the visits, and an app with only a disabled
    // version says "Off" and has no version to show.
    // The name is the row header, the cells are Status, Live, Visits.
    expect(cells("shop")[0]).toBe("unobserved");
    expect(cells("shop")[1]).toBe("1.1.0");
    expect(cells("blog")[0]).toBe("Off");
    expect(cells("blog")[1]).toBe("—");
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

  const INSTALL = "POST /api/admin/workers/install";
  const installed = (extra: Record<string, unknown> = {}) =>
    json({
      activation: "active", address: { path: "/shop" }, defaultVersion: "1.0.0",
      health: "not_configured", kind: "fetch",
      name: "shop", origin: "user", prewarm: "not_configured", release: "not_configured",
      retired: [], revision: "1", source: "/x", staged: false, url: "/shop", version: "1.0.0",
      visibility: "public", ...extra,
    });
  const deployShop = async (answer: Answer) => {
    await openDeploy();
    api[INSPECT] = accepted("shop");
    await choose("shop.zip");
    api[INSTALL] = answer;
    await click(inDialog("Deploy"));
  };
  const answerOf = (label: string) =>
    within(dialog()!).getByText(label).nextElementSibling?.textContent;

  it("shows what the server did, and never a step that did not run as done", async () => {
    await deployShop(installed());
    expect(within(dialog()!).getByRole("heading", { name: "App deployed" })).toBeTruthy();
    expect(answerOf("Release command")).toBe("Not configured");
    expect(answerOf("Health check")).toBe("Not configured");
    expect(answerOf("Processes started before a visit")).toBe("Not configured");
    expect(answerOf("Activation")).toBe("Active");
    expect(dialog()!.querySelectorAll("dd svg")).toHaveLength(1);
    expect(answerOf("Address")).toMatch(/\/shop$/);
    expect(dialog()!.textContent).not.toContain("still");
    await click(inDialog("See deployments"));
    expect(dialog()).toBeNull();
    expect(location.pathname).toBe(APP_PAGE);
    expect(await line("1.0.0")).toBeTruthy();
  });

  it("says which version still answers, and which ones it disabled", async () => {
    await deployShop(installed({
      activation: "inactive", address: { path: "/shop@1.0.0" }, defaultVersion: "2.0.0",
      health: "passed", prewarm: "scheduled", release: "completed", retired: ["0.8.0", "0.9.0"],
    }));
    expect(answerOf("Release command")).toBe("Completed");
    expect(answerOf("Health check")).toBe("Passed");
    expect(answerOf("Activation")).toBe("Inactive");
    expect(answerOf("Default version")).toBe("2.0.0");
    expect(answerOf("Address")).toMatch(/\/shop@1\.0\.0$/);
    expect(text()).toContain("The default version is still 2.0.0.");
    expect(text()).toContain("Older versions disabled: 0.8.0, 0.9.0.");
    await click(inDialog("View logs"));
    expect(dialog()).toBeNull();
    expect(location.pathname).toBe("/cpanel/workers/shop/1.0.0/logs");
  });

  it("shows the own host of the app, or that no address leads to the version", async () => {
    await deployShop(installed({ address: { host: "shop.example.com" } }));
    expect(answerOf("Address")).toBe(`${location.protocol}//shop.example.com${location.port && `:${location.port}`}/`);
    await click(inDialog("See deployments"));
    await deployShop(installed({ address: null, staged: true }));
    expect(answerOf("Address")).toBe("—");
  });

  it("shows an answer that it does not know as it came, and a retention that failed", async () => {
    await deployShop(installed({ health: "skipped", retireError: "DEPLOY_IN_PROGRESS", staged: true }));
    expect(answerOf("Health check")).toBe("skipped");
    expect(text()).toContain("The older versions were not disabled (DEPLOY_IN_PROGRESS).");
    expect(text()).toContain("This version is staged");
  });

  it("keeps the checked package when the server refuses it, and can try again", async () => {
    await deployShop(json({ code: "COLLISION", message: "the version is already installed" }, 409));
    expect(alerts()).toEqual(["the version is already installed"]);
    expect(dialog()!.textContent).toContain("shop@1.0.0");
    api[INSTALL] = installed();
    await click(inDialog("Deploy"));
    expect(text()).toContain("App deployed");
  });

  it("forgets what the last change of default said after a deploy", async () => {
    await open(APP_PAGE);
    api["POST /api/admin/workers/shop/promote"] = json({ defaultVersion: "1.0.0", name: "shop", retired: [], version: "1.0.0" });
    await goBackTo(false)();
    expect(text()).toContain("shop@1.0.0 is the default version now.");
    await deployShop(installed({ defaultVersion: "2.0.0" }));
    await click(inDialog("See deployments"));
    expect(text()).not.toContain("is the default version now");
  });
});

describe("what the screens say before and after a choice", () => {
  const PROMOTE = "POST /api/admin/workers/shop/promote";

  it("names the versions that the new default disabled, until the next action", async () => {
    await open(APP_PAGE);
    api[PROMOTE] = json({ defaultVersion: "1.0.0", name: "shop", retired: ["0.9.0"], version: "1.0.0" });
    await goBackTo(false)();
    expect(text()).toContain("shop@1.0.0 is the default version now.");
    expect(text()).toContain("Older versions disabled: 0.9.0.");
    api[PROMOTE] = broken;
    // The dialog of the way back stays open to say the failure itself.
    await goBackTo(false)();
    expect(text()).not.toContain("is the default version now");
    expect(alerts()).toEqual(["store unavailable"]);
    await click(inDialog("Cancel"));
  });

  it("shows no limit of processes while no app is in memory", async () => {
    const processes = async (workers: object[]) => {
      api["GET /metrics/stats"] = json({ pool: {}, workers });
      await open("/cpanel/workers");
      await open("/cpanel/");
      await pass(5000);
      return screen.getByText("Max processes").parentElement!.textContent;
    };
    const app = { idle: 1, maxProcesses: 4, name: "shop", totalProcesses: 1, version: "1.0.0" };
    expect(await processes([app])).toBe("Max processes4");
    expect(await processes([])).toBe("Max processesNo data");
  });

  it("says why a disabled version has no address to open", async () => {
    await open(APP_PAGE);
    let area1 = await line("1.1.0");
    const openItem = async (version: string) => {
      const area = version === "1.1.0" ? area1 : await line(version);
      await click(within(area).getByRole("button", { name: "Worker actions" }));
      await pass(100);
      return screen.getByRole("menuitem", { name: "Open this version" });
    };
    expect((await openItem("1.1.0")).getAttribute("aria-disabled")).not.toBe("true");
    await click(within(area1).getByRole("button", { name: "Worker actions" })); // closes the menu
    const off = await openItem("1.2.0");
    expect(off.getAttribute("aria-disabled")).toBe("true");
    expect(document.getElementById(off.getAttribute("aria-describedby")!)?.textContent).toBe(
      "A disabled version does not answer.",
    );
    const opened = vi.spyOn(window, "open").mockReturnValue(null);
    await click(off);
    expect(opened).not.toHaveBeenCalled();
    opened.mockRestore();
  });

  it("says the version, and that a file is the manifest, before the deletion", async () => {
    api["GET /api/admin/workers/shop/files"] = json({
      entries: [{ kind: "file", name: "a.txt", size: 1 }, { kind: "file", name: "manifest.yaml", size: 1 }],
    });
    await open("/cpanel/workers/shop/1.0.0/files");
    await inRow("a.txt", "Delete a.txt")();
    expect(dialog()!.textContent).toContain("The change is in version 1.0.0 of shop.");
    expect(dialog()!.textContent).not.toContain("manifest");
    await click(inDialog("Cancel"));
    await inRow("manifest.yaml", "Delete manifest.yaml")();
    expect(dialog()!.textContent).toContain("The selection has the manifest");
  });

  it("opens the event that was clicked in Overview, with its method and path", async () => {
    const event = (id: number, path: string) => ({
      atMs: 1_798_286_400_000, id, kind: "dispatch", level: "info", method: "POST", path,
      version: "1.0.0", worker: "shop",
    });
    api["GET /api/admin/observability/events"] = json({ events: [event(1, "/first"), event(2, "/second")] });
    await open("/cpanel/");
    await pass(5000);
    await click(screen.getAllByRole("button", { name: /^dispatch/ })[1]);
    expect(location.pathname).toBe("/cpanel/observability/logs");
    const detail = (label: string) =>
      within(dialog()!).getByText(label).nextElementSibling?.textContent;
    expect(detail("Method")).toBe("POST");
    expect(detail("Path")).toBe("/second");
    // The details are of that click: the screen opened again has none.
    await open("/cpanel/observability");
    await open("/cpanel/observability/logs");
    expect(dialog()).toBeNull();
    // The date is in the list also for an event of today.
    expect(screen.getAllByRole("row")[1].textContent).toMatch(/12\/26\/2026/);
  });

  it("offers no Refresh where there is nothing to read again", async () => {
    await open("/cpanel/");
    expect(screen.queryByRole("button", { name: "Refresh" })).not.toBeNull();
    await open("/cpanel/nowhere");
    expect(screen.queryByRole("button", { name: "Refresh" })).toBeNull();
  });

  it("reads the saved console of a version, page by page and by a search", async () => {
    const LOGS = "/cpanel/workers/shop/1.0.0/logs";
    await open(LOGS);
    // The server does not keep the output: there is nothing to choose.
    expect(screen.queryByRole("tab", { name: "Saved console" })).toBeNull();
    await signOut();
    api = {
      ...good,
      "GET /api/admin/session": json({
        principal: { isRoot: true, name: "root", role: "admin" }, savedOutputEnabled: true,
      }),
    };
    const page = (message: string, nextCursor: string | null, droppedCount?: number) => json({
      enabled: true, keepDays: 7, maxBytes: 20 * 1024 * 1024, nextCursor,
      lines: [{ atMs: 1_798_286_400_000, droppedCount, level: "error", message, version: "1.0.0" }],
    });
    const OUTPUT = "GET /api/admin/observability/output";
    api[OUTPUT] = page("payment refused", "5.0.ab", 3);
    await signIn();
    await open(LOGS);
    await click(screen.getByRole("tab", { name: "Saved console" }));
    await pass(500);
    const list = () => screen.getByRole("list", { name: "Saved console" }).textContent;
    expect(list()).toContain("payment refused");
    expect(list()).toContain("3 lines before this one were lost");
    expect(text()).toContain("for up to 7 days and 20 MB");
    api[OUTPUT] = page("an older one", null);
    await click(button("Show older lines"));
    await pass(200);
    expect(searches.at(-1)).toContain("before=5.0.ab");
    expect(list()).toMatch(/payment refused.*an older one/);
    expect(screen.queryByRole("button", { name: "Show older lines" })).toBeNull();
    // One read for what was typed, and not one for each letter.
    const reads = () => asked.filter((call) => call === OUTPUT).length;
    const before = reads();
    const field = screen.getByLabelText("Search the saved console");
    for (const value of ["r", "re", "refused"]) fireEvent.change(field, { target: { value } });
    api[OUTPUT] = json({ enabled: true, lines: [], nextCursor: null });
    await pass(700);
    expect(reads()).toBe(before + 1);
    expect(searches.at(-1)).toContain("search=refused");
    expect(text()).toContain("No saved line matches the filters.");
  });
});
