export type ProjectType =
  | "FetchHandler"
  | "RoutesTable"
  | "StaticSpa"
  | "React"
  | "Vue"
  | "Svelte"
  | "TanStackStart"
  | "NextJs";

export type ProjectLog = {
  at: string;
  level: string;
  message: string;
  source: string;
};
export type Deployment = {
  at: string;
  message?: string;
  previewUrl?: string;
  status: string;
  [key: string]: unknown;
};
export type Project = {
  createdAt: string;
  deployments: Deployment[];
  files: Record<string, string>;
  folders: string[];
  id: string;
  logs: ProjectLog[];
  name: string;
  openTabs?: string[];
  previewUrl: string;
  selected: string;
  settings: Record<string, unknown>;
  type: ProjectType;
  updatedAt: string;
  version: string;
};
/** Must keep everything it does not change: it also runs on a project edited meanwhile. */
export type ProjectChange = (project: Project) => Project;

export type Template = {
  category: "backend" | "frontend" | "fullstack";
  description: string;
  files?: Record<string, string>;
  name: string;
  runtime: string;
  supported: boolean;
};

export const templates: Record<ProjectType, Template> = {
  FetchHandler: {
    category: "backend",
    description: "Request handler with a persistent Deno process.",
    name: "Fetch Handler",
    runtime: "EdgeR · Deno",
    supported: true,
    files: {
      "manifest.yaml":
        'name: hello-webide\nversion: "1.0.0"\nentrypoint: index.ts\nkind: fetch\n',
      "index.ts":
        'export default {\n  fetch() {\n    return new Response("Hello from EdgeR");\n  },\n};\n',
    },
  },
  RoutesTable: {
    category: "backend",
    description: "Declarative routes with params and method maps.",
    name: "Routes Table",
    runtime: "EdgeR · Deno",
    supported: true,
    files: {
      "manifest.yaml":
        'name: routes-webide\nversion: "1.0.0"\nentrypoint: index.ts\nkind: routes\n',
      "index.ts":
        'export const routes = {\n  "/": () => new Response("Home"),\n  "/hello/:name": ({ params }) => new Response(`Hello ${params.name}`),\n};\n',
    },
  },
  StaticSpa: {
    category: "frontend",
    description: "Static application served directly by EdgeR.",
    name: "Static SPA",
    runtime: "EdgeR · Static",
    supported: true,
    files: {
      "manifest.yaml":
        'name: static-webide\nversion: "1.0.0"\nentrypoint: index.html\n',
      "index.html":
        '<!doctype html>\n<html lang="en">\n  <head><meta charset="utf-8"><title>EdgeR app</title></head>\n  <body><h1>Hello from EdgeR</h1></body>\n</html>\n',
    },
  },
  React: {
    category: "frontend",
    description: "React 19 SPA using browser-native ESM imports.",
    name: "React",
    runtime: "Static SPA · ESM",
    supported: true,
    files: {
      "manifest.yaml":
        'name: react-webide\nversion: "1.0.0"\nentrypoint: index.html\n',
      "index.html":
        '<!doctype html>\n<html lang="en">\n<head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>React on EdgeR</title></head>\n<body><div id="root"></div><script type="module" src="./app.js"></script></body>\n</html>\n',
      "app.js":
        'import React from "https://esm.sh/react@19";\nimport { createRoot } from "https://esm.sh/react-dom@19/client";\n\nfunction App() {\n  return React.createElement("h1", null, "React on EdgeR");\n}\n\ncreateRoot(document.getElementById("root")).render(React.createElement(App));\n',
    },
  },
  Vue: {
    category: "frontend",
    description: "Vue 3 SPA using the browser ESM build.",
    name: "Vue",
    runtime: "Static SPA · ESM",
    supported: true,
    files: {
      "manifest.yaml":
        'name: vue-webide\nversion: "1.0.0"\nentrypoint: index.html\n',
      "index.html":
        '<!doctype html>\n<html lang="en">\n<head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Vue on EdgeR</title></head>\n<body><div id="app"></div><script type="module" src="./app.js"></script></body>\n</html>\n',
      "app.js":
        'import { createApp } from "https://esm.sh/vue@3/dist/vue.esm-browser.prod.js";\ncreateApp({ template: `<h1>Vue on EdgeR</h1>` }).mount("#app");\n',
    },
  },
  Svelte: {
    category: "frontend",
    description: "Svelte project with a compile step.",
    name: "Svelte",
    runtime: "Build pipeline required",
    supported: false,
  },
  TanStackStart: {
    category: "fullstack",
    description: "Full-stack React application powered by TanStack Start.",
    name: "TanStack Start",
    runtime: "Fullstack pipeline required",
    supported: false,
  },
  NextJs: {
    category: "fullstack",
    description: "Next.js application with server rendering and routing.",
    name: "Next.js",
    runtime: "Node-compatible pipeline required",
    supported: false,
  },
};

const DB_NAME = "edger-webide";
const DB_VERSION = 2;
const PROJECT_STORE = "projects";
const LEGACY_STORE = "drafts";

function openDb(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DB_NAME, DB_VERSION);
    request.onupgradeneeded = () => {
      if (!request.result.objectStoreNames.contains(PROJECT_STORE))
        request.result.createObjectStore(PROJECT_STORE, { keyPath: "id" });
      if (!request.result.objectStoreNames.contains(LEGACY_STORE))
        request.result.createObjectStore(LEGACY_STORE);
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

// Reads and writes run one at a time, in the order they were asked for, so an
// older draft never lands over a newer one.
let queue: Promise<unknown> = Promise.resolve();

function inOrder<T>(operation: () => Promise<T>): Promise<T> {
  const result = queue.then(operation);
  queue = result.catch(() => undefined);
  return result;
}

export function loadProjects(): Promise<Project[]> {
  return inOrder(readProjects);
}

async function readProjects(): Promise<Project[]> {
  const db = await openDb();
  const projects = await new Promise<Project[]>((resolve, reject) => {
    const request = db
      .transaction(PROJECT_STORE)
      .objectStore(PROJECT_STORE)
      .getAll();
    request.onsuccess = () => resolve((request.result ?? []) as Project[]);
    request.onerror = () => reject(request.error);
  });
  return projects
    .map((project) => ({
      ...project,
      folders: project.folders ?? [],
      settings: project.settings ?? {},
    }))
    .sort((a, b) => b.updatedAt.localeCompare(a.updatedAt));
}

export function saveProject(project: Project): Promise<void> {
  project.updatedAt = new Date().toISOString();
  const draft = structuredClone(project);
  return inOrder(async () => {
    const db = await openDb();
    await new Promise<void>((resolve, reject) => {
      const transaction = db.transaction(PROJECT_STORE, "readwrite");
      transaction.objectStore(PROJECT_STORE).put(draft);
      transaction.oncomplete = () => resolve();
      transaction.onerror = () => reject(transaction.error);
      transaction.onabort = () => reject(transaction.error);
    });
  });
}

/** Changes a saved project in one transaction. A project that was deleted stays deleted. */
export function updateProject(id: string, change: ProjectChange): Promise<void> {
  return inOrder(async () => {
    const db = await openDb();
    await new Promise<void>((resolve, reject) => {
      const transaction = db.transaction(PROJECT_STORE, "readwrite");
      const store = transaction.objectStore(PROJECT_STORE);
      const request = store.get(id);
      request.onsuccess = () => {
        if (!request.result) return;
        store.put({
          ...change(request.result as Project),
          updatedAt: new Date().toISOString(),
        });
      };
      transaction.oncomplete = () => resolve();
      transaction.onerror = () => reject(transaction.error);
      transaction.onabort = () => reject(transaction.error);
    });
  });
}

/** A project as it was read, and how many of the recorded changes it has. */
export type LoadedProject = { project: Project; seen: number };

type Follower = { apply(change: ProjectChange): void; loaded: LoadedProject };

const changes: Array<{ change: ProjectChange; id: string }> = [];
const followers = new Map<string, Follower>();

function deliver({ apply, loaded }: Follower) {
  while (loaded.seen < changes.length) {
    const { change, id } = changes[loaded.seen];
    loaded.seen += 1;
    if (id === loaded.project.id) apply(change);
  }
}

export async function loadProject(id: string): Promise<LoadedProject | null> {
  // The read is queued now: it has the changes recorded so far and no later one.
  const seen = changes.length;
  const project = (await loadProjects()).find((saved) => saved.id === id);
  return project ? { project, seen } : null;
}

/** Gives the open workbench each change recorded since its project was read. */
export function followProject(
  loaded: LoadedProject,
  apply: Follower["apply"],
): () => void {
  const follower = { apply, loaded };
  followers.set(loaded.project.id, follower);
  deliver(follower);
  return () => {
    if (followers.get(loaded.project.id) === follower)
      followers.delete(loaded.project.id);
  };
}

/** Applies a change to the project as it is now, on the screen when it is open and in the browser. */
export function recordChange(id: string, change: ProjectChange): Promise<void> {
  changes.push({ change, id });
  const follower = followers.get(id);
  if (follower) deliver(follower);
  return updateProject(id, change);
}

export function deleteProject(id: string): Promise<void> {
  return inOrder(() => removeProject(id));
}

async function removeProject(id: string) {
  const db = await openDb();
  await new Promise<void>((resolve, reject) => {
    const transaction = db.transaction(PROJECT_STORE, "readwrite");
    transaction.objectStore(PROJECT_STORE).delete(id);
    transaction.oncomplete = () => resolve();
    transaction.onerror = () => reject(transaction.error);
    transaction.onabort = () => reject(transaction.error);
  });
  localStorage.removeItem(`edger.webide.workbench.${id}`);
}

export function slugify(value: string) {
  return (
    value
      .toLowerCase()
      .trim()
      .replace(/[^a-z0-9._-]+/g, "-")
      .replace(/^-+|-+$/g, "") || "edger-app"
  );
}

/** A plain or quoted value, without its comment. */
function scalar(text: string) {
  const quoted = text.match(/^(["'])([^"']*)/);
  return (quoted ? quoted[2] : text.replace(/(^|\s)#.*/, "")).trim();
}

export function parseManifest(text: string) {
  const lines = text.split(/\r?\n/);
  const value = (key: string) => {
    const at = lines.findIndex((line) => line.startsWith(`${key}:`));
    if (at < 0) return undefined;
    const rest = lines[at].slice(key.length + 1).trim();
    if (rest && !rest.startsWith("#")) return scalar(rest) || undefined;
    // YAML also takes the value from the next line, when it is indented. A
    // key there is not a value.
    const next = lines.slice(at + 1).find((line) => !/^\s*(#.*)?$/.test(line));
    if (!next || !/^\s/.test(next) || /^\s*[^"'\s][^"']*:(\s|$)/.test(next))
      return undefined;
    return scalar(next.trim()) || undefined;
  };
  return {
    entrypoint: value("entrypoint"),
    kind: value("kind"),
    name: value("name"),
    version: value("version"),
  };
}

/**
 * The manifest with another name. The lines that go on with the old value
 * leave; comments and empty lines stay.
 */
export function renameInManifest(text: string, name: string) {
  const lines = text.split("\n");
  const at = lines.findIndex((line) => line.startsWith("name:"));
  if (at < 0) return text;
  const after = lines.slice(at + 1);
  const isValue = (line: string) => /^[ \t]+[^\s#]/.test(line);
  const next = after.findIndex((line) => /^[^\s#]/.test(line));
  const end = next < 0 ? after.length : next;
  return [
    ...lines.slice(0, at),
    `name: ${name}${lines[at].endsWith("\r") ? "\r" : ""}`,
    ...after.slice(0, end).filter((line) => !isValue(line)),
    ...after.slice(end),
  ].join("\n");
}

export function validateFilePath(path: string) {
  if (
    !path ||
    path.startsWith("/") ||
    path.includes("\\") ||
    path.split("/").some((part) => !part || part === "." || part === "..")
  ) {
    throw new Error(`Invalid project file path: ${path || "(empty)"}`);
  }
}

const NUMBER = "(?:0|[1-9]\\d*)";
const PRERELEASE = `(?:${NUMBER}|\\d*[A-Za-z-][0-9A-Za-z-]*)`;
const SEMVER = new RegExp(
  `^(${NUMBER})\\.(${NUMBER})\\.(${NUMBER})(?:-${PRERELEASE}(?:\\.${PRERELEASE})*)?(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$`,
);
const MAX_NUMBER = 2n ** 64n - 1n;

/** The rule of EdgeR for a version (`is_routable_version`): the install refuses any other. */
export function isAcceptedVersion(version: string): boolean {
  if (version === "latest") return true;
  const numbers = SEMVER.exec(version)?.slice(1, 4);
  return Boolean(numbers?.every((number) => BigInt(number) <= MAX_NUMBER));
}

/** Why EdgeR would refuse this version, or `undefined` when it accepts it. */
export function versionProblem(version: string): string | undefined {
  return isAcceptedVersion(version)
    ? undefined
    : `Manifest version "${version}" is not accepted. Use three numbers without leading zeros, such as 1.0.0 or 1.0.0-rc.1, or latest.`;
}

/** What a deploy needs. */
export function validateProject(project: Pick<Project, "files">) {
  const manifest = validateFiles(project);
  const problem = versionProblem(manifest.version!);
  if (problem) throw new Error(problem);
  return manifest;
}

/** What a project needs to open here. Its version can still be fixed in the editor. */
function validateFiles(project: Pick<Project, "files">) {
  const manifest = project.files["manifest.yaml"];
  if (!manifest) throw new Error("manifest.yaml is required");
  const parsed = parseManifest(manifest);
  if (!parsed.name || !parsed.version)
    throw new Error("Manifest name and version are required");
  if (!/^[a-z0-9][a-z0-9._-]*$/.test(parsed.name))
    throw new Error("Worker name must be URL-safe");
  if (!parsed.entrypoint || project.files[parsed.entrypoint] === undefined)
    throw new Error("Manifest entrypoint must exist in the project");
  Object.keys(project.files).forEach(validateFilePath);
  return parsed as Required<ReturnType<typeof parseManifest>>;
}

function makeId() {
  return (
    crypto.randomUUID?.() ??
    `${Date.now()}-${Math.random().toString(16).slice(2)}`
  );
}

export function createProject(
  type: ProjectType,
  requestedName: string,
): Project {
  const template = templates[type];
  if (!template.supported || !template.files)
    throw new Error(`${template.name} is not deployable by EdgeR yet`);
  const name = slugify(requestedName);
  const files = structuredClone(template.files);
  files["manifest.yaml"] = renameInManifest(
    files["manifest.yaml"],
    name,
  );
  const selected =
    Object.keys(files).find((file) => file !== "manifest.yaml") ??
    "manifest.yaml";
  const now = new Date().toISOString();
  return {
    createdAt: now,
    deployments: [],
    files,
    folders: [],
    id: makeId(),
    logs: [
      {
        at: now,
        level: "info",
        message: `Created ${name} from ${type}.`,
        source: "WEBIDE",
      },
    ],
    name,
    openTabs: [selected],
    previewUrl: "",
    selected,
    settings: {},
    type,
    updatedAt: now,
    version: "1.0.0",
  };
}

function duplicateProject(source: Project): Project {
  const copy = structuredClone(source);
  const now = new Date().toISOString();
  copy.id = makeId();
  copy.name = `${source.name}-copy`;
  copy.files["manifest.yaml"] = renameInManifest(
    copy.files["manifest.yaml"],
    copy.name,
  );
  copy.previewUrl = "";
  copy.deployments = [];
  copy.logs = [
    {
      at: now,
      level: "info",
      message: `Duplicated from ${source.name}.`,
      source: "WEBIDE",
    },
  ];
  copy.createdAt = now;
  copy.updatedAt = now;
  return copy;
}

/** Saves a copy of the project as the browser has it now, with every edit asked for before. */
export async function duplicateSavedProject(id: string): Promise<void> {
  const saved = await loadProject(id);
  if (!saved) throw new Error("This project is no longer in this browser.");
  await saveProject(duplicateProject(saved.project));
}

export async function importProject(filesList: FileList): Promise<Project> {
  const selectedFiles = [...filesList];
  if (!selectedFiles.length) throw new Error("Choose a project folder first");
  const firstPath =
    selectedFiles[0].webkitRelativePath || selectedFiles[0].name;
  const root = firstPath.includes("/") ? firstPath.split("/")[0] : "";
  const files: Record<string, string> = {};
  for (const file of selectedFiles) {
    const relative = file.webkitRelativePath || file.name;
    const path =
      root && relative.startsWith(`${root}/`)
        ? relative.slice(root.length + 1)
        : relative;
    if (!path || path.endsWith("/.DS_Store") || path === ".DS_Store") continue;
    validateFilePath(path);
    files[path] = await file.text();
  }
  const manifest = parseManifest(files["manifest.yaml"] ?? "");
  if (!manifest.name || !manifest.version || !manifest.entrypoint)
    throw new Error(
      "Choose a project folder containing a complete manifest.yaml",
    );
  if (files[manifest.entrypoint] === undefined)
    throw new Error(`Imported entrypoint is missing: ${manifest.entrypoint}`);
  const type: ProjectType =
    manifest.kind === "routes"
      ? "RoutesTable"
      : manifest.entrypoint.endsWith(".html")
        ? "StaticSpa"
        : "FetchHandler";
  const now = new Date().toISOString();
  const project: Project = {
    createdAt: now,
    deployments: [],
    files,
    folders: [
      ...new Set(
        Object.keys(files).flatMap((path) =>
          path
            .split("/")
            .slice(0, -1)
            .map((_part, index, parts) => parts.slice(0, index + 1).join("/")),
        ),
      ),
    ],
    id: makeId(),
    logs: [
      {
        at: now,
        level: "info",
        message: `Imported ${manifest.name} from a local folder.`,
        source: "WEBIDE",
      },
    ],
    name: slugify(manifest.name),
    openTabs: [manifest.entrypoint],
    previewUrl: "",
    selected: manifest.entrypoint,
    settings: {},
    type,
    updatedAt: now,
    version: manifest.version,
  };
  validateFiles(project);
  return project;
}
