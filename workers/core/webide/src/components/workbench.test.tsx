import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Project } from "../lib/projects";

// The Preview must not go to the network.
GlobalRegistrator.register({
  settings: { disableIframePageLoading: true, handleDisabledFileLoadingAsSuccess: true },
  url: "http://localhost/webide/",
});
// happy-dom has no Web Animations API, which the scroll area reads.
Object.assign(Element.prototype, { getAnimations: () => [] });

const state = vi.hoisted(() => ({ project: undefined as unknown }));
// happy-dom has no IndexedDB.
vi.mock("../lib/projects", async (original) => ({
  ...(await original<typeof import("../lib/projects")>()),
  loadProject: async () => ({ project: state.project, seen: 0 }),
  saveProject: async () => undefined,
  updateProject: async () => undefined,
}));

const { act, cleanup, fireEvent, render, screen } = await import("@testing-library/react");
const { onlineManager, QueryClient, QueryClientProvider } = await import("@tanstack/react-query");
const { TooltipProvider } = await import("@edger/ui/components/ui/tooltip");
const { ThemeProvider } = await import("@edger/ui/lib/theme");
const { createProject } = await import("../lib/projects");
const { Workbench } = await import("./workbench");

const originalFetch = globalThis.fetch;
type Answer = () => Promise<Response>;
// The body of a real Response is read outside the simulated clock.
const json = (body: unknown, status = 200): Answer => async () =>
  ({ json: async () => body, ok: status < 400, status }) as Response;
const never: Answer = () => new Promise(() => {});
const down: Answer = () => Promise.reject(new TypeError("Failed to fetch"));
const session = (appsUrl: string | null) => json({ appsUrl, principal: { name: "root" } });
let answer: Answer;

const pass = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
const frame = () => screen.queryByTitle("Deployed project preview");
const address = () => frame()?.getAttribute("src");
const alerts = () => screen.queryAllByRole("alert").map((alert) => alert.textContent);
/** The live regions, without the ones of the drag and drop. */
const regions = () => screen.queryAllByRole("status").filter(({ id }) => !id.startsWith("DndLiveRegion"));
const statuses = () => regions().map((status) => status.textContent);
const tryAgain = () => screen.queryByRole("button", { name: "Try again" });
const button = (name: string | RegExp) => screen.getByRole("button", { name });

async function open(changes: Partial<Project> = {}) {
  state.project = { ...createProject("StaticSpa", "shop"), ...changes };
  render(
    <QueryClientProvider client={new QueryClient()}>
      <ThemeProvider>
        <TooltipProvider>
          <Workbench onHome={() => {}} projectId="1" />
        </TooltipProvider>
      </ThemeProvider>
    </QueryClientProvider>,
  );
  await pass(50);
}

beforeEach(() => {
  vi.useFakeTimers();
  answer = session(null);
  globalThis.fetch = vi.fn(() => answer()) as typeof fetch;
});
afterEach(() => {
  cleanup();
  localStorage.clear();
  vi.useRealTimers();
});
afterAll(async () => {
  globalThis.fetch = originalFetch;
  await GlobalRegistrator.unregister();
});

describe("the Preview and the address of the apps", () => {
  const deployed = { previewUrl: "/shop@1.0.0" };
  const APPS = "https://apps.example.com";
  const failed = (reason: string) => `The address of the apps could not be read. ${reason}`;

  it("says that it reads the address, and after 30 s that no answer came", async () => {
    answer = never;
    await open(deployed);
    expect(statuses()).toEqual(["Reading the address of the apps…"]);
    expect(tryAgain()).toBeNull();
    await pass(29_000);
    expect(alerts()).toEqual([]);
    await pass(1000);
    expect(alerts()).toEqual([failed("No answer from EdgeR after 30 seconds.")]);
    expect(frame()).toBeNull();

    // The button and its focus stay while it tries again.
    const retry = tryAgain()!;
    retry.focus();
    fireEvent.click(retry);
    await pass(50);
    expect(statuses()).toEqual(["Trying again…"]);
    expect(document.activeElement).toBe(retry);
    expect(frame()).toBeNull();
  });

  it.each([
    ["is out of reach", down, "Failed to fetch"],
    ["answers 503", json({}, 503), "Session failed (503)"],
    ["refuses the credential", json({}, 401), "Sign in to the console again."],
    ["is a proxy that answers 200", json({ status: "ok" }), "The answer did not come from EdgeR."],
  ])("says why when EdgeR %s, opens nothing, and reads again on request", async (_what, failure, reason) => {
    answer = failure;
    await open(deployed);
    await pass(5000);
    expect(alerts()).toEqual([failed(reason)]);
    expect(frame()).toBeNull();
    expect(button("Open preview").hasAttribute("disabled")).toBe(true);

    answer = session(APPS);
    fireEvent.click(tryAgain()!);
    await pass(50);
    expect(address()).toBe(`${APPS}/shop@1.0.0`);
    expect(alerts()).toEqual([]);
    expect(tryAgain()).toBeNull();
  });

  it("says that the network is out, and does not wait for it to come back", async () => {
    // What React Query learns from the browser; the request then fails.
    onlineManager.setOnline(false);
    try {
      answer = down;
      await open(deployed);
      await pass(5000);
      expect(alerts()).toEqual([failed("Failed to fetch")]);
      expect(tryAgain()).toBeTruthy();
      expect(frame()).toBeNull();
    } finally {
      onlineManager.setOnline(true);
    }
  });

  it.each([
    ["without an address", down],
    ["with the app open", session(APPS)],
  ])("asks again by itself when the network is back, %s", async (_what, first) => {
    answer = first;
    await open(deployed);
    try {
      onlineManager.setOnline(false);
      answer = down;
      if (frame()) fireEvent.click(button("Refresh preview"));
      await pass(5000);
      expect(alerts()).toEqual([failed("Failed to fetch")]);
      answer = session(APPS);
      onlineManager.setOnline(true);
      await pass(100);
      expect(alerts()).toEqual([]);
      expect(address()).toBe(`${APPS}/shop@1.0.0`);

      // A good address is not asked for again.
      const asked = vi.mocked(globalThis.fetch).mock.calls.length;
      onlineManager.setOnline(false);
      onlineManager.setOnline(true);
      await pass(100);
      expect(vi.mocked(globalThis.fetch).mock.calls).toHaveLength(asked);
    } finally {
      onlineManager.setOnline(true);
    }
  });

  it("keeps the app at the address that it knows when a new read fails, and says so", async () => {
    answer = session(APPS);
    await open(deployed);
    expect(address()).toBe(`${APPS}/shop@1.0.0`);
    expect(alerts()).toEqual([]);

    answer = down;
    fireEvent.click(button("Refresh preview"));
    await pass(5000);
    expect(alerts()).toEqual([failed("Failed to fetch")]);
    expect(address()).toBe(`${APPS}/shop@1.0.0`);

    answer = session(APPS);
    fireEvent.click(tryAgain()!);
    await pass(50);
    expect(alerts()).toEqual([]);
    expect(address()).toBe(`${APPS}/shop@1.0.0`);
  });

  it("asks for a deploy, and nothing else, when the project has none", async () => {
    answer = down;
    await open();
    await pass(5000);
    expect(screen.getByText("No deployment to preview")).toBeTruthy();
    expect(alerts()).toEqual([]);
  });
});

const field = () => screen.getByLabelText<HTMLInputElement>("Search project files");
const search = (text: string) => fireEvent.change(field(), { target: { value: text } });

describe("the search of the project", () => {
  const files = {
    "index.html": "<h1>Hello</h1>\n",
    "main.js": "// one\r\n// two\r\nconst hello = 3;\r\n",
    "manifest.yaml": 'name: shop\nversion: "1.0.0"\nentrypoint: index.html\n',
  };
  it("has the focus after a click on its icon, with what it has selected", async () => {
    await open({ files });
    fireEvent.click(button("Search"));
    expect(document.activeElement).toBe(field());
    search("hello");
    button("Search").focus();
    fireEvent.click(button("Search"));
    expect(document.activeElement).toBe(field());
    expect([field().selectionStart, field().selectionEnd]).toEqual([0, 5]);
  });

  it("says that it found nothing, only when it searched and found nothing", async () => {
    await open({ files });
    fireEvent.click(button("Search"));
    const [region] = regions();
    expect(region.textContent).toBe("");
    search("definitely-not-present");
    // The same element, so a screen reader announces the change.
    expect(regions()).toEqual([region]);
    expect(region.textContent).toBe("No results.");
    search("hello");
    expect(region.textContent).toBe("2 results in 2 files.");
    search("const");
    expect(region.textContent).toBe("1 result in 1 file.");
    fireEvent.click(button("Use regular expression"));
    search("[");
    expect(region.textContent).toBe("");
    expect(alerts()).toEqual(["Invalid regular expression"]);
  });

  it("says which of its buttons are on", async () => {
    await open({ files });
    fireEvent.click(button("Search"));
    for (const name of ["Match case", "Use regular expression"]) {
      const toggle = button(name);
      expect(toggle.getAttribute("aria-pressed")).toBe("false");
      fireEvent.click(toggle);
      expect(toggle.getAttribute("aria-pressed")).toBe("true");
      fireEvent.click(toggle);
      expect(toggle.getAttribute("aria-pressed")).toBe("false");
    }
  });

  it("marks what it found, with a little of the line before it", async () => {
    const line = `  ${"a".repeat(40)} hello, and hello again  `;
    await open({ files: { ...files, "main.js": line } });
    fireEvent.click(button("Search"));
    search("HELLO");
    const marks = Array.from(document.querySelectorAll("mark"));
    expect(marks.map((mark) => mark.textContent)).toEqual(["Hello", "hello", "hello"]);
    expect(marks[1].closest("button")?.textContent).toBe(`1…${"a".repeat(9)} hello, and hello again`);
    expect(marks[0].closest("button")?.textContent).toBe("1<h1>Hello</h1>");
  });

  it("counts every result, also the ones that the list leaves out", async () => {
    await open({ files: { ...files, "main.js": "hello\n".repeat(25) } });
    fireEvent.click(button("Search"));
    search("hello");
    expect(regions()[0].textContent).toBe("26 results in 2 files.");
    expect(document.querySelectorAll("mark")).toHaveLength(21);
    expect(screen.getByText("5 more in this file")).toBeTruthy();
    fireEvent.change(field(), { target: { value: "" } });
    expect(regions()[0].textContent).toBe("");
  });

  it("opens a result with the cursor where the text is", async () => {
    await open({ files });
    fireEvent.click(button("Search"));
    search("hello");
    fireEvent.click(button("3 const hello = 3;"));
    const editor = screen.getByLabelText<HTMLTextAreaElement>("main.js editor");
    expect(document.activeElement).toBe(editor);
    expect(editor.selectionStart).toBe(editor.value.indexOf("hello"));
    expect(editor.selectionEnd).toBe(editor.selectionStart);

    // The name of a file goes to its first result.
    fireEvent.click(screen.getAllByRole("button", { name: "index.html" })[0]);
    const page = screen.getByLabelText<HTMLTextAreaElement>("index.html editor");
    expect(document.activeElement).toBe(page);
    expect(page.selectionStart).toBe(4);
  });
});

describe("a number that stopped at its limit", () => {
  const files = (texts: Record<string, string>) => ({
    ...texts,
    "index.html": "",
    "manifest.yaml": 'name: shop\nversion: "1.0.0"\nentrypoint: index.html\n',
  });
  const count = (tab: RegExp) => button(tab).querySelector('[data-slot="badge"]')?.textContent;

  it("is said in the results of a file and of the project", async () => {
    const texts = Array.from({ length: 12 }, (_, at) => [`${at}.txt`, "word\n".repeat(at ? 300 : 199)]);
    await open({ files: files(Object.fromEntries(texts)) });
    fireEvent.click(button("Search"));
    search("word");
    expect(regions()[0].textContent).toBe("2000 results or more in 11 files or more.");
    expect(screen.getAllByText("180 or more in this file")).toHaveLength(9);
    expect(screen.getByText("179 more in this file")).toBeTruthy();
  });

  it("is said when the lines are too long for the expression", async () => {
    await open({ files: files({ "min.js": "a".repeat(6000) }) });
    fireEvent.click(button("Search"));
    fireEvent.click(button("Use regular expression"));
    search("9*");
    expect(regions()[0].textContent).toMatch(/^No results in the part that was searched\./);
  });

  it.each([[99, "99 problems", "99"], [150, "100 problems or more", "100+"]])(
    "is said for %i problems",
    async (lines, said, badge) => {
      await open({ files: files({ "a.js": ")\n".repeat(lines) }), openTabs: ["a.js"], selected: "a.js" });
      expect(button(said)).toBeTruthy();
      expect(count(/^problems/i)).toBe(badge);
    },
  );

  it("is said for the deployments and the terminal, and not for the logs", async () => {
    const at = "2026-12-26T12:00:00Z";
    const log = { at, level: "info", message: "m", source: "S" };
    await open({
      deployments: Array.from({ length: 50 }, () => ({ at, status: "Succeeded" as const })),
      logs: Array.from({ length: 120 }, () => log),
    });
    expect(count(/^deployments/i)).toBe("50+");
    expect(count(/^logs/i)).toBe("120");
    fireEvent.click(button(/^terminal/i));
    const field = screen.getByLabelText("Terminal command");
    for (let turn = 1; turn <= 60; turn += 1) {
      fireEvent.change(field, { target: { value: "files" } });
      fireEvent.submit(field.closest("form")!);
      if (turn === 49) expect(count(/^terminal/i)).toBe("98");
    }
    expect(count(/^terminal/i)).toBe("100+");
  });

  it("is not said for fewer deployments", async () => {
    await open({
      deployments: Array.from({ length: 49 }, () => ({ at: "2026-12-26T12:00:00Z", status: "Succeeded" as const })),
    });
    expect(count(/^deployments/i)).toBe("49");
  });
});

describe("Problems", () => {
  it("shows the version that a deploy would refuse", async () => {
    await open({
      files: { "index.html": "", "manifest.yaml": 'name: shop\nversion: "1.0"\nentrypoint: index.html\n' },
      openTabs: ["manifest.yaml"],
      selected: "manifest.yaml",
    });
    fireEvent.click(button("1 problem"));
    fireEvent.click(button(/^Ln 2: Manifest version "1\.0" is not accepted\. Use three numbers/));
    const editor = screen.getByLabelText<HTMLTextAreaElement>("manifest.yaml editor");
    expect(document.activeElement).toBe(editor);
    expect(editor.selectionStart).toBe(editor.value.indexOf('"1.0"'));
    expect(editor.selectionEnd).toBe(editor.selectionStart);
  });
});
