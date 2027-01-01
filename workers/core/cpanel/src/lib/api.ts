import {
  routingPolicyFromResponse,
  type RoutingPolicy,
} from "./routing-policy";
import { removeServiceWorkers } from "./service-workers";

export type { RoutingPolicy };

// Transport error that carries the HTTP status. The cPanel maps statuses to
// fixed, translated copy instead of echoing server bodies — credential values
// must never surface in error text, URLs, or logs.
export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

// Session storage for the active credential: a `ses-` session token from
// password login or the legacy root/egk_/OIDC token entered directly.
export const SESSION_KEY = "edger.cpanel.apiKey";
export const SESSION_TOKEN_PREFIX = "ses-";

export function isSessionToken(token: string): boolean {
  return token.startsWith(SESSION_TOKEN_PREFIX);
}

export type LoginOptions = {
  passwordEnabled: boolean;
  rootSeeded: boolean;
};

export type Principal = {
  keyPrefix?: string;
  name?: string;
  namespaces?: string[];
  role?: string;
  isRoot?: boolean;
  permissions?: string[];
  workers?: string[];
};

// Espelho do catálogo do servidor (edger-core PERMISSION_CATALOG) para a UI
// de criação de keys — o servidor é a fonte da verdade e recusa o que não
// conhece; isto aqui só desenha os checkboxes.
export const PERMISSION_CATALOG = [
  "workers:read",
  "workers:install",
  "workers:delete",
  "workers:promote",
  "workers:toggle",
  "workers:invoke",
  "files:read",
  "files:write",
  "files:delete",
  "observability:read",
  "keys:manage",
  "secrets:read",
  "secrets:write",
  "secrets:bind",
  "secrets:rotate",
] as const;

// Mirror of the server's principal_has_permission: the root principal holds
// everything, "*" grants everything, and any other permission must be
// present literally. The UI hides every action whose permission the logged
// principal lacks; the server still enforces each route.
export function can(principal: Principal, permission: string): boolean {
  if (principal.isRoot) return true;
  const permissions = principal.permissions ?? [];
  return permissions.includes("*") || permissions.includes(permission);
}

export const CORE_APP_NAMES: ReadonlySet<string> = new Set(["cpanel", "webide"]);

// Mirror of the server rule for the apps that ship with EdgeR: only root
// changes them, whatever the permissions or the role of the principal.
export function canChangeApp(
  principal: Principal,
  permission: string,
  name: string,
): boolean {
  return (
    can(principal, permission) &&
    (principal.isRoot === true || !CORE_APP_NAMES.has(name))
  );
}

export function canManageKeys(principal: Principal): boolean {
  return can(principal, "keys:manage");
}

// User manager of the console users/sessions screens — the mirror of the
// server's console_actor_is_manager: the root principal, or a `ses-`
// session whose user row is admin. An `egk_` API key with the admin role
// string is NOT a manager; the server is the real authority.
export function isUserManager(principal: Principal): boolean {
  return (
    principal.isRoot === true ||
    (principal.role === "admin" && principal.keyPrefix === "ses")
  );
}

export type ApiKey = {
  id: number;
  name: string;
  keyPrefix: string;
  role: string;
  permissions: string[];
  namespaces: string[];
  workers: string[];
  /** `null`/absent: no list (the worker scope decides); `[]`: no new host. */
  hosts?: string[] | null;
  createdAt: number;
  lastUsedAt?: number | null;
  expiresAt?: number | null;
  revokedAt?: number | null;
  /** Until when the secret from before the last rotation works. */
  previousValidUntil?: number | null;
  /** `null`/absent: this key has no limit. */
  rateLimit?: KeyRateLimit | null;
};

/** `burst` requests at once, and `perMinute` more each minute. */
export type KeyRateLimit = { burst: number; perMinute: number };

export type CreateKeyRequest = {
  name: string;
  permissions: string[];
  namespaces: string[];
  workers: string[];
  /** Left out when the form is blank: an empty list means "no new host". */
  hosts?: string[];
  expiresAt?: number;
  rateLimit?: KeyRateLimit;
};

export type UpdateKeyRequest = {
  permissions: string[];
  /** Left out when it did not change; `null` takes the limit away. */
  rateLimit?: KeyRateLimit | null;
};

export type CreatedKey = { key: ApiKey; rawKey: string };
/** Where a visit reaches one version of an app (EDG-204). */
export type AppAddress = { host: string } | { path: string };
/** (EDG-221) `GET /api/admin/workers` sends this per version. `memoryMb` is
 * null for a kind whose limit is not of the app (WASM). */
export type WorkerLimits = { memoryMb: number | null; timeoutMs: number };
export type Worker = {
  /** Absent when no visit reaches this version. */
  address?: AppAddress | null;
  defaultVersion?: string | null;
  healthCheck?: {
    method?: string;
    mode?: string;
    path?: string;
    timeoutMs?: number;
  } | null;
  kind: unknown;
  /** (EDG-221) What the version may use; `null` or absent when the server
   * sends none (a site without a process, or an older server). */
  limits?: WorkerLimits | null;
  /** (EDG-222) How many of the newest versions of the app stay when another one
   * starts to answer; zero is all. `null` for a core app, absent in an older
   * server. */
  keepVersions?: number | null;
  name: string;
  namespace?: string | null;
  origin?: string;
  source?: string;
  staged?: boolean;
  status: string;
  visibility?: "public" | "internal";
  version: string;
};
export type RuntimeWorker = {
  activeProcesses?: number;
  health?: {
    failureCount?: number;
    observedAtMs?: number | null;
    sampleCount?: number;
    status?: string;
    successCount?: number;
    windowMs?: number;
  };
  idleProcesses?: number;
  maxProcesses?: number;
  name: string;
  queued?: number;
  rejectedTotal?: number;
  requestDurationMsLast?: number;
  requestDurationMsP95?: number;
  requestTotal?: number;
  state?: string;
  terminatingProcesses?: number;
  timeoutTotal?: number;
  totalProcesses?: number;
  uptimeSeconds?: number;
  version: string;
  waitMs?: number;
  waitMsP95?: number;
};
export type RuntimePool = {
  activeRequests?: number;
  activeWorkers?: number;
  cacheHits?: number;
  cacheMisses?: number;
  ephemeralInflight?: number;
  ephemeralQueued?: number;
  ephemeralRejected?: number;
  idleWorkers?: number;
  requestDurationMsLast?: number;
  spawnLatencyMsLast?: number;
  spawnLatencyMsP50?: number;
  terminatedTotal?: number;
  totalWorkers?: number;
};
/**
 * A part of the runtime data that could not be read. With `since`, the part
 * still holds the last good answer, read at that time; without it, there is none.
 */
export type PartFailure = { message: string; since?: number };
export type RuntimeData = {
  /** Address of the apps without a domain of their own, when it is not the console. */
  appsUrl?: string | null;
  metricsFailure?: PartFailure;
  metricsStats: {
    pool?: RuntimePool;
    workers?: RuntimeWorker[];
  } | null;
  principal: Principal;
  tenantRoutingEnabled?: boolean;
  workerErrors: Record<string, { count?: number; latest?: { code?: string } }>;
  workerErrorsFailure?: PartFailure;
  /** The console of the apps is kept on the volume. */
  savedOutputEnabled?: boolean;
  weightedRoutingEnabled?: boolean;
  workers: Worker[];
};

export type OperationalEvent = {
  atMs?: number;
  code?: string;
  droppedCount?: number;
  durationMs?: number | null;
  id?: number | string;
  kind?: string;
  level?: string;
  message?: string;
  method?: string;
  namespace?: string;
  outcome?: string;
  path?: string;
  processId?: string;
  requestId?: string;
  source?: string;
  status?: number | string;
  traceId?: string;
  truncated?: boolean;
  version?: string;
  worker?: string;
};

// The runtime serves this worker under the injected <base href> — behind a
// stripping proxy that is e.g. "/apps/cpanel/", not "/cpanel/". Absolute
// paths would escape the proxy prefix and land on whatever owns "/" out
// there, so the SPA derives everything from the base: its own mount for the
// router, and the base's PARENT as the runtime root for admin/metrics calls.
// Guarded for non-DOM test runs — the SPA always has a document.
const baseURI = typeof document === "undefined" ? "http://localhost/" : document.baseURI;
export const workerBasePath = new URL(baseURI).pathname.replace(/\/+$/, "");
const runtimeRoot = new URL("..", baseURI);

export function runtimeUrl(path: string): string {
  return new URL(path.replace(/^\/+/, ""), runtimeRoot).toString();
}

/** How long a read may take, its body included. */
export const READ_TIMEOUT_MS = 30_000;

/** A read that got no whole answer in time. */
export class ReadTimeoutError extends Error {
  constructor() {
    super(`No answer from EdgeR after ${READ_TIMEOUT_MS / 1000} seconds.`);
    this.name = "ReadTimeoutError";
  }
}

/** A good status with something else in the place of the answer, as a proxy gives. */
export class UnreadableAnswerError extends Error {
  constructor() {
    super("The answer did not come from EdgeR.");
    this.name = "UnreadableAnswerError";
  }
}

/** Whether React Query asks again: once, and not after a whole timeout. */
export function retryRead(failures: number, reason: unknown): boolean {
  return failures < 1 && !(reason instanceof ReadTimeoutError);
}

/** Runs a read that ends at the limit, or before it when the caller gives up. */
async function withinReadTimeout<T>(
  read: (signal: AbortSignal) => Promise<T>,
  caller: AbortSignal | null | undefined,
): Promise<T> {
  const controller = new AbortController();
  const giveUp = () => controller.abort(caller?.reason);
  if (caller?.aborted) giveUp();
  caller?.addEventListener("abort", giveUp);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_resolve, reject) => {
    timer = setTimeout(() => {
      // First the reason, then the abort: what the read does later is ignored.
      reject(new ReadTimeoutError());
      controller.abort();
    }, READ_TIMEOUT_MS);
  });
  try {
    return await Promise.race([read(controller.signal), timeout]);
  } finally {
    clearTimeout(timer);
    caller?.removeEventListener("abort", giveUp);
  }
}

/**
 * Calls the Admin API. Only a read has a time limit: a write that is cut here
 * may still take effect on the server.
 */
export function apiJson<T>(
  apiKey: string,
  path: string,
  init: RequestInit = {},
): Promise<T> {
  if ((init.method ?? "GET").toUpperCase() !== "GET")
    return requestJson(apiKey, path, init);
  return withinReadTimeout(
    (signal) => requestJson<T>(apiKey, path, { ...init, signal }),
    init.signal,
  );
}

async function requestJson<T>(
  apiKey: string,
  path: string,
  init: RequestInit,
): Promise<T> {
  const headers = new Headers(init.headers);
  headers.set("x-api-key", apiKey);
  const response = await fetch(runtimeUrl(path), { ...init, headers });
  const text = await response.text();
  let data: unknown;
  try {
    data = text ? (JSON.parse(text) as unknown) : {};
  } catch {
    // A proxy answers an error with HTML: the status still counts.
    if (response.ok) throw new UnreadableAnswerError();
  }
  if (!response.ok) {
    const message =
      typeof data === "object" &&
      data !== null &&
      "message" in data &&
      typeof data.message === "string"
        ? data.message
        : `${response.status} ${response.statusText}`;
    throw new ApiError(response.status, message);
  }
  return data as T;
}

export async function apiDownload(
  apiKey: string,
  path: string,
): Promise<{ blob: Blob; filename: string }> {
  const response = await fetch(runtimeUrl(path), { headers: { "x-api-key": apiKey } });
  if (!response.ok) {
    const data = (await response.json().catch(() => ({}))) as {
      message?: string;
    };
    throw new ApiError(
      response.status,
      data.message ?? `${response.status} ${response.statusText}`,
    );
  }
  const disposition = response.headers.get("content-disposition") ?? "";
  const filename = disposition.match(/filename="([^"]+)"/)?.[1] ?? "download";
  return { blob: await response.blob(), filename };
}

export interface AdminSession {
  appsUrl?: string | null;
  mustChangePassword: boolean;
  principal: Principal;
  tenantRoutingEnabled: boolean;
  savedOutputEnabled: boolean;
  weightedRoutingEnabled: boolean;
}

// GET /api/admin/session — the identity read the root app performs before any
// data route: the principal, the two routing flags and the must-change
// password gate. It stays answerable while the password is temporary (one of
// the three routes allowed for a pending session); every other admin route
// answers 403 PASSWORD_CHANGE_REQUIRED until the password changes. A missing
// or non-boolean flag fails closed as false for non-session credentials, as
// on the server. The caller's abort signal (React Query passes it) stops the
// read once the query is cancelled.
export async function adminSession(
  apiKey: string,
  signal?: AbortSignal,
): Promise<AdminSession> {
  const data = await apiJson<{
    appsUrl?: unknown;
    mustChangePassword?: unknown;
    principal: Principal;
    savedOutputEnabled?: unknown;
    tenantRoutingEnabled?: unknown;
    weightedRoutingEnabled?: unknown;
  }>(apiKey, "/api/admin/session", signal ? { signal } : {});
  if (typeof data?.principal !== "object" || data.principal === null)
    throw new UnreadableAnswerError();
  const appsUrl =
    typeof data.appsUrl === "string" && data.appsUrl ? data.appsUrl : null;
  if (appsUrl) void removeServiceWorkers();
  return {
    appsUrl,
    mustChangePassword: data.mustChangePassword === true,
    principal: data.principal,
    savedOutputEnabled: data.savedOutputEnabled === true,
    tenantRoutingEnabled: data.tenantRoutingEnabled === true,
    weightedRoutingEnabled: data.weightedRoutingEnabled === true,
  };
}

// The server's 403 for a pending console session (fixed copy on the wire).
// Only this error must never clear the stored session: the credential is
// still valid and the user must be kept on the password-change screen.
export function isPasswordChangeRequired(reason: unknown): boolean {
  return (
    reason instanceof ApiError &&
    reason.status === 403 &&
    reason.message === "password change required"
  );
}

// The server refused the credential itself, unlike a server or a network that
// does not answer.
export function isCredentialRefused(reason: unknown): boolean {
  return (
    reason instanceof ApiError &&
    (reason.status === 401 || reason.status === 403)
  );
}

/** Why a part has nothing to show, or `undefined` when it has data. */
export function missingReason(
  failure: PartFailure | undefined,
): string | undefined {
  return failure && failure.since === undefined ? failure.message : undefined;
}

// Reads one optional part of the runtime data. A failure never fails the
// whole load: the part keeps the last good answer, except when the credential
// may no longer read it.
async function readPart<T>(
  read: Promise<T>,
  last: { at: number; value: T } | undefined,
): Promise<{ failure?: PartFailure; value?: T }> {
  try {
    return { value: await read };
  } catch (reason) {
    const message = reason instanceof Error ? reason.message : String(reason);
    return last && !isCredentialRefused(reason)
      ? { failure: { message, since: last.at }, value: last.value }
      : { failure: { message } };
  }
}

// Takes a pre-read identity (the root app and the login screen read it
// first) or reads /api/admin/session itself when called bare. The caller's
// abort signal (React Query's) is threaded through both phases: a load whose
// credential ended (logout, query removal) while the identity read was in
// flight must stop before its second phase starts any data request.
// `previous` is the last load and when it ended, for the parts that fail now.
export async function loadAll(
  apiKey: string,
  session?: AdminSession,
  signal?: AbortSignal,
  previous?: { data: RuntimeData; updatedAt: number },
): Promise<RuntimeData> {
  const identity = session ?? (await adminSession(apiKey, signal));
  if (signal?.aborted)
    throw new DOMException("The operation was aborted.", "AbortError");
  const last = previous?.data;
  const lastRead = (failure: PartFailure | undefined) =>
    failure ? failure.since : previous?.updatedAt;
  const metricsAt = lastRead(last?.metricsFailure);
  const workerErrorsAt = lastRead(last?.workerErrorsFailure);
  // Without the permission the server refuses the list, and that refusal would
  // pass for one of the credential, which is good for the other screens.
  const canReadWorkers = can(identity.principal, "workers:read");
  const [workers, workerErrors, metrics] = await Promise.all([
    canReadWorkers
      ? apiJson<{ workers: Worker[] }>(
          apiKey,
          "/api/admin/workers",
          signal ? { signal } : {},
        ).then((data) => {
          // An empty list is a fact about the runtime, so it has to come from it.
          if (!Array.isArray(data?.workers)) throw new UnreadableAnswerError();
          return data.workers;
        })
      : [],
    canReadWorkers
      ? readPart(
          apiJson<{ summary: RuntimeData["workerErrors"] }>(
            apiKey,
            "/api/admin/workers/error-summary",
            signal ? { signal } : {},
          ).then((data) => data.summary ?? {}),
          last && workerErrorsAt !== undefined
            ? { at: workerErrorsAt, value: last.workerErrors }
            : undefined,
        )
      : { failure: undefined, value: undefined },
    // Without the permission the server refuses it, so it is not asked.
    can(identity.principal, "observability:read")
      ? readPart(
          apiJson<NonNullable<RuntimeData["metricsStats"]>>(
            apiKey,
            "/metrics/stats",
            signal ? { signal } : {},
          ),
          last?.metricsStats && metricsAt !== undefined
            ? { at: metricsAt, value: last.metricsStats }
            : undefined,
        )
      : { failure: undefined, value: undefined },
  ]);
  return {
    appsUrl: identity.appsUrl,
    metricsFailure: metrics.failure,
    metricsStats: metrics.value ?? null,
    principal: identity.principal,
    savedOutputEnabled: identity.savedOutputEnabled,
    tenantRoutingEnabled: identity.tenantRoutingEnabled,
    workerErrors: workerErrors.value ?? {},
    workerErrorsFailure: workerErrors.failure,
    weightedRoutingEnabled: identity.weightedRoutingEnabled,
    workers,
  };
}

export function kindLabel(kind: unknown) {
  if (kind == null) return "-";
  if (typeof kind === "string") return kind;
  if (typeof kind === "object") return Object.keys(kind)[0] ?? "-";
  return String(kind);
}

/** The URL of a version, or `null` when no visit reaches it. */
export function workerUrl(
  worker: Pick<Worker, "address" | "origin">,
  appsUrl?: string | null,
): string | null {
  const { address } = worker;
  if (!address) return null;
  if ("host" in address) {
    // Whoever is in front of EdgeR has the same scheme and port for every host.
    const { port, protocol } = new URL(runtimeUrl(""));
    return `${protocol}//${address.host}${port && `:${port}`}/`;
  }
  // The core apps stay with the console.
  if (appsUrl && worker.origin === "user") return `${appsUrl}${address.path}`;
  // Workers live at the runtime root — which behind a stripping proxy is
  // the base's parent, not "/".
  return runtimeUrl(address.path);
}

// Deployment history of one app (EDG-221). GET /api/admin/workers/{name}/deployments
// pages newest-first: `next` names the id to ask older rows with, and only when
// an older row really exists. A row is kept whole or the response is rejected:
// a partial row must never draw a line that says something the server did not say.
export type DeploymentActor = {
  /** `key`, `root` or `user`, as the server records it. */
  kind: string;
  /** Hidden by the server from a key reading another's rows. */
  name?: string | null;
};

export type DeploymentRow = {
  /** `published`, `switched` or `removed`; a future action stays a string. */
  action: string;
  actor: DeploymentActor;
  /** RFC 3339 UTC. */
  at: string;
  /** The version answering after the change; null when nothing answers. */
  default: string | null;
  id: number;
  /** Whether the version is still in the installation, decided by the route. */
  installed: boolean;
  note?: string | null;
  previousDefault: string | null;
  version: string | null;
  /** `console`, `api` or `mcp`; a future channel stays a string. */
  via: string;
};

export type DeploymentPage = {
  /** The version answering the visits now; null when nothing answers. */
  defaultVersion: string | null;
  deployments: DeploymentRow[];
  name: string;
  /** The id to ask older rows with; null when this is the last page. */
  next: number | null;
  /** Installed versions with no row at all, newest first. */
  unrecorded: string[];
};

/** `string | null` as read; `undefined` marks something else: reject all. */
function optionalString(value: unknown): string | null | undefined {
  if (value === null || value === undefined) return null;
  return typeof value === "string" ? value : undefined;
}

function parseDeploymentRow(value: unknown): DeploymentRow {
  if (typeof value !== "object" || value === null)
    throw new UnreadableAnswerError();
  const row = value as Record<string, unknown>;
  const name =
    typeof row.actor === "object" && row.actor !== null
      ? optionalString((row.actor as Record<string, unknown>).name)
      : undefined;
  if (
    typeof row.id !== "number" ||
    typeof row.action !== "string" ||
    typeof row.at !== "string" ||
    typeof row.via !== "string" ||
    typeof row.installed !== "boolean" ||
    typeof row.actor !== "object" ||
    row.actor === null ||
    typeof (row.actor as Record<string, unknown>).kind !== "string" ||
    name === undefined ||
    optionalString(row.version) === undefined ||
    optionalString(row.previousDefault) === undefined ||
    optionalString(row.default) === undefined ||
    optionalString(row.note) === undefined
  )
    throw new UnreadableAnswerError();
  return {
    action: row.action,
    actor: {
      kind: (row.actor as { kind: string }).kind,
      name: (row.actor as { name?: string | null }).name ?? null,
    },
    at: row.at,
    default: (row.default as string | null) ?? null,
    id: row.id,
    installed: row.installed,
    note: (row.note as string | null) ?? null,
    previousDefault: (row.previousDefault as string | null) ?? null,
    version: (row.version as string | null) ?? null,
    via: row.via,
  };
}

export async function listDeployments(
  apiKey: string,
  name: string,
  options: { before?: number; limit?: number } = {},
): Promise<DeploymentPage> {
  const query = new URLSearchParams({ limit: String(options.limit ?? 100) });
  if (options.before !== undefined)
    query.set("before", String(options.before));
  const data = await apiJson<unknown>(
    apiKey,
    `/api/admin/workers/${encodeURIComponent(name)}/deployments?${query}`,
  );
  if (typeof data !== "object" || data === null)
    throw new UnreadableAnswerError();
  const page = data as Record<string, unknown>;
  // `undefined` marks a next that is neither null nor a number: reject all.
  let next: number | null | undefined;
  if (page.next === null || page.next === undefined) next = null;
  else if (typeof page.next === "number") next = page.next;
  else next = undefined;
  if (
    typeof page.name !== "string" ||
    !Array.isArray(page.deployments) ||
    !Array.isArray(page.unrecorded) ||
    !page.unrecorded.every((version) => typeof version === "string") ||
    next === undefined ||
    optionalString(page.defaultVersion) === undefined
  )
    throw new UnreadableAnswerError();
  return {
    defaultVersion: (page.defaultVersion as string | null) ?? null,
    deployments: page.deployments.map(parseDeploymentRow),
    name: page.name,
    next,
    unrecorded: page.unrecorded as string[],
  };
}

/** One entry of `GET /api/admin/deployments`: the row that put the version
 * answering now in its place, under the app it belongs to (EDG-221). */
export type LiveDeployment = DeploymentRow & { app: string };

function parseLiveDeployment(value: unknown): LiveDeployment {
  if (typeof value !== "object" || value === null)
    throw new UnreadableAnswerError();
  const entry = value as Record<string, unknown>;
  if (typeof entry.app !== "string") throw new UnreadableAnswerError();
  return { app: entry.app, ...parseDeploymentRow(value) };
}

/** The row that took each answering default in place, one per app that has
 * one. An app whose default predates the history is simply not there. */
export async function listLiveDeployments(
  apiKey: string,
): Promise<LiveDeployment[]> {
  const data = await apiJson<unknown>(apiKey, "/api/admin/deployments");
  if (typeof data !== "object" || data === null)
    throw new UnreadableAnswerError();
  const live = (data as Record<string, unknown>).live;
  if (!Array.isArray(live)) throw new UnreadableAnswerError();
  return live.map(parseLiveDeployment);
}

/**
 * One job of `GET /api/admin/cron/jobs` (EDG-221): the identity the manifest
 * declared, the version the unversioned route resolves to at query time
 * (`null` when it does not), `active` or `draining`, and the next run in UTC
 * (`null` while it is not waiting with a committed deadline).
 */
export type CronJob = {
  method: string;
  nextRunAt: string | null;
  path: string;
  schedule: string;
  /** `active` or `draining`; a future state stays a string. */
  state: string;
  version: string | null;
  worker: string;
};

export type CronJobs = { enabled: boolean; jobs: CronJob[] };

/** The cron jobs the credential may see. The card keeps only its own app. */
export async function listCronJobs(apiKey: string): Promise<CronJobs> {
  const data = await apiJson<unknown>(apiKey, "/api/admin/cron/jobs");
  if (typeof data !== "object" || data === null)
    throw new UnreadableAnswerError();
  const page = data as Record<string, unknown>;
  if (typeof page.enabled !== "boolean" || !Array.isArray(page.jobs))
    throw new UnreadableAnswerError();
  return {
    enabled: page.enabled,
    jobs: page.jobs.map(parseCronJob),
  };
}

function parseCronJob(value: unknown): CronJob {
  if (typeof value !== "object" || value === null)
    throw new UnreadableAnswerError();
  const job = value as Record<string, unknown>;
  if (
    typeof job.worker !== "string" ||
    typeof job.schedule !== "string" ||
    typeof job.path !== "string" ||
    typeof job.method !== "string" ||
    typeof job.state !== "string" ||
    optionalString(job.version) === undefined ||
    optionalString(job.nextRunAt) === undefined
  )
    throw new UnreadableAnswerError();
  return {
    method: job.method,
    nextRunAt: (job.nextRunAt as string | null) ?? null,
    path: job.path,
    schedule: job.schedule,
    state: job.state,
    version: (job.version as string | null) ?? null,
    worker: job.worker,
  };
}

export function routingPolicyPath(name: string): string {
  return `/api/admin/routing-policy?name=${encodeURIComponent(name)}`;
}
export async function getRoutingPolicy(
  apiKey: string,
  name: string,
): Promise<RoutingPolicy | null> {
  return routingPolicyFromResponse(
    await apiJson<unknown>(apiKey, routingPolicyPath(name)),
  );
}

export async function putRoutingPolicy(
  apiKey: string,
  policy: RoutingPolicy,
): Promise<RoutingPolicy> {
  const saved = routingPolicyFromResponse(
    await apiJson<unknown>(apiKey, routingPolicyPath(policy.name), {
      body: JSON.stringify(policy),
      headers: { "content-type": "application/json" },
      method: "PUT",
    }),
  );
  if (!saved) throw new Error("routing policy response is missing policy");
  return saved;
}

export async function deleteRoutingPolicy(
  apiKey: string,
  name: string,
): Promise<{ deleted: true }> {
  const data = await apiJson<unknown>(apiKey, routingPolicyPath(name), {
    method: "DELETE",
  });
  if (
    typeof data !== "object" ||
    data === null ||
    !("deleted" in data) ||
    (data as { deleted?: unknown }).deleted !== true
  ) {
    throw new Error("routing policy response is missing deleted");
  }
  return { deleted: true };
}

// Console credential endpoints. They follow the same <base> discipline as
// the rest of the admin API (runtimeUrl): resolved against the base's parent,
// never against the SPA prefix behind the stripping proxy.

// Public on purpose: the login screen has no credential yet. The server must
// answer without one; a missing, failing, or malformed response means "the
// UI cannot confirm what is enabled" and falls back to the honest token copy
// instead of claiming a seeded root.
export async function loginOptions(): Promise<LoginOptions | null> {
  try {
    const data = await withinReadTimeout(async (signal) => {
      const response = await fetch(runtimeUrl("/api/admin/login-options"), {
        signal,
      });
      return response.ok ? ((await response.json()) as unknown) : null;
    }, undefined);
    // The whole response must be well-formed; anything partial or odd-shaped
    // is rejected as unknown rather than partially trusted.
    if (
      typeof data === "object" &&
      data !== null &&
      typeof (data as LoginOptions).passwordEnabled === "boolean" &&
      typeof (data as LoginOptions).rootSeeded === "boolean"
    ) {
      return data as LoginOptions;
    }
  } catch {
    // No answer, or a body that is not JSON: unknown.
  }
  return null;
}

export interface LoginResult {
  mustChangePassword: boolean;
  token: string;
}

// POST /api/admin/login {username,password} -> {token:"ses-...",
// mustChangePassword:<bool>}. A pending password is a VALID session: the
// caller must not validate it against the data routes (they answer 403
// PASSWORD_CHANGE_REQUIRED) but hand it to the root app, which shows the
// change screen. Failure is a bare ApiError with the status; the request
// body and any server echo are never kept in the error, so nothing
// credential-shaped reaches the UI.
export async function loginAs(
  username: string,
  password: string,
): Promise<LoginResult> {
  const response = await fetch(runtimeUrl("/api/admin/login"), {
    body: JSON.stringify({ username, password }),
    headers: { "content-type": "application/json" },
    method: "POST",
  });
  if (!response.ok) throw new ApiError(response.status, "login failed");
  const data: unknown = await response.json().catch(() => null);
  if (typeof data !== "object" || data === null)
    throw new Error("login response is missing token");
  const token = (data as { token?: unknown }).token;
  if (typeof token !== "string" || token.length === 0)
    throw new Error("login response is missing token");
  return {
    mustChangePassword:
      (data as { mustChangePassword?: unknown }).mustChangePassword === true,
    token,
  };
}

// Token-only form of loginAs for callers that only need the credential.
export async function login(
  username: string,
  password: string,
): Promise<string> {
  return (await loginAs(username, password)).token;
}

// POST /api/admin/logout revokes only `ses-` sessions; the endpoint accepts
// the session via the x-api-key header this SPA already uses.
export async function adminLogout(token: string, signal?: AbortSignal): Promise<void> {
  const response = await fetch(runtimeUrl("/api/admin/logout"), {
    headers: { "x-api-key": token },
    method: "POST",
    ...(signal ? { signal } : {}),
  });
  if (!response.ok) throw new ApiError(response.status, "logout failed");
}

// Hard bound on the best-effort logout revocation: the local session is gone
// before any network I/O, so a network that never answers must still end the
// logout. Short on purpose — one small request, already signed out locally.
export const LOGOUT_TIMEOUT_MS = 2000;

// Logout is best-effort revocation: the local session is removed FIRST, and
// only `ses-` sessions attempt the endpoint afterwards, raced against a short
// timer — a logout that never answers still ends (the timer resolves and
// aborts the fetch), and a healthy network still revokes remotely. Non-session
// credentials (root/egk_/OIDC) are never revoked through this endpoint, only
// cleared locally.
export function clearSession(token: string): Promise<void> {
  sessionStorage.removeItem(SESSION_KEY);
  if (!isSessionToken(token)) return Promise.resolve();
  return new Promise<void>((resolve) => {
    const controller = new AbortController();
    const timer = setTimeout(() => {
      controller.abort();
      resolve();
    }, LOGOUT_TIMEOUT_MS);
    adminLogout(token, controller.signal)
      .catch(() => undefined)
      .finally(() => {
        clearTimeout(timer);
        resolve();
      });
  });
}

export function compareSemver(a: string, b: string) {
  const left = a.split(".").map((part) => Number.parseInt(part, 10) || 0);
  const right = b.split(".").map((part) => Number.parseInt(part, 10) || 0);
  for (let index = 0; index < 3; index += 1)
    if ((left[index] ?? 0) !== (right[index] ?? 0))
      return (left[index] ?? 0) - (right[index] ?? 0);
  return 0;
}

// Console user management (story 26.04). Every route is root-only on the
// server; the UI just hides what the principal cannot do. Passwords ride the
// request body only — never URLs, errors, or logs.

export interface AdminUser {
  createdAt: number;
  disabled: boolean;
  id: number;
  isRoot: boolean;
  manageable: boolean;
  mustChangePassword: boolean;
  namespaces: string[];
  permissions: string[];
  role: string;
  username: string;
  workers: string[];
}

export interface CreateUserRequest {
  namespaces: string[];
  permissions: string[];
  role?: "admin" | "operator";
  username: string;
  workers: string[];
}

export interface UpdateUserRequest {
  disabled?: boolean;
  namespaces?: string[];
  permissions?: string[];
  role?: "admin" | "operator";
  workers?: string[];
}

// The answer of a creation or of a reset. EdgeR generated the password, and it
// is nowhere else: who shows it drops it when the dialog closes.
export interface IssuedUser {
  temporaryPassword?: string;
  user: AdminUser;
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((entry) => typeof entry === "string");
}

// A user record must be fully well-formed before the UI draws from it — the
// same reject-the-whole policy as loginOptions: a partial principal must
// never drive an action.
function parseAdminUser(value: unknown): AdminUser {
  if (typeof value !== "object" || value === null)
    throw new Error("user record is malformed");
  const user = value as Record<string, unknown>;
  if (
    typeof user.id !== "number" ||
    typeof user.username !== "string" ||
    typeof user.role !== "string" ||
    typeof user.isRoot !== "boolean" ||
    typeof user.disabled !== "boolean" ||
    typeof user.manageable !== "boolean" ||
    typeof user.mustChangePassword !== "boolean" ||
    typeof user.createdAt !== "number" ||
    !isStringArray(user.permissions) ||
    !isStringArray(user.namespaces) ||
    !isStringArray(user.workers)
  )
    throw new Error("user record is malformed");
  return {
    createdAt: user.createdAt,
    disabled: user.disabled,
    id: user.id,
    isRoot: user.isRoot,
    manageable: user.manageable,
    mustChangePassword: user.mustChangePassword,
    namespaces: user.namespaces,
    permissions: user.permissions,
    role: user.role,
    username: user.username,
    workers: user.workers,
  };
}

// Accepts the user record either wrapped as `{ user }` or bare, and rejects
// anything else — the list and the mutation responses must stay trustworthy.
// With the EDG-221 wrapper the answer may also carry `temporaryPassword`
// (the generated value, shown once); anything non-string in that field is
// malformed, never guessed away.
function extractUser(data: unknown): IssuedUser {
  if (typeof data !== "object" || data === null)
    throw new Error("user response is malformed");
  const record = data as Record<string, unknown>;
  const candidate =
    typeof record.user === "object" && record.user !== null ? record.user : record;
  const temporaryPassword = record.temporaryPassword;
  if (
    temporaryPassword !== undefined &&
    typeof temporaryPassword !== "string"
  )
    throw new Error("user response is malformed");
  return {
    ...(typeof temporaryPassword === "string" ? { temporaryPassword } : {}),
    user: parseAdminUser(candidate),
  };
}

export async function listUsers(apiKey: string): Promise<AdminUser[]> {
  const data = await apiJson<unknown>(apiKey, "/api/admin/users");
  if (
    typeof data !== "object" ||
    data === null ||
    !Array.isArray((data as { users?: unknown }).users)
  )
    throw new Error("users response is malformed");
  return (data as { users: unknown[] }).users.map(parseAdminUser);
}

export async function createUser(
  apiKey: string,
  request: CreateUserRequest,
): Promise<IssuedUser> {
  const data = await apiJson<unknown>(apiKey, "/api/admin/users", {
    body: JSON.stringify(request),
    headers: { "content-type": "application/json" },
    method: "POST",
  });
  return extractUser(data);
}

export async function updateUser(
  apiKey: string,
  id: number,
  request: UpdateUserRequest,
): Promise<AdminUser> {
  const data = await apiJson<unknown>(apiKey, `/api/admin/users/${id}`, {
    body: JSON.stringify(request),
    headers: { "content-type": "application/json" },
    method: "PATCH",
  });
  return extractUser(data).user;
}

// EdgeR generates the new password and answers it once, in
// `temporaryPassword`.
export async function resetUserPassword(
  apiKey: string,
  id: number,
): Promise<IssuedUser> {
  const data = await apiJson<unknown>(
    apiKey,
    `/api/admin/users/${id}/reset-password`,
    {
      body: "{}",
      headers: { "content-type": "application/json" },
      method: "POST",
    },
  );
  return extractUser(data);
}

export async function deleteUser(apiKey: string, id: number): Promise<void> {
  await apiJson(apiKey, `/api/admin/users/${id}`, { method: "DELETE" });
}

// POST /api/admin/me/password — {current, new} for `ses-` session
// credentials only. A success answers either with the rotated session token
// ({"token":"ses-…"}) or without one (the runtime requires a fresh login);
// both are honest outcomes and never leak either password. Failure is a
// bare ApiError with the status: the request body is not kept in the error,
// and only a 400 keeps the server's fixed validation message (the change
// screen shows it verbatim); any other status keeps the fixed copy.
export async function changeMyPassword(
  token: string,
  current: string,
  next: string,
): Promise<string | null> {
  const response = await fetch(runtimeUrl("/api/admin/me/password"), {
    body: JSON.stringify({ current, new: next }),
    headers: {
      "content-type": "application/json",
      "x-api-key": token,
    },
    method: "POST",
  });
  if (!response.ok) {
    // A 400 carries the server's fixed validation copy (for example: the new
    // password must differ from the current one); the change screen shows it
    // verbatim. Every other status keeps the fixed copy: credential values
    // must never surface in error text.
    let message = "password change failed";
    if (response.status === 400) {
      const data = (await response.json().catch(() => null)) as {
        message?: unknown;
      } | null;
      if (data !== null && typeof data.message === "string" && data.message.length > 0) {
        message = data.message;
      }
    }
    throw new ApiError(response.status, message);
  }
  const data = (await response.json().catch(() => null)) as {
    token?: unknown;
  } | null;
  if (data === null) return null;
  if (typeof data.token === "string" && data.token.length > 0) return data.token;
  return null;
}

// Mirror of the server's strong-password policy (console_auth
// validate_password_policy): 12–128 characters with at least one letter, one
// digit and one symbol. The server validates; this only keeps the form honest
// before submit, so the copy and the rule stay aligned.
export type PasswordPolicyIssue = "length" | "letter" | "digit" | "symbol";

export function passwordPolicyIssues(password: string): PasswordPolicyIssue[] {
  const chars = [...password];
  const issues: PasswordPolicyIssue[] = [];
  if (chars.length < 12 || chars.length > 128) issues.push("length");
  if (!chars.some((char) => /[\p{L}]/u.test(char))) issues.push("letter");
  if (!chars.some((char) => /\d/.test(char))) issues.push("digit");
  if (!chars.some((char) => /[^\p{L}\p{N}\s]/u.test(char))) issues.push("symbol");
  return issues;
}

// Mirror of the story's username rule: [a-z0-9._-], 2–32 characters, no
// leading punctuation (no uppercase: the slug screen does not fold it either,
// and the server normalizes to lowercase). The server is the real barrier.
export function isValidUsername(username: string): boolean {
  return /^[a-z0-9][a-z0-9._-]{1,31}$/.test(username);
}
