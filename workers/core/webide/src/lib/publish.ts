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

async function install(archive: Blob): Promise<Record<string, unknown>> {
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
  const olderLogs = preserveLogs ? 0 : project.logs.length;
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
    const payload = await install(archive);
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
          logs: current.logs.slice(olderLogs),
          name,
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
