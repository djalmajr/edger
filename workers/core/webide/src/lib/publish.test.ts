import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { LoadedProject, Project, ProjectChange } from "./projects";

/** What the project code uses of IndexedDB: one store, transactions in order, everything asynchronous. */
function fakeIndexedDb(rows: Map<string, Project>) {
  const later = (run: () => void) => void setTimeout(run, 0);
  const request = (result?: unknown) => {
    const pending: { onsuccess?: () => void; result: unknown } = { result };
    later(() => pending.onsuccess?.());
    return pending;
  };
  const db = {
    transaction() {
      const transaction = {
        objectStore: () => ({
          delete: (id: string) => request(rows.delete(id)),
          get: (id: string) => request(structuredClone(rows.get(id))),
          getAll: () => request(structuredClone([...rows.values()])),
          put: (row: Project) =>
            request(void rows.set(row.id, structuredClone(row))),
        }),
        oncomplete: undefined as (() => void) | undefined,
      };
      later(() => later(() => transaction.oncomplete?.()));
      return transaction;
    },
  };
  return { open: () => request(db) };
}
type Answer = { body?: unknown; status?: number } | Error;

const rows = new Map<string, Project>();
let projects: typeof import("./projects");
let publish: typeof import("./publish");
/** The packages sent to EdgeR, each one waiting for its answer. */
let sent: Array<{ answer(value: Answer): void; body: Blob }>;

beforeEach(async () => {
  rows.clear();
  sent = [];
  vi.resetModules();
  vi.stubGlobal("indexedDB", fakeIndexedDb(rows));
  vi.stubGlobal("document", { baseURI: "http://edger.test/webide/" });
  vi.stubGlobal("sessionStorage", { getItem: () => "key" });
  vi.stubGlobal("localStorage", { removeItem: () => undefined });
  vi.stubGlobal(
    "fetch",
    (_url: URL, { body }: { body: Blob }) =>
      new Promise((resolve, reject) =>
        sent.push({
          answer: (value) =>
            value instanceof Error
              ? reject(value)
              : resolve(
                  new Response(JSON.stringify(value.body ?? {}), {
                    status: value.status ?? 201,
                  }),
                ),
          body,
        }),
      ),
  );
  projects = await import("./projects");
  publish = await import("./publish");
});
afterEach(() => vi.unstubAllGlobals());

async function newProject(name = "app"): Promise<Project> {
  const project = projects.createProject("StaticSpa", name);
  await projects.saveProject(project);
  return project;
}

/** An open workbench: the project on the screen, changed by the person and by the records. */
async function openProject(id: string) {
  const loaded = (await projects.loadProject(id)) as LoadedProject;
  const screen = { close: () => {}, project: loaded.project };
  const apply = (change: ProjectChange) => {
    screen.project = change(screen.project);
  };
  screen.close = projects.followProject(loaded, apply);
  return { ...screen, apply, get project() { return screen.project; } };
}

const statuses = () =>
  publish.getPublication()?.steps.map(({ status }) => status);
const messages = (project?: Project) =>
  project?.logs.map(({ message }) => message);

describe("publishProject", () => {
  for (const [end, answer] of [
    ["succeeds", {}],
    ["is refused", { body: { message: "refused" }, status: 422 }],
    ["loses the network", new TypeError("Failed to fetch")],
  ] as Array<[string, Answer]>) {
    it(`keeps what changed on the screen and in the browser when it ${end}`, async () => {
      const { id } = await newProject();
      const screen = await openProject(id);
      const running = publish.publishProject(screen.project, {
        preserveLogs: true,
      });
      screen.apply((current) => ({
        ...current,
        files: {
          "index.html": "written meanwhile",
          "manifest.yaml": current.files["manifest.yaml"],
          "new.js": "",
        },
        folders: ["assets"],
        settings: { editor: { tabSize: 4 } },
      }));
      await projects.saveProject({ ...screen.project });
      await vi.waitFor(() => expect(sent).toHaveLength(1));
      sent[0].answer(answer);
      await running;

      for (const project of [screen.project, rows.get(id)!]) {
        expect(project.files["index.html"]).toBe("written meanwhile");
        expect(project.files["new.js"]).toBe("");
        expect(project.folders).toEqual(["assets"]);
        expect(project.settings).toEqual({ editor: { tabSize: 4 } });
        expect(project.deployments).toHaveLength(1);
      }
      expect(await sent[0].body.text()).toContain("Hello from EdgeR");
      expect(await sent[0].body.text()).not.toContain("written meanwhile");
    });
  }

  it("records a success once, with name, version and Preview", async () => {
    const { id } = await newProject();
    const screen = await openProject(id);
    const running = publish.publishProject(screen.project, {
      preserveLogs: true,
    });
    sent[0].answer({ body: { worker: "app" } });
    await running;
    for (const project of [screen.project, rows.get(id)!]) {
      expect(project).toMatchObject({
        deployments: [{ status: "Succeeded", previewUrl: "/app@1.0.0" }],
        name: "app",
        previewUrl: "/app@1.0.0",
        version: "1.0.0",
      });
      expect(messages(project)).toHaveLength(4);
    }
    expect(statuses()).toEqual(Array(7).fill("done"));
  });

  it("records a failure and keeps the Preview before it", async () => {
    const { id } = await newProject();
    const screen = await openProject(id);
    const first = publish.publishProject(screen.project, {
      preserveLogs: true,
    });
    sent[0].answer({});
    await first;
    const second = publish.publishProject(screen.project, {
      preserveLogs: true,
    });
    sent[1].answer({ body: "not an object", status: 503 });
    await second;
    const saved = rows.get(id)!;
    expect(saved.previewUrl).toBe("/app@1.0.0");
    expect(saved.deployments).toMatchObject([
      { message: "Deploy failed (503)", status: "Failed" },
      { status: "Succeeded" },
    ]);
    expect(saved.logs.at(-1)).toMatchObject({
      level: "error",
      message: "Deploy failed (503)",
      source: "DEPLOY",
    });
    expect(statuses()).toEqual([
      "done",
      "done",
      "failed",
      ...Array(4).fill("pending"),
    ]);
  });

  it("shows a failure of the validation after a success", async () => {
    const { id } = await newProject();
    const screen = await openProject(id);
    const first = publish.publishProject(screen.project, {
      preserveLogs: true,
    });
    sent[0].answer({});
    await first;
    screen.apply((current) => ({ ...current, files: {} }));
    await publish.publishProject(screen.project, { preserveLogs: true });
    expect(sent).toHaveLength(1);
    expect(statuses()).toEqual(["failed", ...Array(6).fill("pending")]);
    expect(rows.get(id)!.deployments[0]).toMatchObject({
      message: "manifest.yaml is required",
      status: "Failed",
    });
  });

  it("refuses a second publication until the first ends", async () => {
    const one = await newProject("one");
    const two = await newProject("two");
    const running = publish.publishProject(one, { preserveLogs: true });
    expect(publish.publishProject(one, { preserveLogs: true })).toBeNull();
    expect(publish.publishProject(two, { preserveLogs: true })).toBeNull();
    sent[0].answer({ status: 500 });
    await running;
    expect(sent).toHaveLength(1);
    const next = publish.publishProject(two, { preserveLogs: true });
    expect(next).not.toBeNull();
    sent[1].answer({});
    await next;
  });

  it("drops the older logs when it succeeds, not what is logged meanwhile", async () => {
    const { id } = await newProject();
    const running = publish.publishProject(rows.get(id)!, {
      preserveLogs: false,
    });
    const line = publish.logLine("VALIDATE", "success", "meanwhile");
    await projects.recordChange(id, (current) => ({
      ...current,
      logs: [...current.logs, line],
    }));
    sent[0].answer({});
    await running;
    expect(messages(rows.get(id))).toEqual([
      "Manifest and project files validated.",
      expect.stringMatching(/^Deterministic archive created/),
      "meanwhile",
      "Deployment completed. Preview now targets /app@1.0.0.",
    ]);
  });
});

describe("a failure without Preserve logs", () => {
  it("keeps the older logs", async () => {
    const { id } = await newProject();
    const running = publish.publishProject(rows.get(id)!, {
      preserveLogs: false,
    });
    sent[0].answer({ status: 500 });
    await running;
    expect(messages(rows.get(id))).toHaveLength(4);
    expect(messages(rows.get(id))![0]).toBe("Created app from StaticSpa.");
  });
});

describe("the project of a publication", () => {
  it("gets the result while another one is open, and once when it opens again", async () => {
    const one = await newProject("one");
    const two = await newProject("two");
    const first = await openProject(one.id);
    const running = publish.publishProject(first.project, {
      preserveLogs: true,
    });
    first.close();
    const second = await openProject(two.id);
    const before = structuredClone(rows.get(two.id));
    // Read before the result is recorded, shown after it.
    const early = (await projects.loadProject(one.id)) as LoadedProject;
    sent[0].answer({});
    await running;

    expect(second.project.deployments).toEqual([]);
    expect(rows.get(two.id)).toEqual(before);
    expect(rows.get(one.id)!.previewUrl).toBe("/one@1.0.0");
    // A change of its own does not bring the ones of the other project.
    await projects.recordChange(two.id, (current) => ({
      ...current,
      logs: [],
    }));
    expect(second.project.logs).toEqual([]);
    expect(second.project.deployments).toEqual([]);

    let shown = early.project;
    const apply = (change: ProjectChange) => {
      shown = change(shown);
    };
    projects.followProject(early, apply)();
    projects.followProject(early, apply);
    expect(shown.deployments).toHaveLength(1);
    expect((await openProject(one.id)).project.deployments).toHaveLength(1);
  });

  it("stays deleted when it was deleted meanwhile", async () => {
    const { id } = await newProject();
    const running = publish.publishProject(rows.get(id)!, {
      preserveLogs: true,
    });
    await projects.deleteProject(id);
    sent[0].answer({});
    await running;
    expect(rows.size).toBe(0);
  });
});

describe("saveProject", () => {
  it("stores the project as it was at the call, and the last call wins", async () => {
    const project = await newProject();
    const old = projects.saveProject(project);
    project.files["index.html"] = "new";
    const last = projects.saveProject(project);
    project.files["index.html"] = "not saved";
    await Promise.all([old, last]);
    expect(rows.get(project.id)!.files["index.html"]).toBe("new");
  });
});
