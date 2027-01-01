import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { LoadedProject, Project, ProjectChange } from "./projects";

/** What the project code uses of IndexedDB: one store, transactions in order, everything asynchronous. */
function fakeIndexedDb(rows: Map<string, Project>, fails: () => boolean) {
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
          put: (row: Project) => {
            if (fails()) transaction.error = new Error("The disk is full");
            else rows.set(row.id, structuredClone(row));
            return request();
          },
        }),
        error: null as Error | null,
        onabort: undefined as (() => void) | undefined,
        oncomplete: undefined as (() => void) | undefined,
      };
      later(() =>
        later(() =>
          transaction.error
            ? transaction.onabort?.()
            : transaction.oncomplete?.(),
        ),
      );
      return transaction;
    },
  };
  return { open: () => request(db) };
}
type Answer = { body?: unknown; status?: number } | Error;

/** What EdgeR answers to an install, in part. */
const INSTALLED = { name: "app", origin: "user", version: "1.0.0" };

const rows = new Map<string, Project>();
/** How many of the next writes fail. */
let failingWrites = 0;
let projects: typeof import("./projects");
let publish: typeof import("./publish");
/** The packages sent to EdgeR, each one waiting for its answer. */
let sent: Array<{
  answer(value: Answer): void;
  body: Blob;
  respond(response: Response): void;
  signal: AbortSignal;
}>;

beforeEach(async () => {
  rows.clear();
  sent = [];
  failingWrites = 0;
  vi.resetModules();
  vi.stubGlobal(
    "indexedDB",
    fakeIndexedDb(rows, () => failingWrites > 0 && Boolean(failingWrites--)),
  );
  vi.stubGlobal("document", { baseURI: "http://edger.test/webide/" });
  vi.stubGlobal("sessionStorage", { getItem: () => "key" });
  vi.stubGlobal("localStorage", { removeItem: () => undefined });
  vi.stubGlobal(
    "fetch",
    (_url: URL, { body, signal }: { body: Blob; signal: AbortSignal }) =>
      new Promise((resolve, reject) =>
        sent.push({
          answer: (value) =>
            value instanceof Error
              ? reject(value)
              : resolve(
                  new Response(JSON.stringify(value.body ?? INSTALLED), {
                    status: value.status ?? 201,
                  }),
                ),
          body,
          respond: resolve,
          signal,
        }),
      ),
  );
  projects = await import("./projects");
  publish = await import("./publish");
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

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
    sent[0].answer({ body: INSTALLED });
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
    sent[0].answer({ body: { ...INSTALLED, name: "one" } });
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

describe("an answer that takes long", () => {
  const MINUTE = 60_000;
  const NO_ANSWER =
    /^No answer .*10 minutes.*may have been installed.*Applications in the console before deploying again/;

  /** A publication on a simulated clock, with its package sent. */
  async function waitForAnswer() {
    const project = await newProject();
    const other = await newProject("other");
    vi.useFakeTimers();
    const running = publish.publishProject(project, { preserveLogs: true })!;
    return { id: project.id, other, running };
  }

  async function expectNoAnswer(id: string) {
    expect(publish.getPublication()?.outcome).toMatchObject({
      message: expect.stringMatching(NO_ANSWER),
      ok: false,
    });
    expect(rows.get(id)!.deployments).toMatchObject([
      { message: expect.stringMatching(NO_ANSWER), status: "Failed" },
    ]);
    expect(rows.get(id)!.logs.at(-1)).toMatchObject({
      level: "error",
      message: expect.stringMatching(NO_ANSWER),
    });
  }

  it("is a success until just before the deadline", async () => {
    const { id, running } = await waitForAnswer();
    await vi.advanceTimersByTimeAsync(10 * MINUTE - 1);
    expect(publish.getPublication()?.outcome).toBeNull();
    sent[0].answer({});
    await vi.advanceTimersByTimeAsync(1000);
    await running;
    // The deadline that passes later changes nothing.
    await vi.advanceTimersByTimeAsync(20 * MINUTE);
    expect(rows.get(id)!.deployments).toMatchObject([{ status: "Succeeded" }]);
    expect(publish.getPublication()?.outcome?.ok).toBe(true);
    expect(sent[0].signal.aborted).toBe(false);
  });

  it("ends as a failure at the deadline, frees the lock and ignores what comes later", async () => {
    const { id, other, running } = await waitForAnswer();
    await vi.advanceTimersByTimeAsync(10 * MINUTE + 1000);
    await running;
    await expectNoAnswer(id);
    expect(sent[0].signal.aborted).toBe(true);
    const before = structuredClone(rows.get(id));

    const next = publish.publishProject(other, { preserveLogs: true });
    expect(next).not.toBeNull();
    sent[0].answer({});
    await vi.advanceTimersByTimeAsync(1000);
    expect(rows.get(id)).toEqual(before);
    expect(publish.getPublication()).toMatchObject({
      outcome: null,
      projectId: other.id,
    });
    sent[1].answer({});
    await vi.advanceTimersByTimeAsync(1000);
    await next;
  });

  it("has the same deadline when only the body never ends", async () => {
    const { id, running } = await waitForAnswer();
    sent[0].respond(new Response(new ReadableStream(), { status: 201 }));
    await vi.advanceTimersByTimeAsync(10 * MINUTE - 1);
    expect(publish.getPublication()?.outcome).toBeNull();
    await vi.advanceTimersByTimeAsync(1000);
    await running;
    await expectNoAnswer(id);
  });

  it("says so only then, not after a refusal or a network failure", async () => {
    const { id, running } = await waitForAnswer();
    sent[0].answer({ body: { message: "refused" }, status: 422 });
    await vi.advanceTimersByTimeAsync(1000);
    await running;
    const second = publish.publishProject(rows.get(id)!, {
      preserveLogs: true,
    });
    sent[1].answer(new TypeError("Failed to fetch"));
    await vi.advanceTimersByTimeAsync(20 * MINUTE);
    await second;
    expect(rows.get(id)!.deployments.map(({ message }) => message)).toEqual([
      "Failed to fetch",
      "refused",
    ]);
  });
});

describe("a success over a project that changed meanwhile", () => {
  it("keeps the name given in the dashboard and adds the rest", async () => {
    const { id } = await newProject();
    const running = publish.publishProject(rows.get(id)!, {
      preserveLogs: true,
    });
    await projects.recordChange(id, (current) => ({
      ...current,
      name: "renamed",
    }));
    sent[0].answer({});
    await running;
    expect(rows.get(id)).toMatchObject({
      name: "renamed",
      previewUrl: "/app@1.0.0",
      version: "1.0.0",
    });
  });

  it("takes the name and version of the manifest that was published", async () => {
    const project = await newProject();
    const running = publish.publishProject(
      {
        ...project,
        files: {
          "index.html": "",
          "manifest.yaml": 'name: other\nversion: "2.0.0"\nentrypoint: index.html\n',
        },
      },
      { preserveLogs: true },
    );
    sent[0].answer({ body: { name: "other", version: "2.0.0" } });
    await running;
    expect(rows.get(project.id)).toMatchObject({
      name: "other",
      previewUrl: "/other@2.0.0",
      version: "2.0.0",
    });
  });

  it("drops only the older logs, also when the browser had fewer of them", async () => {
    const { id } = await newProject();
    const screen = await openProject(id);
    failingWrites = 1;
    const lost = publish.logLine("VALIDATE", "success", "not stored");
    await projects
      .recordChange(id, (current) => ({
        ...current,
        logs: [...current.logs, lost],
      }))
      .catch(() => undefined);
    const running = publish.publishProject(screen.project, {
      preserveLogs: false,
    });
    sent[0].answer({});
    await running;
    for (const project of [screen.project, rows.get(id)!])
      expect(messages(project)).toEqual([
        "Manifest and project files validated.",
        expect.stringMatching(/^Deterministic archive created/),
        "Deployment completed. Preview now targets /app@1.0.0.",
      ]);
  });
});

describe("a write that fails", () => {
  it("tells its caller and does not stop the next ones", async () => {
    const project = await newProject();
    failingWrites = 1;
    const failed = projects.saveProject({ ...project, name: "first" });
    const next = projects.saveProject({ ...project, name: "second" });
    await expect(failed).rejects.toThrow("The disk is full");
    await next;
    expect(rows.get(project.id)!.name).toBe("second");
    expect(await projects.loadProjects()).toHaveLength(1);
  });

  for (const [end, answer, outcome] of [
    ["succeeds", {}, { message: "The disk is full", ok: true }],
    ["fails", { status: 500 }, { message: "Deploy failed (500)", ok: false }],
  ] as const)
    it(`frees the lock when the publication ${end}, and shows the error`, async () => {
      const project = await newProject();
      failingWrites = Infinity;
      const running = publish.publishProject(project, { preserveLogs: true });
      sent[0].answer(answer);
      await running;
      expect(publish.getPublication()?.outcome).toEqual(outcome);
      failingWrites = 0;
      const next = publish.publishProject(project, { preserveLogs: true });
      expect(next).not.toBeNull();
      sent[1].answer({});
      await next;
      expect(rows.get(project.id)!.deployments).toHaveLength(1);
    });
});

describe("a good status without the answer of an installation", () => {
  const json = (body: unknown) => () => new Response(JSON.stringify(body));
  for (const [what, status, response] of [
    ["the HTML of a proxy", 200, () => new Response("<h1>Sign in</h1>")],
    ["an empty body", 200, () => new Response("")],
    ["a body cut in the middle", 200, () => new Response('{"name":"app","version":"1.0')],
    ["another JSON", 200, json({ status: "ok" })],
    ["an empty object", 200, json({})],
    ["null", 200, json(null)],
    ["a list", 200, json([INSTALLED])],
    ["no version", 200, json({ name: "app" })],
    ["no name", 200, json({ version: "1.0.0" })],
    ["a version that is not a text", 200, json({ name: "app", version: 1 })],
    ["another app", 200, json({ name: "other", version: "1.0.1" })],
    ["another version", 200, json(INSTALLED)],
    ["the name without its case", 200, json({ name: "App", version: "1.0.1" })],
    ["no content", 204, () => new Response(null, { status: 204 })],
  ] as Array<[string, number, () => Response]>)
    it(`is a failure: ${what}`, async () => {
      const { id } = await newProject();
      const screen = await openProject(id);
      const first = publish.publishProject(screen.project, { preserveLogs: true });
      sent[0].answer({});
      await first;
      screen.apply((current) => ({
        ...current,
        files: {
          ...current.files,
          "manifest.yaml": current.files["manifest.yaml"].replace("1.0.0", "1.0.1"),
        },
      }));
      const second = publish.publishProject(screen.project, { preserveLogs: true });
      sent[1].respond(response());
      await second;

      const message = `The answer (${status}) is not the one of the installation of app@1.0.1. The version may have been installed: check Applications in the console before deploying again.`;
      expect(publish.getPublication()?.outcome).toEqual({ message, ok: false });
      expect(statuses()?.[2]).toBe("failed");
      for (const project of [screen.project, rows.get(id)!]) {
        expect(project.previewUrl).toBe("/app@1.0.0");
        expect(project.version).toBe("1.0.0");
        expect(project.deployments).toMatchObject([
          { message, status: "Failed" },
          { status: "Succeeded" },
        ]);
        expect(project.logs.at(-1)).toMatchObject({ level: "error", message, source: "DEPLOY" });
      }
    });

  it("is a success for the version latest", async () => {
    const project = await newProject();
    project.files["manifest.yaml"] = "name: app\nversion: latest\nentrypoint: index.html\n";
    const running = publish.publishProject(project, { preserveLogs: true });
    sent[0].answer({ body: { ...INSTALLED, version: "latest" } });
    await running;
    expect(publish.getPublication()?.outcome).toEqual({ message: "Deployed app@latest", ok: true });
  });

  it("is a success with 200 and the JSON of an installation", async () => {
    const project = await newProject();
    const running = publish.publishProject(project, { preserveLogs: true });
    sent[0].answer({ status: 200 });
    await running;
    expect(publish.getPublication()?.outcome?.ok).toBe(true);
  });
});

describe("a version that EdgeR does not accept", () => {
  it("fails in the validation, and nothing is sent", async () => {
    const project = await newProject();
    project.files["manifest.yaml"] = "name: app\nversion: 1.0\nentrypoint: index.html\n";
    await publish.publishProject(project, { preserveLogs: true });
    expect(sent).toHaveLength(0);
    expect(statuses()).toEqual(["failed", ...Array(6).fill("pending")]);
    expect(rows.get(project.id)!.logs.at(-1)).toMatchObject({
      level: "error",
      message: expect.stringMatching(/^Manifest version "1\.0" is not accepted\. .*1\.0\.0-rc\.1, or latest\.$/),
    });
  });
});

describe("duplicateSavedProject", () => {
  it("copies the edit that was asked for just before", async () => {
    const { id } = await newProject();
    void projects.updateProject(id, (current) => ({
      ...current,
      files: { ...current.files, "index.html": "last edit" },
    }));
    await projects.duplicateSavedProject(id);
    const copy = [...rows.values()].find((project) => project.id !== id)!;
    expect(rows.size).toBe(2);
    expect(copy.name).toBe("app-copy");
    expect(copy.files["index.html"]).toBe("last edit");
    expect(copy.files["manifest.yaml"]).toContain("name: app-copy");
    expect(rows.get(id)!.name).toBe("app");
  });

  it("renames a copy whose name is on the line after the key", async () => {
    const project = await newProject();
    project.files["manifest.yaml"] =
      "name:\n\n  app\nversion: 1.0.0\nentrypoint: index.html\n";
    await projects.saveProject(project);
    await projects.duplicateSavedProject(project.id);
    const copy = [...rows.values()].find(({ id }) => id !== project.id)!;
    expect(copy.files["manifest.yaml"]).toBe(
      "name: app-copy\n\nversion: 1.0.0\nentrypoint: index.html\n",
    );
  });

  it("says that the project was deleted meanwhile, and creates nothing", async () => {
    const { id } = await newProject();
    void projects.deleteProject(id);
    await expect(projects.duplicateSavedProject(id)).rejects.toThrow(
      "This project is no longer in this browser.",
    );
    expect(rows.size).toBe(0);
  });
});
