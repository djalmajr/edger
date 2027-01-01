import * as React from "react";
import { createRequire } from "node:module";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import type { ApiKey, Principal } from "../lib/api";
import { I18nProvider, type Locale, useI18n } from "../lib/i18n";
// Registers the shared bun-only union mocks (icon barrel + dropdown-menu)
// before any consumer loads; inert under the vite-backed runner.
import "./bun-ui-mocks";

const nodeRequire = createRequire(import.meta.url);
const bunTest = (process.versions as { bun?: string }).bun
  ? (nodeRequire("bun:test") as {
      mock: { module(id: string, factory: () => Record<string, unknown>): void };
    })
  : undefined;

function element(tag: string) {
  return ({ children, ...props }: Record<string, unknown>) =>
    React.createElement(tag, props, children as React.ReactNode);
}

bunTest?.mock.module("@edger/ui/components/ui/button", () => ({
  Button: ({ children, size: _size, variant: _variant, ...props }: Record<string, unknown>) =>
    React.createElement("button", { type: "button", ...props }, children as React.ReactNode),
}));
bunTest?.mock.module("@edger/ui/components/ui/combobox", () => ({
  Combobox: ({
    "aria-label": ariaLabel,
    onValueChange,
    options,
    value,
  }: {
    "aria-label"?: string;
    onValueChange(value: string): void;
    options: Array<{ label: string; value: string }>;
    value: string;
  }) =>
    React.createElement(
      "select",
      {
        "aria-label": ariaLabel,
        onChange: (event: React.ChangeEvent<HTMLSelectElement>) =>
          onValueChange(event.target.value),
        value,
      },
      options.map((option) =>
        React.createElement("option", { key: option.value, value: option.value }, option.label),
      ),
    ),
}));
bunTest?.mock.module("@edger/ui/components/ui/dialog", () => {
  const Dialog = ({ children, open }: { children?: React.ReactNode; open?: boolean }) =>
    open ? React.createElement(React.Fragment, null, children) : null;
  const passthrough = (tag: string) => element(tag);
  return {
    Dialog,
    DialogContent: ({ children }: { children?: React.ReactNode }) =>
      React.createElement("div", { role: "dialog" }, children),
    DialogDescription: passthrough("p"),
    DialogFooter: passthrough("footer"),
    DialogHeader: passthrough("header"),
    DialogTitle: passthrough("h2"),
  };
});
bunTest?.mock.module("@edger/ui/components/ui/input", () => ({ Input: element("input") }));
bunTest?.mock.module("@edger/ui/components/ui/label", () => ({ Label: element("label") }));
bunTest?.mock.module("@edger/ui/components/ui/table", () => ({
  Table: element("table"),
  TableBody: element("tbody"),
  TableCell: element("td"),
  TableHead: element("th"),
  TableHeader: element("thead"),
  TableRow: element("tr"),
}));
bunTest?.mock.module("@edger/ui/components/ui/tooltip", () => ({
  Tooltip: ({ children }: { children?: React.ReactNode }) =>
    React.createElement(React.Fragment, null, children),
  TooltipContent: () => null,
  TooltipTrigger: ({
    children,
    render,
  }: {
    children?: React.ReactNode;
    render?: React.ReactElement;
  }) =>
    render
      ? React.cloneElement(render, undefined, children)
      : React.createElement(React.Fragment, null, children),
}));
// The shared ./bun-ui-mocks fixture (imported above) registers the
// process-wide union surface for the icon barrel and the dropdown-menu
// stubs; this file keeps only the module-specific stubs above.
if (!("happyDOM" in globalThis)) {
  GlobalRegistrator.register({ url: "http://localhost/cpanel/" });
}

const originalGetBoundingClientRect = HTMLElement.prototype.getBoundingClientRect;
const originalGetAnimations = Object.getOwnPropertyDescriptor(
  Element.prototype,
  "getAnimations",
);
const originalResizeObserver = globalThis.ResizeObserver;
const resizeObservers: TestResizeObserver[] = [];

if (!originalGetAnimations) {
  Object.defineProperty(Element.prototype, "getAnimations", {
    configurable: true,
    value: () => [],
  });
}

function rect(width: number): DOMRect {
  return {
    bottom: 20,
    height: 20,
    left: 0,
    right: width,
    top: 0,
    width,
    x: 0,
    y: 0,
    toJSON: () => ({}),
  } as DOMRect;
}

class TestResizeObserver implements ResizeObserver {
  constructor(private readonly callback: ResizeObserverCallback) {
    resizeObservers.push(this);
  }

  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}

  trigger(): void {
    this.callback([], this);
  }
}

globalThis.ResizeObserver = TestResizeObserver;
HTMLElement.prototype.getBoundingClientRect = function () {
  if (this.hasAttribute("data-permission-badges")) {
    return rect(Number(this.parentElement?.getAttribute("data-width") ?? 230));
  }
  if (
    this.hasAttribute("data-permission-measure") ||
    this.hasAttribute("data-overflow-measure")
  ) {
    return rect((this.textContent?.length ?? 0) * 7 + 16);
  }
  return originalGetBoundingClientRect.call(this);
};

const { act, cleanup, render, screen, waitFor, within } = await import(
  "@testing-library/react"
);
const userEventModule = await import("@testing-library/user-event");
const userEvent = userEventModule.default;
const { QueryClient, QueryClientProvider } = await import("@tanstack/react-query");
let ApiKeys = null as unknown as typeof import("./api-keys").ApiKeys;
let PermissionBadges = null as unknown as typeof import("./permission-badges").PermissionBadges;
const { PERMISSION_CATALOG } = await import("../lib/api");
const { permissionLabel } = await import("../lib/permissions");

const originalFetch = globalThis.fetch;
const fetchMock = vi.fn();

const rootPrincipal: Principal = {
  isRoot: true,
  name: "root",
  permissions: ["*"],
  role: "root",
};

function makeKey(overrides: Partial<ApiKey> = {}): ApiKey {
  return {
    createdAt: 1_700_000_000,
    id: 41,
    keyPrefix: "fixture-prefix",
    lastUsedAt: null,
    name: "studio-key",
    namespaces: ["*"],
    permissions: ["workers:read", "files:read"],
    role: "operator",
    workers: ["*"],
    ...overrides,
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    headers: { "content-type": "application/json" },
    status,
  });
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

async function renderKeys(
  principal: Principal = rootPrincipal,
  locale: Locale = "en-US",
  renderPageAction?: (action: React.ReactNode) => React.ReactNode,
) {
  localStorage.setItem("edger.cpanel.locale", locale);
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, refetchOnWindowFocus: false } },
  });
  render(
    <I18nProvider>
      <QueryClientProvider client={client}>
        <ApiKeys
          apiKey="test-editor-token"
          principal={principal}
          renderPageAction={renderPageAction}
        />
      </QueryClientProvider>
    </I18nProvider>,
  );
  // React Query notifies store changes via setTimeout(0); drain a
  // macrotask inside act so the initial query commit stays within act.
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

describe("PermissionBadges", () => {
  afterEach(() => {
    cleanup();
    resizeObservers.length = 0;
  });

  it("caps the badge container width independently of measured layout", () => {
    localStorage.setItem("edger.cpanel.locale", "en-US");
    const { container } = render(
      <I18nProvider>
        <PermissionBadges permissions={[...PERMISSION_CATALOG]} />
      </I18nProvider>,
    );
    const list = container.querySelector<HTMLElement>("[data-permission-badges]")!;

    expect(list.classList.contains("max-w-64")).toBe(true);
  });

  it("keeps badges within two measured lines and recalculates the hidden count on resize", async () => {
    const permissions = [...PERMISSION_CATALOG];
    localStorage.setItem("edger.cpanel.locale", "en-US");
    const { container } = render(
      <I18nProvider>
        <div data-testid="width-box" data-width="230">
          <PermissionBadges permissions={permissions} />
        </div>
      </I18nProvider>,
    );
    const box = screen.getByTestId("width-box");
    const list = container.querySelector<HTMLElement>("[data-permission-badges]")!;
    // (EDG-221) The badges carry the full names, so two fit the measured
    // 230 px line and thirteen hide behind the count.
    await waitFor(() =>
      expect(list.querySelector('[aria-label^="13 hidden permissions:"]')).toBeTruthy(),
    );
    const narrowItems = [...list.querySelectorAll<HTMLElement>("[role=listitem]")];
    expect(narrowItems).toHaveLength(3);
    expect(narrowItems.at(-1)?.getAttribute("aria-label")).toContain(
      "13 hidden permissions: Delete applications, Switch application versions",
    );
    expect(narrowItems.at(-1)?.title).toContain("observability:read, keys:manage");
    expect(new Set(narrowItems.map((item) => item.dataset.line)).size).toBeLessThanOrEqual(2);
    expect(list.getAttribute("aria-label")).toBe(
      `Permissions: ${permissions
        .map((permission) => permissionLabel("en-US", permission))
        .join(", ")}`,
    );

    await act(async () => {
      box.setAttribute("data-width", "1500");
      resizeObservers.at(-1)?.trigger();
    });
    await waitFor(() =>
      expect(list.querySelectorAll("[role=listitem]")).toHaveLength(permissions.length),
    );
    expect(list.querySelector('[aria-label*="hidden permissions:"]')).toBeNull();
    expect(
      new Set(
        [...list.querySelectorAll<HTMLElement>("[role=listitem]")].map(
          (item) => item.dataset.line,
        ),
      ).size,
    ).toBeLessThanOrEqual(2);
  });

  it("measures the names again when the language changes", async () => {
    localStorage.setItem("edger.cpanel.locale", "en-US");
    // The same list in every render, as the rows of the table have: a new one
    // would be measured again by itself.
    const permissions = [...PERMISSION_CATALOG];
    function Badges() {
      const { setLocale } = useI18n();
      return (
        <div data-width="410">
          <PermissionBadges permissions={permissions} />
          <button onClick={() => setLocale("es-ES")} type="button">
            Español
          </button>
        </div>
      );
    }
    const shown = () =>
      screen.getAllByRole("listitem").map((item) => `${item.dataset.line} ${item.textContent}`);
    const first = render(<I18nProvider><Badges /></I18nProvider>);
    const english = shown();
    await userEvent.setup().click(screen.getByRole("button", { name: "Español" }));
    const switched = shown();
    first.unmount();
    render(<I18nProvider><Badges /></I18nProvider>);
    expect(switched).toEqual(shown());
    expect(switched.length).not.toBe(english.length);
  });
});

describe("ApiKeys permission editing", () => {
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("renders a bounded sortable and paginated grid with the create action in the page actions slot", async () => {
    const longWorker = `worker-${"long-name-".repeat(12)}`;
    const permissions = [...PERMISSION_CATALOG];
    const keys = Array.from({ length: 16 }, (_, index) =>
      makeKey({
        id: index + 1,
        name: `key-${String(15 - index).padStart(2, "0")}`,
        permissions,
        workers: [longWorker],
      }),
    );
    fetchMock.mockResolvedValue(jsonResponse({ keys }));
    globalThis.fetch = fetchMock;

    // The permissions column is hidden by default; this test reads its
    // cells, so restore the stored preference that shows it — the same
    // persisted path the column menu writes.
    localStorage.setItem(
      "edger.cpanel.columns.keys",
      JSON.stringify({ permissions: true }),
    );

    await renderKeys(
      rootPrincipal,
      "pt-BR",
      (action) => <div data-testid="page-actions-slot">{action}</div>,
    );
    const actionSlot = await screen.findByTestId("page-actions-slot");
    expect(
      within(actionSlot).getByRole("button", { name: "Nova chave" }),
    ).toBeTruthy();
    expect(screen.getAllByRole("button", { name: "Nova chave" })).toHaveLength(1);
    expect(await screen.findByText("Página 1 de 2")).toBeTruthy();

    const table = screen.getByRole("table");
    expect(within(table).getAllByRole("row")).toHaveLength(16);
    expect(within(table).getByText("key-15")).toBeTruthy();
    expect(within(table).queryByText("key-00")).toBeNull();
    expect(table.style.tableLayout).toBe("fixed");
    expect(table.style.minWidth).toBe("1284px");
    const permissionCell = table.querySelector("tbody tr td:nth-child(3)")!;
    // The shared table sizes every column through the custom properties it
    // sets on itself (EDG-225): the cell points at its variable, the variable
    // carries the px.
    expect((permissionCell as HTMLElement).style.width).toBe(
      "var(--column-permissions-size)",
    );
    expect(table.style.getPropertyValue("--column-permissions-size")).toBe(
      "256px",
    );
    const permissionList = permissionCell.querySelector<HTMLElement>(
      "[data-permission-badges]",
    )!;
    // (EDG-221) The badges carry the full names in the page language: two
    // fit the 230 px measured cell and thirteen hide behind the count.
    const hiddenBadge = permissionList.querySelector<HTMLElement>(
      '[aria-label^="13 permissões ocultas:"]',
    );
    expect(hiddenBadge?.textContent).toBe("+13");
    expect(hiddenBadge?.getAttribute("aria-label")).toBe(
      `13 permissões ocultas: ${permissions
        .slice(2)
        .map((permission) => permissionLabel("pt-BR", permission))
        .join(", ")}`,
    );
    expect(permissionList.getAttribute("aria-label")).toBe(
      `Permissões: ${permissions
        .map((permission) => permissionLabel("pt-BR", permission))
        .join(", ")}`,
    );
    const workerCell = table.querySelector<HTMLElement>(
      "tbody tr td:nth-child(4) code",
    );
    expect(workerCell?.classList.contains("truncate")).toBe(true);
    expect(workerCell?.title).toBe(longWorker);

    // Elastic layout (opt-in on name): the main column absorbs the surplus
    // width, so the tail columns (status/dates/actions) keep their defined
    // px instead of sharing the leftover uniformly. The name cell is the row
    // header (the first accessor column), rendered as a th by the shared
    // table; its variable is `auto`.
    expect(
      (table.querySelector("thead th:first-child") as HTMLElement).style.width,
    ).toBe("var(--column-name-size)");
    const nameCell = table.querySelector("tbody tr th:first-child") as HTMLElement;
    expect(nameCell.style.width).toBe("var(--column-name-size)");
    expect(table.style.getPropertyValue("--column-name-size")).toBe("auto");
    const statusCell = table.querySelector(
      "tbody tr td:nth-child(6)",
    ) as HTMLElement;
    expect(statusCell.style.width).toBe("var(--column-status-size)");
    expect(table.style.getPropertyValue("--column-status-size")).toBe("96px");

    await userEvent.click(screen.getByRole("button", { name: "Nome" }));
    expect(within(table).getByText("key-00")).toBeTruthy();
    await userEvent.click(screen.getByRole("button", { name: "Próxima página" }));
    expect(within(table).getByText("key-15")).toBeTruthy();

    await userEvent.click(within(actionSlot).getByRole("button", { name: "Nova chave" }));
    expect(screen.getByRole("heading", { name: "Nova chave de API" })).toBeTruthy();
  });

  it("opens the new key form clean after Cancel", async () => {
    fetchMock.mockResolvedValue(jsonResponse({ keys: [] }));
    globalThis.fetch = fetchMock;
    await renderKeys();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New key" }));
    const dialog = await screen.findByRole("dialog");
    const name = within(dialog).getByLabelText("Name") as HTMLInputElement;
    const namespaces = within(dialog).getByLabelText(
      "Namespaces (CSV)",
    ) as HTMLInputElement;
    await user.type(name, "draft-key");
    await user.clear(namespaces);
    await user.type(namespaces, "team-a");
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    await user.click(await screen.findByRole("button", { name: "New key" }));
    const reopened = await screen.findByRole("dialog");
    expect(
      (within(reopened).getByLabelText("Name") as HTMLInputElement).value,
    ).toBe("");
    expect(
      (within(reopened).getByLabelText("Namespaces (CSV)") as HTMLInputElement)
        .value,
    ).toBe("*");
    await user.type(
      within(reopened).getByLabelText("Name") as HTMLInputElement,
      "escape-key",
    );
    await user.keyboard("{Escape}");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await user.click(await screen.findByRole("button", { name: "New key" }));
    const afterEscape = await screen.findByRole("dialog");
    expect(
      (within(afterEscape).getByLabelText("Name") as HTMLInputElement).value,
    ).toBe("");
  });

  it.each([
    ["pt-BR", "Nova chave", "Nenhuma chave de API ainda."],
    ["en-US", "New key", "No API keys yet."],
    ["es-ES", "Nueva clave", "Aún no hay claves de API."],
  ] as const)("localizes the empty keys page for %s", async (locale, action, empty) => {
    fetchMock.mockResolvedValue(jsonResponse({ keys: [] }));
    globalThis.fetch = fetchMock;
    await renderKeys(rootPrincipal, locale);

    expect(await screen.findByRole("button", { name: action })).toBeTruthy();
    expect(screen.getByText(empty, { exact: false })).toBeTruthy();
  });

  it("hides the permissions column by default and restores it from the columns menu", async () => {
    fetchMock.mockResolvedValue(jsonResponse({ keys: [makeKey()] }));
    globalThis.fetch = fetchMock;
    await renderKeys();
    const table = screen.getByRole("table");
    // Default: the permissions data is hidden, the other columns and the
    // actions stay put, and the hidden column reserves no width.
    expect(
      within(table).queryByRole("columnheader", { name: "Permissions" }),
    ).toBeNull();
    expect(
      within(table).getByRole("columnheader", { name: "Name" }),
    ).toBeTruthy();
    expect(
      screen.getByRole("button", { name: "Edit studio-key" }),
    ).toBeTruthy();
    expect(table.style.minWidth).toBe("1028px");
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
      expect(table.style.minWidth).toBe("1284px");
      expect(
        JSON.parse(localStorage.getItem("edger.cpanel.columns.keys")!),
      ).toEqual({ permissions: true });
    }
  });

  it("edits only permissions, keeps unauthorized existing permissions removable, and refetches the table", async () => {
    let active = makeKey();
    const revoked = makeKey({
      id: 42,
      name: "revoked-key",
      revokedAt: 1_710_000_000,
    });
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) => {
      if (init?.method === "PATCH") {
        active = { ...active, permissions: JSON.parse(String(init.body)).permissions };
        return jsonResponse(active);
      }
      return jsonResponse({ keys: [active, revoked] });
    });
    globalThis.fetch = fetchMock;

    // The permissions column is hidden by default; the refetched table must
    // show the new grants, so restore the stored preference that shows it.
    localStorage.setItem(
      "edger.cpanel.columns.keys",
      JSON.stringify({ permissions: true }),
    );

    await renderKeys({
      isRoot: false,
      name: "limited-editor",
      permissions: ["keys:manage", "workers:read", "workers:invoke"],
      role: "operator",
    });
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    const revokedEdit = screen.getByRole("button", {
      name: "Edit revoked-key",
    });
    expect(revokedEdit.getAttribute("aria-disabled")).toBe("true");
    expect(
      document.getElementById(revokedEdit.getAttribute("aria-describedby")!)
        ?.textContent,
    ).toBe("The key was revoked: it stays only for history.");
    await user.click(revokedEdit);
    expect(screen.queryByRole("dialog")).toBeNull();
    await user.click(
      screen.getByRole("button", { name: "Edit studio-key" }),
    );

    const dialog = screen.getByRole("dialog");
    const fields = within(dialog);
    expect((fields.getByRole("checkbox", { name: "View" }) as HTMLInputElement).checked).toBe(true);
    const filesRead = fields.getByRole("checkbox", { name: "View files" }) as HTMLInputElement;
    expect(filesRead.checked).toBe(true);
    expect(filesRead.disabled).toBe(false);
    expect((fields.getByRole("checkbox", { name: "Publish" }) as HTMLInputElement).disabled).toBe(true);

    await user.click(filesRead);
    await user.click(fields.getByRole("checkbox", { name: "Invoke" }));
    await user.click(fields.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    const patchCall = fetchMock.mock.calls.find(([, init]) => init?.method === "PATCH");
    expect(patchCall).toBeTruthy();
    expect(patchCall?.[0]).toBe("http://localhost/api/admin/keys/41");
    expect(JSON.parse(String(patchCall?.[1]?.body))).toEqual({
      permissions: ["workers:read", "workers:invoke"],
    });
    await waitFor(() =>
      expect(
        screen.getAllByRole("list").some((list) =>
          within(list).queryByText("Invoke applications"),
        ),
      ).toBe(true),
    );
    expect(
      fetchMock.mock.calls.filter(([, init]) => init?.method !== "PATCH"),
    ).toHaveLength(2);
    expect(JSON.stringify(patchCall)).not.toContain("rawKey");
    expect(JSON.stringify(patchCall)).not.toContain("egk_");
  });

  it("names each box with its group and keeps a code the console does not know", async () => {
    // (EDG-221) The boxes carry the name of their group, each one says its
    // code in the title, and a code from an older or newer EdgeR stays
    // visible and checked, never removable, so an edit never drops it.
    const key = makeKey({ permissions: ["workers:read", "workers:flightplan"] });
    fetchMock.mockResolvedValue(jsonResponse({ keys: [key] }));
    globalThis.fetch = fetchMock;
    await renderKeys();
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    await user.click(screen.getByRole("button", { name: "Edit studio-key" }));
    const dialog = within(screen.getByRole("dialog"));

    const apps = dialog.getByRole("group", { name: "Applications" });
    const view = within(apps).getByRole("checkbox", { name: "View" });
    expect((view as HTMLInputElement).checked).toBe(true);
    expect(view.getAttribute("title")).toBe("workers:read");
    expect(
      within(apps).getByRole("checkbox", { name: "Publish" }).getAttribute("title"),
    ).toBe("workers:install");

    const unknown = dialog.getByRole("checkbox", { name: "workers:flightplan" });
    expect((unknown as HTMLInputElement).checked).toBe(true);
    expect((unknown as HTMLInputElement).disabled).toBe(true);
  });

  it("keeps the edit dialog open on error and displays no secret from the response", async () => {
    const active = makeKey();
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) =>
      init?.method === "PATCH"
        ? jsonResponse({ message: "denied egk_SECRET_SHOULD_NOT_APPEAR" }, 403)
        : jsonResponse({ keys: [active] }),
    );
    globalThis.fetch = fetchMock;

    await renderKeys();
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    await user.click(
      screen.getByRole("button", { name: "Edit studio-key" }),
    );
    await user.click(screen.getByRole("button", { name: "Save" }));

    expect(await screen.findByRole("alert").then((element) => element.textContent)).toContain(
      "Unable to update the key.",
    );
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(screen.queryByText(/egk_SECRET_SHOULD_NOT_APPEAR/)).toBeNull();
    // The refusal spoke of what was sent: another choice takes it away.
    await user.click(
      within(screen.getByRole("dialog")).getAllByRole("checkbox")[0]!,
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("announces a key that was not created, and keeps the form", async () => {
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) =>
      init?.method === "POST"
        ? jsonResponse({ message: "denied" }, 403)
        : jsonResponse({ keys: [makeKey()] }),
    );
    globalThis.fetch = fetchMock;

    await renderKeys();
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    await user.click(screen.getByRole("button", { name: "New key" }));
    await user.type(screen.getByLabelText("Name"), "deployer");
    await user.click(screen.getByRole("button", { name: "Create" }));

    expect((await screen.findByRole("alert")).textContent).toMatch(/creat/i);
    expect(screen.getByLabelText<HTMLInputElement>("Name").value).toBe("deployer");
    await user.type(screen.getByLabelText("Name"), "2");
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

describe("ApiKeys rate limit", () => {
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("creates a key with a limit, and does not send one that has no meaning", async () => {
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) =>
      init?.method === "POST"
        ? jsonResponse({ key: makeKey(), rawKey: "egk_new_secret" }, 201)
        : jsonResponse({ keys: [makeKey()] }),
    );
    globalThis.fetch = fetchMock;
    await renderKeys();
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    await user.click(screen.getByRole("button", { name: "New key" }));
    await user.type(screen.getByLabelText("Name"), "ci");
    const create = screen.getByRole<HTMLButtonElement>("button", { name: "Create" });
    await user.type(screen.getByLabelText("Requests at once"), "5");
    expect(screen.getByText(/Use numbers from 1 to 60000/)).toBeTruthy();
    expect(create.disabled).toBe(true);
    await user.type(screen.getByLabelText("Requests per minute"), "60");
    expect(create.disabled).toBe(false);
    await user.click(create);
    await screen.findByText("egk_new_secret");
    const call = fetchMock.mock.calls.find(([, init]) => init?.method === "POST");
    expect(JSON.parse(String(call?.[1]?.body)).rateLimit).toEqual({ burst: 5, perMinute: 60 });
    await user.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => expect(kept()).not.toContain("egk_new_secret"));
  });

  it("shows the limit of a key, and takes it away in the edit form", async () => {
    let key = makeKey({ rateLimit: { burst: 5, perMinute: 60 } });
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) => {
      if (init?.method !== "PATCH") return jsonResponse({ keys: [key] });
      key = makeKey({ rateLimit: null });
      return jsonResponse(key);
    });
    globalThis.fetch = fetchMock;
    localStorage.setItem("edger.cpanel.columns.keys", JSON.stringify({ rateLimit: true }));
    await renderKeys();
    const user = userEvent.setup();
    expect(await screen.findByText("60/min, 5 at once")).toBeTruthy();
    await user.click(screen.getByRole("button", { name: "Edit studio-key" }));
    for (const [label, value] of [["Requests per minute", "60"], ["Requests at once", "5"]] as const) {
      const field = screen.getByLabelText<HTMLInputElement>(label);
      expect(field.value).toBe(value);
      await user.clear(field);
    }
    await user.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("No limit")).toBeTruthy();
    const call = fetchMock.mock.calls.find(([, init]) => init?.method === "PATCH");
    expect(JSON.parse(String(call?.[1]?.body))).toEqual({
      permissions: makeKey().permissions,
      rateLimit: null,
    });
  });
});

describe("ApiKeys rotation", () => {
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("rotates an active key with the chosen time, shows the new secret, and says until when the previous one works", async () => {
    let active = makeKey();
    const revoked = makeKey({ id: 42, name: "revoked-key", revokedAt: 1_710_000_000 });
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) => {
      if (init?.method === "POST") {
        active = {
          ...active,
          previousValidUntil: Math.floor(Date.now() / 1000) + 604_800,
        };
        return jsonResponse({ key: active, rawKey: "egk_new_secret" });
      }
      return jsonResponse({ keys: [active, revoked] });
    });
    globalThis.fetch = fetchMock;

    await renderKeys();
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    const revokedRotate = screen.getByRole("button", {
      name: "Rotate the secret of revoked-key",
    });
    expect(revokedRotate.getAttribute("aria-disabled")).toBe("true");
    expect(
      document.getElementById(revokedRotate.getAttribute("aria-describedby")!)
        ?.textContent,
    ).toBe("The key was revoked: it stays only for history.");
    await user.click(revokedRotate);
    expect(screen.queryByText(/Previous secret until/)).toBeNull();
    await user.click(
      screen.getByRole("button", { name: "Rotate the secret of studio-key" }),
    );
    const day = screen.getByRole("button", { name: "1 day" });
    expect(day.getAttribute("aria-pressed")).toBe("true");
    await user.click(screen.getByRole("button", { name: "7 days" }));
    await user.click(screen.getByRole("button", { name: "Rotate secret" }));

    expect(await screen.findByText("egk_new_secret")).toBeTruthy();
    const [url, init] = fetchMock.mock.calls.find(([, call]) => call?.method === "POST")!;
    expect(url).toBe("http://localhost/api/admin/keys/41/rotate");
    expect(JSON.parse(String(init?.body))).toEqual({ graceSeconds: 604_800 });
    await user.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => expect(kept()).not.toContain("egk_new_secret"));
    expect(screen.queryByText("egk_new_secret")).toBeNull();
    expect(await screen.findByText(/Previous secret until/)).toBeTruthy();
  });

  it("warns before ending the current secret at once, and says that a failure is not a confirmation", async () => {
    fetchMock.mockImplementation(async (_input: RequestInfo | URL, init?: RequestInit) =>
      init?.method === "POST"
        ? jsonResponse({ code: "KEY_GRANT_DENIED", message: "beyond your grants" }, 403)
        : jsonResponse({ keys: [makeKey()] }),
    );
    globalThis.fetch = fetchMock;

    await renderKeys();
    const user = userEvent.setup();
    await screen.findByText("studio-key");
    await user.click(
      screen.getByRole("button", { name: "Rotate the secret of studio-key" }),
    );
    expect(screen.queryByText(/loses access at once/)).toBeNull();
    await user.click(screen.getByRole("button", { name: "No time: it ends now" }));
    expect(screen.getByText(/loses access at once/)).toBeTruthy();
    await user.click(screen.getByRole("button", { name: "Rotate secret" }));

    expect((await screen.findByRole("alert")).textContent).toContain("beyond your grants");
    const call = fetchMock.mock.calls.find(([, init]) => init?.method === "POST");
    expect(JSON.parse(String(call?.[1]?.body))).toEqual({ graceSeconds: 0 });
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});

describe("ApiKeys scopes", () => {
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("does not create a key with an empty scope or with one that matches no app", async () => {
    fetchMock.mockImplementation(async () => jsonResponse({ keys: [makeKey()] }));
    globalThis.fetch = fetchMock;
    await renderKeys();
    const user = userEvent.setup();
    await user.click(await screen.findByRole("button", { name: "New key" }));
    await user.type(screen.getByLabelText("Name"), "deployer");
    const create = screen.getByRole<HTMLButtonElement>("button", { name: "Create" });
    expect(create.disabled).toBe(false);
    for (const [label, wrong, required, invalid] of [
      [
        "Namespaces (CSV)",
        "acme",
        "Enter at least one namespace. To give access to all of them, write *.",
        "acme is not a namespace. Use @scope, or * for all.",
      ],
      [
        "Workers (CSV, suffix glob)",
        "@acme",
        "Enter at least one worker. To give access to all of them, write *.",
        "@acme matches no app name. Use the name, its start followed by *, or only * for all.",
      ],
    ]) {
      const field = screen.getByLabelText(label);
      const described = () =>
        document.getElementById(field.getAttribute("aria-describedby") ?? "")?.textContent;
      await user.clear(field);
      expect(described()).toBe(required);
      expect(create.disabled).toBe(true);
      await user.type(field, wrong);
      expect(described()).toBe(invalid);
      expect(create.disabled).toBe(true);
      await user.clear(field);
      await user.type(field, "*");
      expect(described()).toBeUndefined();
      expect(create.disabled).toBe(false);
    }
    expect(fetchMock.mock.calls.some(([, init]) => init?.method === "POST")).toBe(false);
  });
});

describe("ApiKeys hosts", () => {
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it.each([
    ["pt-BR", "Sem lista", "Nenhum host novo"],
    ["en-US", "No list", "No new host"],
    ["es-ES", "Sin lista", "Ningún host nuevo"],
  ] as const)(
    "tells an absent list, an empty one and a filled one apart in %s",
    async (locale, absent, empty) => {
      fetchMock.mockResolvedValue(
        jsonResponse({
          keys: [
            makeKey({ hosts: null, id: 1, name: "without-list" }),
            makeKey({ hosts: [], id: 2, name: "empty-list" }),
            makeKey({
              hosts: ["loja.test", "*.loja.test"],
              id: 3,
              name: "with-list",
            }),
          ],
        }),
      );
      globalThis.fetch = fetchMock;
      await renderKeys(rootPrincipal, locale);

      // Permissions are hidden by default: name, key, workers, hosts.
      const hostsOf = (name: string) =>
        screen.getByText(name).closest("tr")!.querySelector("td:nth-child(4)")
          ?.textContent;
      await screen.findByText("without-list");
      expect(hostsOf("without-list")).toBe(absent);
      expect(hostsOf("empty-list")).toBe(empty);
      expect(hostsOf("with-list")).toBe("loja.test, *.loja.test");
    },
  );

  it.each([
    ["", undefined],
    [" loja.test , *.loja.test,", ["loja.test", "*.loja.test"]],
  ] as const)("sends the hosts field %j as %j", async (typed, expected) => {
    fetchMock.mockImplementation(async (_url, init) =>
      init?.method === "POST"
        ? jsonResponse({ key: makeKey(), rawKey: "fixture-secret" }, 201)
        : jsonResponse({ keys: [] }),
    );
    globalThis.fetch = fetchMock;
    await renderKeys(rootPrincipal, "pt-BR");
    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "Nova chave" }));
    await user.type(screen.getByLabelText("Nome"), "ci");
    if (typed) {
      await user.type(screen.getByLabelText("Hosts (CSV, opcional)"), typed);
    }
    await user.click(screen.getByRole("button", { name: "Criar" }));

    const post = fetchMock.mock.calls.find(
      ([, init]) => init?.method === "POST",
    )!;
    const body = JSON.parse(String(post[1]?.body));
    expect(body.hosts).toEqual(expected);
    // Blank is the absence of a list, never an empty one.
    expect("hosts" in body).toBe(expected !== undefined);
  });
});

describe("ApiKeys search", () => {
  afterEach(() => {
    cleanup();
    fetchMock.mockReset();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
  });

  it("filters by name, prefix, namespaces or workers case-insensitively, clears to everything, and shows the empty text when nothing matches", async () => {
    const keys = [
      makeKey({
        id: 1,
        keyPrefix: "egk_bill",
        name: "billing-sync",
        namespaces: ["billing"],
        workers: ["billing-api"],
      }),
      makeKey({
        id: 2,
        keyPrefix: "egk_ci",
        name: "ci-runner",
        namespaces: ["ci"],
        workers: ["ci-pipeline"],
      }),
      makeKey({
        id: 3,
        keyPrefix: "egk_studio",
        name: "studio-key",
        namespaces: ["*"],
        workers: ["*"],
      }),
    ];
    fetchMock.mockResolvedValue(jsonResponse({ keys }));
    globalThis.fetch = fetchMock;
    await renderKeys();

    const table = screen.getByRole("table");
    // The search box sits at the top of the content, before the grid.
    const search = screen.getByRole("textbox", { name: "Search API keys" });
    expect(search.compareDocumentPosition(table)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    );
    const user = userEvent.setup();

    // Case-insensitive and trimmed: uppercase and surrounding whitespace
    // still match the name, prefix, namespace and worker fields.
    await user.type(search, "  BILLING ");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
    expect(within(table).getByText("billing-sync")).toBeTruthy();
    expect(within(table).queryByText("ci-runner")).toBeNull();
    expect(within(table).queryByText("studio-key")).toBeNull();

    // Clearing restores every key.
    await user.clear(search);
    expect(within(table).getAllByRole("row")).toHaveLength(4);
    expect(within(table).getByText("ci-runner")).toBeTruthy();
    expect(within(table).getByText("studio-key")).toBeTruthy();

    // A term with no match empties the grid with the specific search text.
    await user.type(search, "no-such-key");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
    expect(within(table).queryByText("billing-sync")).toBeNull();
    expect(
      screen.getByText("No API keys match the search.", { exact: false }),
    ).toBeTruthy();
    // The original empty message only appears without a search term: clear
    // the field and the zero-keys text comes back (same empty list, no term).
    await user.clear(search);
    expect(within(table).getAllByRole("row")).toHaveLength(4);
    expect(
      screen.queryByText("No API keys match the search."),
    ).toBeNull();
  });

  it("finds a key by the name or the code of a permission (EDG-221)", async () => {
    const keys = [
      makeKey({ id: 1, name: "alpha-key", permissions: ["workers:install"] }),
      makeKey({ id: 2, name: "beta-key", permissions: ["workers:read"] }),
    ];
    fetchMock.mockResolvedValue(jsonResponse({ keys }));
    globalThis.fetch = fetchMock;
    await renderKeys();
    const table = screen.getByRole("table");
    const search = screen.getByRole("textbox", { name: "Search API keys" });
    const user = userEvent.setup();

    // The full name of the permission finds the key, even with the
    // permissions column hidden: the search reads the data, not the screen.
    await user.type(search, "Publish applications");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
    expect(within(table).getByText("alpha-key")).toBeTruthy();
    expect(within(table).queryByText("beta-key")).toBeNull();

    // The code finds it too.
    await user.clear(search);
    await user.type(search, "workers:read");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
    expect(within(table).getByText("beta-key")).toBeTruthy();
    expect(within(table).queryByText("alpha-key")).toBeNull();
  });
});

beforeAll(async () => {
  if (!("happyDOM" in globalThis)) {
    GlobalRegistrator.register({ url: "http://localhost/cpanel/" });
  }
  // The icon barrel mock is registered process-wide by the shared
  // ./bun-ui-mocks fixture (module scope, before this runs).
  const modules = await Promise.all([
    import("./api-keys"),
    import("./permission-badges"),
  ]);
  ApiKeys = modules[0].ApiKeys;
  PermissionBadges = modules[1].PermissionBadges;
});

afterAll(() => {
  HTMLElement.prototype.getBoundingClientRect = originalGetBoundingClientRect;
  globalThis.ResizeObserver = originalResizeObserver;
  if (originalGetAnimations) {
    Object.defineProperty(Element.prototype, "getAnimations", originalGetAnimations);
  } else {
    Reflect.deleteProperty(Element.prototype, "getAnimations");
  }
});
