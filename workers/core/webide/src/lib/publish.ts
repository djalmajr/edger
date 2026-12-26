import {
  type Deployment,
  type Project,
  type ProjectChange,
  type ProjectLog,
  recordChange,
  validateProject,
} from "./projects";
import { deterministicZip } from "./zip";

const STEPS = [
  "Validation",
  "Packaging",
  "Upload",
  "Release / migrations",
  "Health check",
  "Activation",
  "Complete",
];
const MAX_DEPLOYMENTS = 50;
// An answer that never comes must not hold the only publication of the page.
// EdgeR gives a release command 300 s (RELEASE_TIMEOUT) and answers after it,
// so this has to stay well above that.
const INSTALL_TIMEOUT_MS = 10 * 60_000;
const MAY_BE_INSTALLED =
  "The version may have been installed: check Workers in the console before deploying again.";
const NO_ANSWER = `No answer from EdgeR after 10 minutes. ${MAY_BE_INSTALLED}`;

export type PublicationStep = {
  label: string;
  status: "active" | "done" | "failed" | "pending";
};
export type Publication = {
  /** null while the publication runs. */
  outcome: { message: string; ok: boolean } | null;
  projectId: string;
  steps: PublicationStep[];
};

// Outside of the components: a publication goes on when its project is closed.
let publication: Publication | null = null;
const listeners = new Set<() => void>();

function setPublication(next: Publication) {
  publication = next;
  listeners.forEach((listener) => listener());
}

export function getPublication() {
  return publication;
}

export function subscribeToPublication(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function logLine(
  source: string,
  level: string,
  message: string,
): ProjectLog {
  return { at: new Date().toISOString(), level, message, source };
}

/** The steps with the one at `active` in progress, or failed. */
function stepsAt(
  active: number,
  status: "active" | "failed" = "active",
): PublicationStep[] {
  return STEPS.map((label, index) => ({
    label,
    status: index < active ? "done" : index === active ? status : "pending",
  }));
}

function addDeployment(project: Project, deployment: Deployment): Project {
  return {
    ...project,
    deployments: [deployment, ...project.deployments].slice(0, MAX_DEPLOYMENTS),
  };
}

type Sent = { name: string; version: string };

/** Sends the package, with one deadline for the answer and its body. */
async function install(archive: Blob, app: Sent): Promise<Record<string, unknown>> {
  const controller = new AbortController();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<never>((_resolve, reject) => {
    timer = setTimeout(() => {
      // First the reason, then the abort: what the request does later is ignored.
      reject(new Error(NO_ANSWER));
      controller.abort();
    }, INSTALL_TIMEOUT_MS);
  });
  try {
    return await Promise.race([request(archive, app, controller.signal), deadline]);
  } finally {
    clearTimeout(timer);
  }
}

async function request(
  archive: Blob,
  { name, version }: Sent,
  signal: AbortSignal,
): Promise<Record<string, unknown>> {
  // Resolve from the base href's parent: behind a stripping proxy the
  // runtime root is not "/" (an absolute path would escape the prefix).
  const response = await fetch(
    new URL("api/admin/workers/install", new URL("..", document.baseURI)),
    {
      method: "POST",
      headers: {
        "x-api-key": sessionStorage.getItem("edger.cpanel.apiKey") ?? "",
      },
      body: archive,
      signal,
    },
  );
  const payload = ((await response.json().catch(() => null)) ?? {}) as Record<
    string,
    unknown
  >;
  if (!response.ok)
    throw new Error(
      typeof payload.message === "string"
        ? payload.message
        : `Deploy failed (${response.status})`,
    );
  // A proxy or a sign-in page can answer 200 in the place of EdgeR, and a
  // connection can end in the middle of the answer. EdgeR gives back the whole
  // name, namespace included, and the version as declared, `latest` included.
  if (payload.name !== name || payload.version !== version)
    throw new Error(
      `The answer (${response.status}) is not the one of the installation of ${name}@${version}. ${MAY_BE_INSTALLED}`,
    );
  return payload;
}

/**
 * Publishes the project as it is now. Its progress and its result are changes
 * to the project of that moment, never a copy of the project, so what the
 * person writes meanwhile stays.
 *
 * One publication at a time in the whole page: returns null when there is one.
 */
export function publishProject(
  project: Project,
  { preserveLogs }: { preserveLogs: boolean },
): Promise<void> | null {
  if (publication?.outcome === null) return null;
  return run(project, preserveLogs);
}

async function run(project: Project, preserveLogs: boolean) {
  const { id } = project;
  const files = structuredClone(project.files);
  // Only a success drops the older logs: after a failure they still explain
  // the Preview, which stays.
  const olderLogs = new Set(
    preserveLogs ? [] : project.logs.map((line) => JSON.stringify(line)),
  );
  let step = 0;
  let storageError = "";
  const record = (change: ProjectChange) =>
    recordChange(id, change).catch((reason) => {
      storageError = reason instanceof Error ? reason.message : String(reason);
    });
  const log = (source: string, level: string, message: string) => {
    const line = logLine(source, level, message);
    return record((current) => ({ ...current, logs: [...current.logs, line] }));
  };
  const advance = () => {
    step += 1;
    setPublication({ projectId: id, steps: stepsAt(step), outcome: null });
  };

  setPublication({ projectId: id, steps: stepsAt(step), outcome: null });
  try {
    const manifest = validateProject({ files });
    const name = manifest.name!;
    const version = manifest.version!;
    void log("VALIDATE", "info", "Manifest and project files validated.");
    advance();
    const archive = deterministicZip(files);
    void log(
      "PACKAGE",
      "info",
      `Deterministic archive created (${archive.size} bytes).`,
    );
    advance();
    const payload = await install(archive, { name, version });
    const previewUrl = `/${name}@${version}`;
    const deployment: Deployment = {
      at: new Date().toISOString(),
      ...payload,
      previewUrl,
      status: "Succeeded",
    };
    void record((current) =>
      addDeployment(
        {
          ...current,
          logs: current.logs.filter(
            (line) => !olderLogs.has(JSON.stringify(line)),
          ),
          // A name given meanwhile in the dashboard is newer than this one.
          name: current.name === project.name ? name : current.name,
          previewUrl,
          version,
        },
        deployment,
      ),
    );
    await log(
      "DEPLOY",
      "success",
      `Deployment completed. Preview now targets ${previewUrl}.`,
    );
    setPublication({
      projectId: id,
      steps: stepsAt(STEPS.length),
      outcome: {
        ok: true,
        message: storageError || `Deployed ${name}@${version}`,
      },
    });
  } catch (reason) {
    const message = reason instanceof Error ? reason.message : String(reason);
    const deployment: Deployment = {
      at: new Date().toISOString(),
      message,
      status: "Failed",
    };
    void record((current) => addDeployment(current, deployment));
    await log("DEPLOY", "error", message);
    setPublication({
      projectId: id,
      steps: stepsAt(step, "failed"),
      outcome: { ok: false, message },
    });
  }
}
