import { ensureConsoleUsersDom } from "./console-users.dom";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import * as React from "react";
import type { AdminUser, Principal } from "../lib/api";

const { cleanup, fireEvent, render, screen, waitFor, within } = await import(
  "@testing-library/react"
);
const { default: userEvent } = await import("@testing-library/user-event");
const { QueryClient, QueryClientProvider } = await import("@tanstack/react-query");
const { ThemeProvider } = await import("@edger/ui/lib/theme");
const { I18nProvider } = await import("../lib/i18n");
const { PERMISSION_CATALOG, SESSION_KEY } = await import("../lib/api");
const { permissionLabel } = await import("../lib/permissions");
const { ChangePasswordDialog, ConsoleUsers } = await import("./console-users");
const { PasswordChangeScreen } = await import("./password-change");

const originalFetch = globalThis.fetch;
const fetchMock = vi.fn();

const rootPrincipal: Principal = {
  isRoot: true,
  name: "root",
  role: "root",
};
const operatorPrincipal: Principal = {
  isRoot: false,
  name: "analyst",
  role: "operator",
  permissions: ["workers:read"],
};
// A console admin: a `ses-` session whose user row is admin (the wire
// shape the server's principal envelope carries).
const adminPrincipal: Principal = {
  isRoot: false,
  keyPrefix: "ses",
  name: "boss",
  role: "admin",
  permissions: ["*"],
  namespaces: ["*"],
  workers: ["*"],
};
// The same role string on an `egk_` API key is NOT a console admin.
const egkAdminPrincipal: Principal = {
  isRoot: false,
  keyPrefix: "egk_",
  name: "svc",
  role: "admin",
  permissions: ["*"],
};

function makeUser(overrides: Partial<AdminUser> = {}): AdminUser {
  return {
    createdAt: 1700000000,
    disabled: false,
    id: 2,
    isRoot: false,
    manageable: true,
    mustChangePassword: false,
    namespaces: ["*"],
    permissions: ["workers:read", "files:read"],
    role: "operator",
    username: "analyst-01",
    workers: ["*"],
    ...overrides,
  };
}

const listBody = {
  users: [
    makeUser({ id: 1, isRoot: true, manageable: false, permissions: ["*"], role: "admin", username: "root" }),
    makeUser(),
  ],
};

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    headers: { "content-type": "application/json" },
    status,
  });
}

// Persistent fetch stubs must build a FRESH Response per call: reusing one
// Response object makes the second consumer throw "body already used".
function stubJson(fetchMock: ReturnType<typeof vi.fn>, body: unknown, status = 200) {
  fetchMock.mockImplementation(async () => jsonResponse(body, status));
}

// EDG-227: an unmanageable row carries the same action names, disabled.
// The enabled one is the control the test acts on; expecting exactly one
// keeps the oracle on the manageable row.
function action(name: string) {
  const enabled = screen
    .getAllByRole("button", { name })
    .filter((button) => button.getAttribute("aria-disabled") !== "true");
  expect(enabled).toHaveLength(1);
  return enabled[0];
}

let client: InstanceType<typeof QueryClient>;

/** What the page still has of the answers, after the dialogs closed. */
function kept() {
  return JSON.stringify(
    client
      .getMutationCache()
      .getAll()
      .map((mutation) => mutation.state),
  );
}

function renderUsers(principal: Principal = rootPrincipal) {
  localStorage.setItem("edger.cpanel.locale", "en-US");
  client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <I18nProvider>
        <ConsoleUsers apiKey="ses-root-abc" principal={principal} />
      </I18nProvider>
    </QueryClientProvider>,
  );
}

// The permissions column is hidden by default. Tests that read its data
// restore the stored preference that shows it — the same persisted path the
// column menu writes — instead of weakening the assertions.
function showPermissionsColumn() {
  localStorage.setItem(
    "edger.cpanel.columns.users",
    JSON.stringify({ permissions: true }),
  );
}

function renderChangePassword(
  onNewSession: (token: string) => void,
  onRequireLogin: () => void,
) {
  localStorage.setItem("edger.cpanel.locale", "en-US");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  // A tiny harness owns the open state exactly like the account menu does,
  // so a successful change actually closes the dialog.
  function Harness() {
    const [open, setOpen] = React.useState(true);
    return (
      <ChangePasswordDialog
        apiKey="ses-current"
        onNewSession={onNewSession}
        onOpenChange={setOpen}
        onRequireLogin={onRequireLogin}
        open={open}
      />
    );
  }
  return render(
    <QueryClientProvider client={client}>
      <I18nProvider>
        <Harness />
      </I18nProvider>
    </QueryClientProvider>,
  );
}

describe("ConsoleUsers", () => {
  beforeAll(() => {
    // bun evaluates all test files' modules before any test runs; a sibling
    // file's afterAll may have dropped the shared DOM globals in between.
    ensureConsoleUsersDom();
  });
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("shows only the notice to a non-root principal and does not fetch", () => {
    globalThis.fetch = fetchMock;
    renderUsers(operatorPrincipal);
    expect(
      screen.getByText("Only the root user can manage users."),
    ).toBeTruthy();
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByRole("button", { name: "New user" })).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("lists users with status, permissions and scopes under the root session", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    showPermissionsColumn();
    renderUsers();
    await screen.findByText("analyst-01");
    // The root row is visible and immutable: badge, and the four actions
    // disabled with the root reason (EDG-227), never an empty cell.
    expect(screen.getAllByText("root").length).toBeGreaterThanOrEqual(2);
    // Both users are enabled: one Active badge each.
    expect(screen.getAllByText("Active").length).toBe(2);
    expect(screen.getByText("View applications")).toBeTruthy();
    expect(screen.getByText("View application files")).toBeTruthy();
    // One row per non-root user, with the four actions.
    expect(action("Edit")).toBeTruthy();
    expect(action("Disable")).toBeTruthy();
    expect(action("Reset password")).toBeTruthy();
    expect(action("Delete")).toBeTruthy();
    const [url, init] = fetchMock.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(String(url)).toContain("/api/admin/users");
    // No explicit method: the fetch defaults to GET.
    expect(init.method ?? "GET").toBe("GET");
    expect(new Headers(init.headers).get("x-api-key")).toBe("ses-root-abc");
  });

  it("surfaces a failed list read with a retry that recovers", async () => {
    globalThis.fetch = fetchMock;
    fetchMock.mockRejectedValueOnce(new TypeError("fetch failed"));
    renderUsers();
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("fetch failed");
    const user = userEvent.setup();
    stubJson(fetchMock, listBody);
    await user.click(screen.getByRole("button", { name: "Try again" }));
    await screen.findByText("analyst-01");
  });

  it("renders the empty list with the create invitation", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, { users: [] });
    renderUsers();
    expect(
      await screen.findByText(
        "No additional users yet. Create the first one to delegate console access.",
      ),
    ).toBeTruthy();
    expect(screen.getByRole("button", { name: "New user" })).toBeTruthy();
  });

  it("creates a user without a password and reveals the generated one once", async () => {
    globalThis.fetch = fetchMock;
    const createdUser = makeUser({
      id: 3,
      permissions: ["workers:read", "keys:manage"],
      username: "analyst-02",
    });
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse(
          { user: createdUser, temporaryPassword: "tmp!newPass1-A" },
          201,
        ),
      );
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    // EDG-221: the form has no password field; the copy says EdgeR
    // generates the temporary password.
    expect(within(dialog).queryByLabelText("Password")).toBeNull();
    expect(
      within(dialog).getByText(
        "EdgeR generates a temporary password. At the first access, the person chooses another.",
      ),
    ).toBeTruthy();
    await user.type(within(dialog).getByLabelText("Username"), "analyst-02");
    await user.click(within(dialog).getByRole("checkbox", { name: "Manage keys" }));
    await user.click(within(dialog).getByRole("button", { name: "New user" }));
    await waitFor(() =>
      expect(fetchMock.mock.calls.some(([, init]) => init?.method === "POST")).toBe(
        true,
      ),
    );
    const create = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "POST",
    ) as unknown as [string, RequestInit];
    expect(String(create[0])).toContain("/api/admin/users");
    expect(new Headers(create[1].headers).get("x-api-key")).toBe("ses-root-abc");
    expect(JSON.parse(String(create[1].body))).toEqual({
      namespaces: ["*"],
      permissions: ["workers:read", "keys:manage"],
      role: "operator",
      username: "analyst-02",
      workers: ["*"],
    });
    // The reveal dialog opens with the value named to the person; closing it
    // with Done drops the value from the document for good, and the list
    // refetches for the new user.
    const reveal = await screen.findByRole("dialog");
    expect(within(reveal).getByText("Temporary password of analyst-02")).toBeTruthy();
    expect(within(reveal).getByText("tmp!newPass1-A")).toBeTruthy();
    await user.click(within(reveal).getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(document.body.textContent).not.toContain("tmp!newPass1-A");
    await waitFor(() => expect(kept()).not.toContain("tmp!newPass1-A"));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.filter(
          ([url]) => String(url).endsWith("/api/admin/users"),
        ).length,
      ).toBeGreaterThanOrEqual(2),
    );
  });

  it("keeps the create form with its values when the server rejects", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse({ code: "USERNAME_TAKEN", message: "username already exists" }, 409),
      );
    renderUsers();    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(within(dialog).getByLabelText("Username"), "analyst-01");
    await user.click(within(dialog).getByRole("button", { name: "New user" }));
    // The error is visible and the form keeps its value.
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("username already exists");
    expect(
      (within(screen.getByRole("dialog")).getByLabelText("Username") as HTMLInputElement).value,
    ).toBe("analyst-01");
    // The refusal spoke of what was sent: another name takes it away.
    await user.type(within(dialog).getByLabelText("Username"), "2");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("refuses an invalid username before any request", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(within(dialog).getByLabelText("Username"), "A");
    expect(
      within(dialog).getByText(
        /Invalid name: use lowercase letters, digits, dot, underscore and hyphen/,
      ),
    ).toBeTruthy();
    // The submit stays available so an attempt can say what is missing;
    // the attempt sends nothing and focuses the first problem.
    await user.click(within(dialog).getByRole("button", { name: "New user" }));
    expect(document.activeElement).toBe(
      within(dialog).getByLabelText("Username"),
    );
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").length,
    ).toBe(0);
    // A valid name clears the field error without touching the network.
    const usernameInput = within(dialog).getByLabelText("Username");
    await user.clear(usernameInput);
    await user.type(usernameInput, "analyst-02");
    expect(
      within(dialog).queryByText(
        /Invalid name: use lowercase letters, digits, dot, underscore and hyphen/,
      ),
    ).toBeNull();
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").length,
    ).toBe(0);
  });

  it("shows what is missing beside the empty username and focuses it", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "New user" }));
    const username = within(dialog).getByLabelText("Username") as HTMLInputElement;
    expect(username.getAttribute("aria-invalid")).toBe("true");
    expect(username.getAttribute("aria-describedby")).toBe("user-username-error");
    expect(document.activeElement).toBe(username);
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").length,
    ).toBe(0);
    // Enter in the field submits too: the remaining fields all have valid
    // defaults, so the create goes out.
    await user.type(username, "analyst-02");
    await user.keyboard("{Enter}");
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(([, init]) => init?.method === "POST"),
      ).toBe(true),
    );
  });

  it("confirms a reset by name, canceling sends nothing", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Reset password"));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText("Reset the password of analyst-01?")).toBeTruthy();
    expect(
      within(dialog).getByText(
        "EdgeR generates a new password, and it revokes the open sessions.",
      ),
    ).toBeTruthy();
    expect(
      within(dialog).getByRole("button", { name: "Generate password" }),
    ).toBeTruthy();
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(
      fetchMock.mock.calls.filter(([, init]) => (init?.method ?? "GET") !== "GET")
        .length,
    ).toBe(0);
  });

  it("returns focus to the row button when Edit user closes", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    const edit = action("Edit");
    await user.click(edit);
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    // Closing re-mounts the row, so focus lands on the new Edit button.
    await waitFor(() =>
      expect(document.activeElement?.getAttribute("aria-label")).toBe("Edit"),
    );
    // The shared table keeps the row DOM between renders, so focus lands
    // back on the same button node (the old grid re-mounted the row and the
    // focus went to its replacement).
    expect(document.activeElement).toBe(edit);
  });

  it("announces a reset password as done above the list", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      // The answer without `temporaryPassword` (an explicit-password reset,
      // still answered by older servers) reveals no dialog.
      .mockResolvedValueOnce(jsonResponse({ user: makeUser() }));
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Reset password"));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Generate password" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    // The shared table keeps its own row-count status region, so the notice
    // is pinned by its text and role instead of by the only status region.
    const notice = await screen.findByText("Password reset.");
    expect(notice.getAttribute("role")).toBe("status");
    // It speaks of that change only: another dialog takes it away.
    await user.click(action("Reset password"));
    await screen.findByRole("dialog");
    expect(screen.queryByText("Password reset.")).toBeNull();
  });

  it.each(["New user", "Disable", "Delete", "Enable"])(
    "takes the notice of a reset password away with %s",
    async (name) => {
      globalThis.fetch = fetchMock;
      fetchMock
        .mockResolvedValueOnce(
          jsonResponse({ users: [makeUser({ disabled: name === "Enable" })] }),
        )
        .mockResolvedValueOnce(jsonResponse({ user: makeUser() }));
      stubJson(fetchMock, { users: [makeUser({ disabled: name === "Enable" })] });
      renderUsers();
      const user = userEvent.setup();
      await screen.findByText("analyst-01");
      await user.click(action("Reset password"));
      const dialog = await screen.findByRole("dialog");
      await user.click(within(dialog).getByRole("button", { name: "Generate password" }));
      await screen.findByText("Password reset.");
      await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
      await user.click(screen.getByRole("button", { name }));
      await waitFor(() => expect(screen.queryByText("Password reset.")).toBeNull());
    },
  );

  it("sends the generated reset once, even when confirmed twice", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Reset password"));
    const dialog = await screen.findByRole("dialog");
    fetchMock.mockImplementation(() => new Promise(() => {}));
    const generate = within(dialog).getByRole("button", {
      name: "Generate password",
    });
    await user.click(generate);
    await within(dialog).findByRole("button", { name: /Resetting/ });
    // A second click does not let go of another request in flight.
    await user.click(generate);
    await user.click(generate);
    expect(within(dialog).getByRole("button", { name: /Resetting/ })).toBeTruthy();
    expect(
      fetchMock.mock.calls.filter(([, init]) => (init?.method ?? "GET") !== "GET").length,
    ).toBe(1);
  });

  it("confirms before disabling and re-enables without confirmation", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(jsonResponse({ user: makeUser({ disabled: true }) }));
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Disable"));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain(
      "The user's active sessions are revoked and they cannot sign in until re-enabled.",
    );
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "PATCH").length,
    ).toBe(0);
    // Confirm path: the PATCH body only carries the disabled flag.
    await user.click(action("Disable"));
    const again = await screen.findByRole("dialog");
    await user.click(within(again).getByRole("button", { name: "Confirm" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(([, init]) => init?.method === "PATCH"),
      ).toBe(true),
    );
    const patch = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "PATCH",
    ) as unknown as [string, RequestInit];
    expect(String(patch[0])).toContain("/api/admin/users/2");
    expect(JSON.parse(String(patch[1].body))).toEqual({ disabled: true });
  });

  it("re-enables a disabled user directly with a PATCH", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(
        jsonResponse({ users: [makeUser({ disabled: true })] }),
      )
      .mockResolvedValueOnce(jsonResponse({ user: makeUser() }));
    stubJson(fetchMock, listBody);
    renderUsers();
    const te = userEvent.setup();
    await screen.findByText("analyst-01");
    expect(screen.getByText("Disabled")).toBeTruthy();
    await te.click(action("Enable"));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(([, init]) => init?.method === "PATCH"),
      ).toBe(true),
    );
    const patch = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "PATCH",
    ) as unknown as [string, RequestInit];
    expect(JSON.parse(String(patch[1].body))).toEqual({ disabled: false });
  });

  it("surfaces a revoked session on a mutation and keeps the confirmation", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse(
          { code: "UNAUTHORIZED", message: "missing or invalid API key" },
          401,
        ),
      );
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Delete"));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("This cannot be undone.");
    await user.click(within(dialog).getByRole("button", { name: "Confirm" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("missing or invalid API key");
    // The delete was attempted once, failed with 401, and the confirmation
    // stays open with the error — no silent drop, no retry storm.
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "DELETE").length,
    ).toBe(1);
  });

  it("deletes only after confirmation", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Delete"));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "DELETE").length,
    ).toBe(0);
    await user.click(action("Delete"));
    const again = await screen.findByRole("dialog");
    await user.click(within(again).getByRole("button", { name: "Confirm" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(([, init]) => init?.method === "DELETE"),
      ).toBe(true),
    );
    const del = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "DELETE",
    ) as unknown as [string, RequestInit];
    expect(String(del[0])).toContain("/api/admin/users/2");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("resets after confirmation and reveals the generated password once", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse({
          user: makeUser(),
          temporaryPassword: "tmp!resetPw1-B",
        }),
      );
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Reset password"));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain(
      "EdgeR generates a new password, and it revokes the open sessions.",
    );
    await user.click(within(dialog).getByRole("button", { name: "Generate password" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([url, init]) =>
            String(url).includes("/reset-password") && init?.method === "POST",
        ),
      ).toBe(true),
    );
    const reset = fetchMock.mock.calls.find(([url]) =>
      String(url).includes("/reset-password"),
    ) as unknown as [string, RequestInit];
    expect(String(reset[0])).toContain("/api/admin/users/2/reset-password");
    // The body says nothing about the password: the server generates it.
    expect(JSON.parse(String(reset[1].body))).toEqual({});
    const reveal = await screen.findByRole("dialog");
    expect(within(reveal).getByText("Temporary password of analyst-01")).toBeTruthy();
    expect(within(reveal).getByText("tmp!resetPw1-B")).toBeTruthy();
    await user.click(within(reveal).getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    // The value leaves with the dialog.
    expect(document.body.textContent).not.toContain("tmp!resetPw1-B");
    await waitFor(() => expect(kept()).not.toContain("tmp!resetPw1-B"));
  });

  it("reveals the copy failure and copies without leaving the value behind", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse({
          user: makeUser(),
          temporaryPassword: "tmp!copyPw1-C",
        }),
      );
    stubJson(fetchMock, listBody);
    let copiedWith: string | null = null;
    renderUsers();
    const user = userEvent.setup();
    // user-event installs its own clipboard on setup: replace it after, so
    // the dialog's copy call reaches a browser that refuses.
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: (text: string) => {
          copiedWith = text;
          return Promise.reject(new Error("clipboard blocked"));
        },
      },
    });
    await screen.findByText("analyst-01");
    await user.click(action("Reset password"));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Generate password" }));
    const reveal = await screen.findByRole("dialog");
    await user.click(within(reveal).getByRole("button", { name: "Copy" }));
    // The browser refused: the dialog says so verbatim and keeps the value
    // selectable, so the person can copy by hand.
    const alert = await within(reveal).findByRole("alert");
    expect(alert.textContent).toBe(
      "The browser did not copy the password. Select the text and copy it.",
    );
    expect(copiedWith).toBe("tmp!copyPw1-C");
    expect(within(reveal).getByText("tmp!copyPw1-C")).toBeTruthy();
    await user.click(within(reveal).getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(document.body.textContent).not.toContain("tmp!copyPw1-C");
  });

  it("keeps the reset confirmation when the server rejects", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse(
          { code: "USER_IMMUTABLE", message: "the root account is immutable" },
          403,
        ),
      );
    renderUsers();    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Reset password"));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Generate password" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("the root account is immutable");
    // The confirmation stays open with the error: nothing was generated.
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").length,
    ).toBe(1);
  });

  it("forgets the refusal of an edit when the form changes", async () => {
    globalThis.fetch = fetchMock;
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) =>
      init?.method === "PATCH"
        ? jsonResponse({ code: "VALIDATION_ERROR", message: "unknown worker" }, 400)
        : jsonResponse(listBody),
    );
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Edit"));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Save" }));
    expect((await screen.findByRole("alert")).textContent).toBe("unknown worker");
    await user.click(within(dialog).getByRole("checkbox", { name: "Enable and disable" }));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("edits the grants and sends only the editable fields", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse({ user: makeUser({ permissions: ["workers:read"] }) }),
      );
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Edit"));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).queryByLabelText("Password")).toBeNull();
    await user.click(within(dialog).getByRole("checkbox", { name: "View files" }));
    await user.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(([, init]) => init?.method === "PATCH"),
      ).toBe(true),
    );
    const patch = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "PATCH",
    ) as unknown as [string, RequestInit];
    expect(JSON.parse(String(patch[1].body))).toEqual({
      namespaces: ["*"],
      permissions: ["workers:read"],
      role: "operator",
      workers: ["*"],
    });
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("refuses an empty scope in a new user instead of giving access to everything", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    await user.type(within(dialog).getByLabelText("Username"), "analyst-02");
    const field = within(dialog).getByLabelText("Namespaces (CSV)");
    await user.clear(field);
    await user.click(within(dialog).getByRole("button", { name: "New user" }));
    expect(document.activeElement).toBe(field);
    expect(field.getAttribute("aria-invalid")).toBe("true");
    expect(
      document.getElementById(field.getAttribute("aria-describedby") ?? "")?.textContent,
    ).toBe("Enter at least one namespace. To give access to all of them, write *.");
    expect(fetchMock.mock.calls.some(([, init]) => init?.method === "POST")).toBe(false);
  });

  it("refuses in an edit an empty scope and an entry that matches no app", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Edit"));
    const dialog = await screen.findByRole("dialog");
    const save = within(dialog).getByRole<HTMLButtonElement>("button", { name: "Save" });
    const field = within(dialog).getByLabelText("Workers (CSV, suffix glob)");
    await user.clear(field);
    expect(within(dialog).getByRole("alert").textContent).toBe(
      "Enter at least one worker. To give access to all of them, write *.",
    );
    expect(save.disabled).toBe(true);
    await user.type(field, "shop@1.0.0");
    expect(within(dialog).getByRole("alert").textContent).toBe(
      "shop@1.0.0 matches no app name. Use the name, its start followed by *, or only * for all.",
    );
    expect(save.disabled).toBe(true);
    await user.clear(field);
    await user.type(field, "shop");
    expect(within(dialog).queryByRole("alert")).toBeNull();
    expect(save.disabled).toBe(false);
  });

  it("saves the other changes of a user stored with an entry that matches no app", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, { users: [makeUser({ workers: ["my shop"] })] });
    renderUsers();
    const user = userEvent.setup();
    await screen.findByText("analyst-01");
    await user.click(action("Edit"));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).queryByRole("alert")).toBeNull();
    await user.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(fetchMock.mock.calls.some(([, init]) => init?.method === "PATCH")).toBe(true),
    );
  });

  it("paginates more than 15 users and changes the page size", async () => {
    globalThis.fetch = fetchMock;
    const manyUsers = Array.from({ length: 20 }, (_, index) =>
      makeUser({
        id: 100 + index,
        username: `user-${String(index).padStart(2, "0")}`,
      }),
    );
    stubJson(fetchMock, { users: manyUsers });
    renderUsers();
    // The real page count only renders once the list has loaded.
    expect(await screen.findByText("Page 1 of 2")).toBeTruthy();
    const table = screen.getByRole("table");
    expect(table.querySelectorAll("tbody tr")).toHaveLength(15);
    expect(screen.queryByText("user-19")).toBeNull();

    // Shared pagination: 15 rows per page by default (options 15/30/60).
    // The bun fixture renders the page-size consumer as a native select, so
    // the real onValueChange callback is exercised end-to-end there; the DOM
    // test runners cannot operate the real base-ui combobox options
    // (happy-dom limit, recorded in the report), so vitest asserts the
    // rendered control and its selected value only.
    const pageSizeControl = screen.getByRole("combobox", {
      name: "Rows per page",
    });
    if (pageSizeControl instanceof HTMLSelectElement) {
      // bun fixture: the combobox consumer is a native select.
      expect(pageSizeControl.value).toBe("15");
    } else {
      // real combobox: the trigger shows the selected page size.
      expect(pageSizeControl.textContent).toContain("15");
    }

    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "Next page" }));
    expect(screen.getByText("Page 2 of 2")).toBeTruthy();
    expect(table.querySelectorAll("tbody tr")).toHaveLength(5);
    expect(screen.getByText("user-19")).toBeTruthy();

    // Changing the page size re-paginates the grid (default reset to page 1).
    if (pageSizeControl instanceof HTMLSelectElement) {
      await user.selectOptions(pageSizeControl, "30");
      // One page now: the page controls leave and the live region announces
      // the whole result (EDG-225).
      expect(await screen.findByText("20 results")).toBeTruthy();
      expect(screen.queryByText(/Rows per page/)).toBeNull();
      expect(table.querySelectorAll("tbody tr")).toHaveLength(20);
    }
  });

  it("searches username, namespaces and workers, resets to page one from a later page, and recovers the list on clear", async () => {
    globalThis.fetch = fetchMock;
    const users = [
      makeUser({ id: 1, isRoot: true, manageable: false, permissions: ["*"], role: "admin", username: "root" }),
      ...Array.from({ length: 30 }, (_, index) =>
        makeUser({ id: 2 + index, username: `user-${String(index).padStart(2, "0")}` }),
      ),
      // Its username does not contain the probe; only the namespace does.
      makeUser({ id: 99, namespaces: ["platform-x"], username: "zeta", workers: ["w-edge"] }),
    ];
    stubJson(fetchMock, { users });
    renderUsers();
    // 32 users -> 3 pages at the default size of 15.
    expect(await screen.findByText("Page 1 of 3")).toBeTruthy();
    const table = screen.getByRole("table");
    const search = screen.getByRole("textbox", { name: "Search users" });
    // The search box sits at the top of the content, before the grid.
    expect(search.compareDocumentPosition(table)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    );
    const user = userEvent.setup();

    // Paginate first: page two hides the page-one rows.
    await user.click(screen.getByRole("button", { name: "Next page" }));
    expect(screen.getByText("Page 2 of 3")).toBeTruthy();
    expect(screen.getByText("user-14")).toBeTruthy();
    expect(screen.queryByText("user-07")).toBeNull();

    // Searching from page two resets to page one and narrows to the match.
    // Set complete search values: each intermediate keystroke re-renders the
    // grid, but this test asserts filtering and pagination, not keyboard input.
    fireEvent.change(search, { target: { value: "user-07" } });
    // One match: no page controls, and the live region announces the count.
    expect(await screen.findByText("1 result")).toBeTruthy();
    expect(table.querySelectorAll("tbody tr")).toHaveLength(1);
    expect(screen.getByText("user-07")).toBeTruthy();

    // Extending the term to a no-match shows the specific search empty text...
    fireEvent.change(search, { target: { value: "user-07zzz" } });
    expect(
      screen.getByText("No users match the search.", { exact: false }),
    ).toBeTruthy();
    expect(screen.queryByText("user-07")).toBeNull();

    // ...and clearing recovers the full list back on page one, with the
    // original empty message only reserved for a zero-users list.
    await user.clear(search);
    expect(screen.getByText("Page 1 of 3")).toBeTruthy();
    expect(table.querySelectorAll("tbody tr")).toHaveLength(15);
    expect(screen.getByText("user-00")).toBeTruthy();
    expect(
      screen.queryByText("No users match the search."),
    ).toBeNull();

    // Namespaces are searchable even when no username matches.
    fireEvent.change(search, { target: { value: "platform" } });
    expect(table.querySelectorAll("tbody tr")).toHaveLength(1);
    expect(screen.getByText("zeta")).toBeTruthy();

    // Workers are searchable even when neither username nor namespace matches.
    fireEvent.change(search, { target: { value: "w-edge" } });
    expect(table.querySelectorAll("tbody tr")).toHaveLength(1);
    expect(screen.getByText("zeta")).toBeTruthy();
  });

  it("sorts by username with the header toggles", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, {
      users: [
        makeUser({ id: 1, username: "charlie-03" }),
        makeUser({ id: 2, username: "alpha-01" }),
        makeUser({ id: 3, username: "bravo-02" }),
      ],
    });
    renderUsers();
    await screen.findByText("charlie-03");
    const table = screen.getByRole("table");
    const rowOrder = () =>
      [...table.querySelectorAll("tbody tr")].map((row) =>
        // The username cell is the row header (first accessor, a th).
        row.querySelector("th [title]")?.getAttribute("title") ?? "",
      );
    expect(rowOrder()).toEqual(["charlie-03", "alpha-01", "bravo-02"]);
    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "Username" }));
    expect(rowOrder()).toEqual(["alpha-01", "bravo-02", "charlie-03"]);
    await user.click(screen.getByRole("button", { name: "Username" }));
    expect(rowOrder()).toEqual(["charlie-03", "bravo-02", "alpha-01"]);
  });

  it("names the reason of every action on a row the admin caller cannot manage", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, {
      users: [
        makeUser({
          id: 2,
          manageable: false,
          permissions: ["workers:read"],
          role: "operator",
          username: "covered-no",
        }),
        makeUser({
          id: 3,
          manageable: false,
          permissions: ["*"],
          role: "admin",
          username: "peer-admin",
        }),
      ],
    });
    renderUsers(adminPrincipal);
    await screen.findByText("peer-admin");
    const table = screen.getByRole("table");
    const [operatorRow, adminRow] = table.querySelectorAll("tbody tr");
    // The console names the causes it really knows: an admin account is
    // root's to manage; for a coverage it cannot see, the generic text.
    for (const [row, reason] of [
      [operatorRow, "This user cannot be managed by you."],
      [adminRow, "Only the root user manages an admin account."],
    ] as const) {
      const element = row as HTMLElement;
      for (const name of ["Edit", "Disable", "Reset password", "Delete"]) {
        const button = within(element).getByRole("button", { name });
        expect(button.getAttribute("aria-disabled")).toBe("true");
        expect(
          document.getElementById(button.getAttribute("aria-describedby")!)
            ?.textContent,
        ).toBe(reason);
      }
      fireEvent.click(within(element).getByRole("button", { name: "Edit" }));
      expect(screen.queryByRole("dialog")).toBeNull();
    }
  });

  it("keeps the root row immutable and exposes truncated values in full", async () => {
    const longName = "operator-with-a-very-long-username";
    const longWorkers = ["p-alpha", "p-beta-gamma", "p-delta-epsilon"];
    globalThis.fetch = fetchMock;
    showPermissionsColumn();
    stubJson(fetchMock, {
      users: [
        makeUser({
          id: 1,
          isRoot: true,
          manageable: false,
          permissions: ["*"],
          role: "admin",
          username: "root",
        }),
        makeUser({ id: 2, username: longName, workers: longWorkers }),
      ],
    });
    renderUsers();
    await screen.findByText(longName);
    const table = screen.getByRole("table");
    const [rootRow, longRow] = table.querySelectorAll("tbody tr");
    // EDG-227: the root row keeps the four icons, disabled, each with the
    // reason in its accessible description — the root account is the true
    // cause the console knows.
    expect(rootRow.textContent).toContain("root");
    const rootButtons = within(rootRow as HTMLElement).getAllByRole("button");
    expect(rootButtons.map((button) => button.getAttribute("aria-disabled"))).toEqual([
      "true",
      "true",
      "true",
      "true",
    ]);
    expect(
      document.getElementById(rootButtons[0].getAttribute("aria-describedby")!)
        ?.textContent,
    ).toBe("The root account cannot be changed here.");
    fireEvent.click(rootButtons[0]);
    expect(screen.queryByRole("dialog")).toBeNull();
    // Long values truncate in the cell; the full value stays accessible in
    // the title of the truncated element.
    // The username cell is the row header (a th) of the shared table.
    const longNameCell = longRow.querySelector("th") as HTMLElement;
    expect(
      longNameCell.querySelector("[title]")?.getAttribute("title"),
    ).toBe(longName);
    // Cells after the row header: permissions(0), namespaces(1), workers(2).
    const workersCell = longRow.querySelectorAll("td")[2] as HTMLElement;
    expect(workersCell.querySelector("code")?.getAttribute("title")).toBe(
      longWorkers.join(", "),
    );
    // The non-root row keeps its four actions.
    expect(
      within(longRow as HTMLElement).getByRole("button", { name: "Edit" }),
    ).toBeTruthy();
    expect(
      within(longRow as HTMLElement).getByRole("button", {
        name: "Reset password",
      }),
    ).toBeTruthy();
  });

  it("compacts long permission lists into the hidden-permissions badge", async () => {
    const permissions = [...PERMISSION_CATALOG];
    globalThis.fetch = fetchMock;
    showPermissionsColumn();
    stubJson(fetchMock, { users: [makeUser({ id: 2, permissions })] });
    renderUsers();
    await screen.findByText("analyst-01");
    const row = screen
      .getByRole("table")
      .querySelector("tbody tr") as HTMLElement;
    // The username row header is not a td: permissions is the first one.
    const permissionsCell = row.querySelectorAll("td")[0] as HTMLElement;
    const list = permissionsCell.querySelector<HTMLElement>(
      "[data-permission-badges]",
    )!;
    // Zero layout width in the DOM test: the whole list collapses into the
    // hidden-permissions badge that keeps the full accessible list.
    // (EDG-221) The accessible lists name the permissions, not the codes.
    const names = permissions
      .map((permission) => permissionLabel("en-US", permission))
      .join(", ");
    expect(list.getAttribute("aria-label")).toBe(`Permissions: ${names}`);
    expect(list.textContent).toContain("+15");
    expect(
      list.querySelector('[aria-label^="15 hidden permissions:"]')?.getAttribute(
        "aria-label",
      ),
    ).toBe(`15 hidden permissions: ${names}`);
  });

  it("hides the permissions column by default and restores it from the columns menu", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, listBody);
    renderUsers();
    await screen.findByText("analyst-01");
    const table = screen.getByRole("table");
    // Default: the permissions data is hidden, the other columns and the
    // actions stay put, and the hidden column reserves no width.
    expect(
      within(table).queryByRole("columnheader", { name: "Permissions" }),
    ).toBeNull();
    expect(
      within(table).getByRole("columnheader", { name: "Username" }),
    ).toBeTruthy();
    expect(action("Edit")).toBeTruthy();
    expect(table.style.minWidth).toBe("850px");
    expect(
      screen.getByRole("button", { name: "Show and hide columns" }),
    ).toBeTruthy();
    if ((process.versions as { bun?: string }).bun) {
      // The bun fixture renders the dropdown as a DOM stub, so the toggle is
      // exercised end-to-end there; the vite runner cannot operate the real
      // base-ui menu under happy-dom (same limit as the combobox).
      const user = userEvent.setup();
      await user.click(
        screen.getByRole("button", { name: "Show and hide columns" }),
      );
      await user.click(
        screen.getByRole("menuitemcheckbox", { name: "Permissions" }),
      );
      expect(
        within(table).getByRole("columnheader", { name: "Permissions" }),
      ).toBeTruthy();
      expect(screen.getByText("View applications")).toBeTruthy();
      expect(table.style.minWidth).toBe("1090px");
      expect(
        JSON.parse(localStorage.getItem("edger.cpanel.columns.users")!),
      ).toEqual({ permissions: true });
    }
  });

  it("hides the panel from an egk_ key with the admin role string", () => {
    globalThis.fetch = fetchMock;
    renderUsers(egkAdminPrincipal);
    expect(
      screen.getByText(
        "Only the root user can manage users.",
      ),
    ).toBeTruthy();
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("lists every user for a ses- admin, with actions only on covered rows and the role and temporary-password badges", async () => {
    globalThis.fetch = fetchMock;
    const adminBody = {
      users: [
        makeUser({ id: 1, isRoot: true, manageable: false, permissions: ["*"], role: "admin", username: "root" }),
        makeUser({ id: 3, manageable: false, permissions: ["workers:read"], role: "admin", username: "boss" }),
        makeUser({ id: 4, manageable: true, mustChangePassword: true, username: "analyst-01" }),
      ],
    };
    stubJson(fetchMock, adminBody);
    renderUsers(adminPrincipal);
    const table = await screen.findByRole("table");
    // The admin sees every row, root and other admins included.
    expect(within(table).getAllByText("root").length).toBeGreaterThanOrEqual(2);
    expect(within(table).getByText("boss")).toBeTruthy();
    expect(within(table).getByText("analyst-01")).toBeTruthy();
    // The admin row wears the role badge…
    expect(within(table).getByText("admin")).toBeTruthy();
    // …and the temporary-password badge shows for the flagged row.
    expect(within(table).getByText("Temporary password")).toBeTruthy();
    // Every row carries the actions; the ones the caller cannot manage are
    // disabled with the reason (EDG-227): root's row is root's own, a peer
    // admin is root's to manage.
    const [rootRow, bossRow, analystRow] =
      table.querySelectorAll("tbody tr");
    for (const [row, reason] of [
      [rootRow, "The root account cannot be changed here."],
      [bossRow, "Only the root user manages an admin account."],
    ] as const) {
      const element = row as HTMLElement;
      for (const name of ["Edit", "Disable", "Reset password", "Delete"]) {
        const button = within(element).getByRole("button", { name });
        expect(button.getAttribute("aria-disabled")).toBe("true");
        expect(
          document.getElementById(button.getAttribute("aria-describedby")!)
            ?.textContent,
        ).toBe(reason);
      }
    }
    // …while the covered operator row keeps all four enabled.
    expect(
      within(analystRow as HTMLElement).getByRole("button", { name: "Edit" }),
    ).toBeTruthy();
    expect(
      within(analystRow as HTMLElement).getByRole("button", { name: "Disable" }),
    ).toBeTruthy();
    expect(
      within(analystRow as HTMLElement).getByRole("button", {
        name: "Reset password",
      }),
    ).toBeTruthy();
    expect(
      within(analystRow as HTMLElement).getByRole("button", { name: "Delete" }),
    ).toBeTruthy();
  });

  it("renders the role selector for root and sends the selected role", async () => {
    globalThis.fetch = fetchMock;
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse(
          { user: makeUser({ id: 5, role: "admin", username: "boss" }) },
          201,
        ),
      );
    stubJson(fetchMock, listBody);
    renderUsers();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    const role = within(dialog).getByLabelText("Role") as HTMLSelectElement;
    expect(role.value).toBe("operator");
    await user.type(within(dialog).getByLabelText("Username"), "boss");
    await user.selectOptions(role, "admin");
    await user.click(within(dialog).getByRole("button", { name: "New user" }));
    await waitFor(() =>
      expect(fetchMock.mock.calls.some(([, init]) => init?.method === "POST")).toBe(
        true,
      ),
    );
    const create = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "POST",
    ) as unknown as [string, RequestInit];
    expect(JSON.parse(String(create[1].body))).toEqual({
      namespaces: ["*"],
      permissions: ["workers:read"],
      role: "admin",
      username: "boss",
      workers: ["*"],
    });
  });

  it("omits the role field from an admin's create and edit requests and offers no role selector", async () => {
    globalThis.fetch = fetchMock;
    const adminBody = {
      users: [
        makeUser({ id: 1, isRoot: true, manageable: false, permissions: ["*"], role: "admin", username: "root" }),
        makeUser({ id: 4, manageable: true, username: "analyst-01" }),
      ],
    };
    fetchMock
      .mockResolvedValueOnce(jsonResponse(adminBody))
      .mockResolvedValueOnce(
        jsonResponse({ user: makeUser({ id: 6, username: "analyst-02" }) }, 201),
      );
    stubJson(fetchMock, adminBody);
    renderUsers(adminPrincipal);
    const te = userEvent.setup();
    await te.click(await screen.findByRole("button", { name: "New user" }));
    let dialog = await screen.findByRole("dialog");
    // No role selector for a console admin…
    expect(within(dialog).queryByLabelText("Role")).toBeNull();
    await te.type(within(dialog).getByLabelText("Username"), "analyst-02");
    await te.click(within(dialog).getByRole("button", { name: "New user" }));
    await waitFor(() =>
      expect(fetchMock.mock.calls.some(([, init]) => init?.method === "POST")).toBe(
        true,
      ),
    );
    const create = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "POST",
    ) as unknown as [string, RequestInit];
    const createBody = JSON.parse(String(create[1].body)) as Record<string, unknown>;
    expect("role" in createBody).toBe(false);
    expect(createBody.permissions).toEqual(["workers:read"]);
    // …and the edit request carries it no less: the dialog offers no
    // selector and the PATCH body has no role field.
    await te.click(action("Edit"));
    dialog = await screen.findByRole("dialog");
    expect(within(dialog).queryByLabelText("Role")).toBeNull();
    await te.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(fetchMock.mock.calls.some(([, init]) => init?.method === "PATCH")).toBe(
        true,
      ),
    );
    const patch = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "PATCH",
    ) as unknown as [string, RequestInit];
    expect("role" in JSON.parse(String(patch[1].body))).toBe(false);
  });

  it("opens the form on the caller's own grantable scopes with zero errors for a restricted admin", async () => {
    globalThis.fetch = fetchMock;
    const restricted: Principal = {
      isRoot: false,
      keyPrefix: "ses",
      name: "boss",
      role: "admin",
      permissions: ["workers:read", "files:read"],
      namespaces: ["@acme"],
      workers: ["hello"],
    };
    fetchMock
      .mockResolvedValueOnce(jsonResponse(listBody))
      .mockResolvedValueOnce(
        jsonResponse({ user: makeUser({ id: 3, username: "analyst-02" }) }, 201),
      );
    stubJson(fetchMock, listBody);
    renderUsers(restricted);
    const te = userEvent.setup();
    await te.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    // The scope fields default to the caller's own grantable entries — not
    // "*": zero scope errors on open. The valid defaults never block the
    // submit (an unfilled form is refused by the submit guard, not by the
    // button)…
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(0);
    expect(
      (within(dialog).getByLabelText(/Namespaces/) as HTMLInputElement).value,
    ).toBe("@acme");
    expect(
      (within(dialog).getByLabelText(/Workers/) as HTMLInputElement).value,
    ).toBe("hello");
    expect(within(dialog).getByRole("button", { name: "New user" })).toHaveProperty(
      "disabled",
      false,
    );
    await te.click(within(dialog).getByRole("button", { name: "New user" }));
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").length,
    ).toBe(0);
    // …and once the form is filled the create goes out.
    await te.type(within(dialog).getByLabelText("Username"), "analyst-02");
    await te.click(within(dialog).getByRole("button", { name: "New user" }));
    // A successful create keeps the same rule on the reset: the dialog
    // closes and re-opens on the caller's own grantable scopes again.
    await te.click(within(dialog).getByRole("button", { name: "New user" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await te.click(await screen.findByRole("button", { name: "New user" }));
    const reopened = await screen.findByRole("dialog");
    expect(within(reopened).queryAllByRole("alert")).toHaveLength(0);
    expect(
      (within(reopened).getByLabelText(/Namespaces/) as HTMLInputElement).value,
    ).toBe("@acme");
    expect(
      (within(reopened).getByLabelText(/Workers/) as HTMLInputElement).value,
    ).toBe("hello");
  });

  it("offers only the admin's own permissions and refuses namespaces and workers outside its coverage", async () => {
    globalThis.fetch = fetchMock;
    const restricted: Principal = {
      isRoot: false,
      keyPrefix: "ses",
      name: "boss",
      role: "admin",
      permissions: ["workers:read", "files:read"],
      namespaces: ["@acme"],
      workers: ["hello"],
    };
    stubJson(fetchMock, { users: [makeUser({ id: 4, username: "analyst-01" })] });
    renderUsers(restricted);
    const te = userEvent.setup();
    await te.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    // The permission options are limited to the caller's own permissions.
    expect(
      within(dialog).getByRole("checkbox", { name: "View" }),
    ).toBeTruthy();
    expect(within(dialog).getByRole("checkbox", { name: "View files" })).toBeTruthy();
    expect(
      within(dialog).queryByRole("checkbox", { name: "Manage keys" }),
    ).toBeNull();
    // The default scopes sit INSIDE this caller's coverage: no alerts. The
    // submit stays gated only by the (empty) username…
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(0);
    // …and values typed outside the coverage show the same validation
    // style, disabling the submit until brought back inside the coverage.
    await te.clear(within(dialog).getByLabelText(/Namespaces/));
    await te.type(within(dialog).getByLabelText(/Namespaces/), "platform-x");
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(1);
    // An attempt with a covered username focuses the out-of-coverage
    // field and sends nothing.
    await te.type(within(dialog).getByLabelText("Username"), "analyst-02");
    await te.click(within(dialog).getByRole("button", { name: "New user" }));
    expect(document.activeElement).toBe(
      within(dialog).getByLabelText(/Namespaces/),
    );
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method === "POST").length,
    ).toBe(0);
    await te.clear(within(dialog).getByLabelText(/Namespaces/));
    await te.type(within(dialog).getByLabelText(/Namespaces/), "@acme");
    await te.clear(within(dialog).getByLabelText(/Workers/));
    await te.type(within(dialog).getByLabelText(/Workers/), "other");
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(1);
    await te.clear(within(dialog).getByLabelText(/Workers/));
    await te.type(within(dialog).getByLabelText(/Workers/), "hello");
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(0);
    // Filled and covered, the create goes out with the covered values and
    // no role (an admin never sends a role). The username was already
    // filled by the attempt above.
    await te.click(within(dialog).getByRole("button", { name: "New user" }));
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(([, init]) => init?.method === "POST"),
      ).toBe(true),
    );
    const create = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "POST",
    ) as unknown as [string, RequestInit];
    expect(JSON.parse(String(create[1].body))).toEqual({
      namespaces: ["@acme"],
      permissions: ["workers:read"],
      username: "analyst-02",
      workers: ["hello"],
    });
  });

  it("accepts any worker value for an admin whose own list holds *", async () => {
    globalThis.fetch = fetchMock;
    stubJson(fetchMock, { users: [makeUser({ id: 4, username: "analyst-01" })] });
    renderUsers(adminPrincipal);
    const te = userEvent.setup();
    await te.click(await screen.findByRole("button", { name: "New user" }));
    const dialog = await screen.findByRole("dialog");
    // The default form is already valid for a caller that holds "*" in
    // both dimensions…
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(0);
    // …and a worker outside any literal list stays accepted.
    await te.clear(within(dialog).getByLabelText(/Workers/));
    await te.type(within(dialog).getByLabelText(/Workers/), "p-any");
    expect(within(dialog).queryAllByRole("alert")).toHaveLength(0);
  });
});

describe("ChangePasswordDialog", () => {
  beforeAll(() => {
    ensureConsoleUsersDom();
  });
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("sends the current and the new password and rotates the stored session", async () => {
    globalThis.fetch = fetchMock;
    const onNewSession = vi.fn((token: string) =>
      sessionStorage.setItem(SESSION_KEY, token),
    );
    const onRequireLogin = vi.fn();
    renderChangePassword(onNewSession, onRequireLogin);
    const user = userEvent.setup();
    await user.type(screen.getByLabelText("Current password"), "old!Passw0rd123");
    await user.type(screen.getByLabelText("New password"), "new!Passw0rd123");
    stubJson(fetchMock, { token: "ses-new-token" });
    await user.click(screen.getByRole("button", { name: "Change password" }));
    await waitFor(() =>
      expect(onNewSession).toHaveBeenCalledWith("ses-new-token"),
    );
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("ses-new-token");
    expect(onRequireLogin).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).toBeNull();
    const call = fetchMock.mock.calls.find(
      ([url]) => String(url).includes("/api/admin/me/password"),
    ) as unknown as [string, RequestInit];
    expect(call[1].method).toBe("POST");
    expect(new Headers(call[1].headers).get("x-api-key")).toBe("ses-current");
    expect(JSON.parse(String(call[1].body))).toEqual({
      current: "old!Passw0rd123",
      new: "new!Passw0rd123",
    });
    // Neither password survives in the document after the change.
    expect(document.body.textContent).not.toContain("old!Passw0rd123");
    expect(document.body.textContent).not.toContain("new!Passw0rd123");
  });

  it("ends the local session when the answer carries no new token", async () => {
    globalThis.fetch = fetchMock;
    const onNewSession = vi.fn();
    const onRequireLogin = vi.fn(() => sessionStorage.removeItem(SESSION_KEY));
    renderChangePassword(onNewSession, onRequireLogin);
    const user = userEvent.setup();
    await user.type(screen.getByLabelText("Current password"), "old!Passw0rd123");
    await user.type(screen.getByLabelText("New password"), "new!Passw0rd123");
    stubJson(fetchMock, {});
    await user.click(screen.getByRole("button", { name: "Change password" }));
    await waitFor(() => expect(onRequireLogin).toHaveBeenCalled());
    expect(onNewSession).not.toHaveBeenCalled();
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
  });

  it("keeps the form with both values when the current password is rejected", async () => {
    globalThis.fetch = fetchMock;
    const onNewSession = vi.fn();
    const onRequireLogin = vi.fn();
    renderChangePassword(onNewSession, onRequireLogin);
    const user = userEvent.setup();
    await user.type(screen.getByLabelText("Current password"), "old!Passw0rd123");
    await user.type(screen.getByLabelText("New password"), "new!Passw0rd123");
    stubJson(fetchMock, { message: "invalid credentials" }, 401);
    await user.click(screen.getByRole("button", { name: "Change password" }));
    expect(
      await screen.findByText("The current password is not valid."),
    ).toBeTruthy();
    // The error copy must not echo the server body.
    expect(document.body.textContent).not.toContain("invalid credentials");
    expect(
      (screen.getByLabelText("Current password") as HTMLInputElement).value,
    ).toBe("old!Passw0rd123");
    expect(
      (screen.getByLabelText("New password") as HTMLInputElement).value,
    ).toBe("new!Passw0rd123");
    expect(onNewSession).not.toHaveBeenCalled();
    expect(onRequireLogin).not.toHaveBeenCalled();
    await user.type(screen.getByLabelText("Current password"), "4");
    expect(screen.queryByText("The current password is not valid.")).toBeNull();
  });
});

describe("PasswordChangeScreen", () => {
  beforeAll(() => {
    ensureConsoleUsersDom();
  });
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
  });

  it.each(["Current password", "New password", "Confirm new password"])(
    "forgets the refusal when %s changes",
    async (field) => {
      globalThis.fetch = fetchMock;
      localStorage.setItem("edger.cpanel.locale", "en-US");
      stubJson(fetchMock, { message: "invalid credentials" }, 401);
      const unused = vi.fn();
      render(
        <ThemeProvider>
          <I18nProvider>
            <PasswordChangeScreen
              apiKey="ses-temporary"
              onLogout={unused}
              onNewSession={unused}
              onRequireLogin={unused}
            />
          </I18nProvider>
        </ThemeProvider>,
      );
      const user = userEvent.setup();
      await user.type(screen.getByLabelText("Current password"), "old!Passw0rd123");
      await user.type(screen.getByLabelText("New password"), "new!Passw0rd123");
      await user.type(screen.getByLabelText("Confirm new password"), "new!Passw0rd123");
      await user.click(screen.getByRole("button", { name: "Change password" }));
      await screen.findByText("The current password is not valid.");
      await user.type(screen.getByLabelText(field), "4");
      expect(screen.queryByText("The current password is not valid.")).toBeNull();
    },
  );
});

afterAll(() => {
  globalThis.fetch = originalFetch;
});
