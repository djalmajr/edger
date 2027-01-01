import { ensureConsoleUsersDom } from "./console-users.dom";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";

const { cleanup, render, screen, within } = await import("@testing-library/react");
const { default: userEvent } = await import("@testing-library/user-event");
const { QueryClient, QueryClientProvider } = await import("@tanstack/react-query");
const { TooltipProvider } = await import("@edger/ui/components/ui/tooltip");
const { I18nProvider } = await import("../lib/i18n");
const { AppData } = await import("./app-data");

const originalFetch = globalThis.fetch;
/** `METHOD path?query body` of each write. */
let writes: string[] = [];
/** The path of each read, so a test can count how often the Data card read. */
let reads: string[] = [];

type Answers = Record<
  string,
  { body: unknown | (() => unknown); status?: number }
>;

/** Answers each read by its `METHOD path`, without the query string. */
function serve(answers: Answers) {
  globalThis.fetch = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    const method = init?.method ?? "GET";
    const path = String(url).replace(/^https?:\/\/[^/]+/, "").split("?")[0];
    const key = `${method} ${path}`;
    if (method === "GET") reads.push(path);
    else writes.push(`${key} ${init?.body ?? ""}`.trim());
    const answer = answers[key];
    if (answer === undefined)
      return Response.json({ message: `no answer for ${key}` }, { status: 500 });
    const body = await (typeof answer.body === "function"
      ? answer.body()
      : answer.body);
    return Response.json(body, { status: answer.status ?? 200 });
  }) as typeof fetch;
}

const worker = (version: string, status = "enabled"): unknown => ({
  kind: "fetch",
  name: "shop",
  origin: "user",
  status,
  version,
});

/** The runtime data of one app with these versions, for this principal. */
function runtimeFor(principal: unknown, workers: unknown[] = [worker("1.0.0")]) {
  return {
    metricsStats: null,
    principal,
    workerErrors: {},
    workers,
  } as never;
}

function show(data: unknown, props: Record<string, unknown> = {}) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <I18nProvider>
        <TooltipProvider>
          <AppData apiKey="k" app="shop" data={data as never} {...props} />
        </TooltipProvider>
      </I18nProvider>
    </QueryClientProvider>,
  );
}

const root = { isRoot: true, name: "root", role: "admin" };
const operator = (...permissions: string[]) => ({
  isRoot: false,
  permissions,
  role: "operator",
});

/** The Data card exists only for root; these variables and secrets are empty. */
const ONLY_READS = {
  "GET /api/admin/workers/shop/data": { body: { bytes: 0, lastCopyAt: null, stores: [], version: "1.0.0" } },
  "GET /api/admin/workers/shop/env": { body: { variables: [] } },
  "GET /api/admin/workers/shop/secrets": { body: [] },
};

const button = (name: string | RegExp) => screen.getByRole("button", { name });
/** The card whose title is this text; a card of this ui kit is a plain div. */
function card(title: string): HTMLElement {
  return screen
    .getByText(title, { selector: '[data-slot="card-title"]' })
    .closest('[data-slot="card"]')!;
}
const hasCard = (title: string) =>
  screen.queryByText(title, { selector: '[data-slot="card-title"]' }) !== null;

beforeAll(() => {
  ensureConsoleUsersDom();
  localStorage.setItem("edger.cpanel.locale", "en-US");
});
afterEach(() => {
  cleanup();
  writes = [];
  reads = [];
});
/** How many times the Data card read its one route. */
const dataReads = () =>
  reads.filter((path) => path === "/api/admin/workers/shop/data").length;
afterAll(() => {
  globalThis.fetch = originalFetch;
});

describe("the Data and secrets tab", () => {
  it("shows the three cards to root, with what the app keeps", async () => {
    serve({
      ...ONLY_READS,
      "GET /api/admin/workers/shop/data": {
        body: {
          bytes: 2048,
          lastCopyAt: Date.UTC(2026, 11, 24, 10, 30),
          stores: [
            { kind: "d1", name: "main" },
            { kind: "kv", name: "cache" },
            { kind: "r2", name: "media" },
            { kind: "queue", name: "jobs" },
            { kind: "durable_object", name: "Counter" },
            { kind: "turbo", name: "future" },
          ],
          version: "1.0.0",
        },
      },
    });
    show(runtimeFor(root));
    await screen.findByText("future");
    expect(within(card("Data")).getByText(/^2\.0 KB in all\./)).toBeTruthy();
    expect(within(card("Data")).getByText(/Last copy: 12\/24/)).toBeTruthy();
    // The known kinds have a name of their own; an unknown one says what
    // the server said, so a newer EdgeR is not a blank.
    const types = within(card("Data"))
      .getAllByRole("row")
      .slice(1)
      .map((row) => row.querySelector("td")?.textContent);
    expect(types).toEqual([
      "Database (D1)",
      "Key and value (KV)",
      "Files (R2)",
      "Queue",
      "Objects (Durable Objects)",
      "turbo",
    ]);
    expect(screen.getByText("Of 1.0.0, the one that answers the visits.")).toBeTruthy();
    expect(screen.getByText("This app has no secrets.")).toBeTruthy();
    // The one read of the folder: the server reads the whole directory, so
    // the card opens without an interval and reads it exactly once.
    expect(dataReads()).toBe(1);
  });

  it("hides the whole Data card when the installation does not run workerd", async () => {
    serve({
      ...ONLY_READS,
      "GET /api/admin/workers/shop/data": {
        body: { message: "this installation does not run apps on workerd" },
        status: 503,
      },
    });
    show(runtimeFor(root));
    await screen.findByText("This app has no secrets.");
    expect(hasCard("Data")).toBe(false);
    // The other cards work: only this one was closed.
    expect(card("Variables")).toBeTruthy();
  });

  it("says the other reason and keeps the card when the read fails another way", async () => {
    serve({
      ...ONLY_READS,
      "GET /api/admin/workers/shop/data": {
        body: { message: "the data folder cannot be read" },
        status: 500,
      },
    });
    show(runtimeFor(root));
    await screen.findByText(
      "The data could not be read: the data folder cannot be read",
    );
    expect(hasCard("Data")).toBe(true);
  });

  it("says that the app keeps no data, and offers no copy", async () => {
    serve(ONLY_READS);
    show(runtimeFor(root));
    await screen.findByText("This app keeps no data.");
    expect(screen.queryByRole("button", { name: "Copy now" })).toBeNull();
  });

  it("copies on demand, once, and says where the copy is", async () => {
    let copiedAt: number | null = null;
    const data = () => ({
      body: () => ({
        bytes: 2048,
        lastCopyAt: copiedAt,
        stores: [{ kind: "d1", name: "main" }],
        version: "1.0.0",
      }),
    });
    let release: () => void = () => {};
    serve({
      ...ONLY_READS,
      "GET /api/admin/workers/shop/data": data(),
      "POST /api/admin/workers/shop/data/backup": {
        // The server takes its time: the answer only leaves when released.
        body: () => {
          copiedAt = Date.now();
          return new Promise((resolve) => {
            release = () =>
              resolve({
                backup: { bytes: 2048, durationMs: 12, name: "copy-of-1.0.0" },
              });
          });
        },
      },
    });
    show(runtimeFor(root));
    await screen.findByRole("button", { name: "Copy now" });
    expect(within(card("Data")).getByText(/No copy yet\./)).toBeTruthy();
    const copy = button("Copy now");
    // While the copy runs, the button is off and takes no second click.
    await userEvent.click(copy);
    expect(screen.getByRole("button", { name: "Copying…" })).toBeTruthy();
    expect((copy as HTMLButtonElement).disabled).toBe(true);
    await userEvent.click(copy);
    expect(writes).toEqual(["POST /api/admin/workers/shop/data/backup"]);
    release();
    await screen.findByText("The copy is on the server: copy-of-1.0.0, 2.0 KB.");
    // The line below the title now knows the copy: the card read again,
    // once, and only because of the copy.
    await screen.findByText(/Last copy: today/);
    expect(dataReads()).toBe(2);
  });

  it("names the newest installed when no version answers, and nothing when none is", async () => {
    serve(ONLY_READS);
    show(runtimeFor(root, [worker("2.0.0", "disabled"), worker("1.0.0", "disabled")]));
    await screen.findByText(
      "Of 2.0.0. No version answers the visits now.",
    );
    cleanup();
    show(runtimeFor(root, []));
    await screen.findByText("No version is installed.");
  });

  it("closes the cards the credential may not read, each saying which one it needs", async () => {
    serve({});
    show(runtimeFor(operator("workers:read"), []));
    await screen.findByText('Needs "View application files" (files:read).');
    expect(screen.getByText('Needs "View secret names" (secrets:read).')).toBeTruthy();
    // Not root: the Data card is simply not there.
    expect(hasCard("Data")).toBe(false);
    // Nothing was read for the closed cards.
    expect(writes).toEqual([]);
  });

  it("opens the two readable cards and keeps the Data card away from an operator", async () => {
    serve(ONLY_READS);
    show(runtimeFor(operator("files:read", "secrets:read")));
    await screen.findByText("This app has no secrets.");
    expect(card("Variables")).toBeTruthy();
    expect(hasCard("Data")).toBe(false);
  });
});
