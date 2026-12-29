import type { RuntimeData, RuntimeWorker } from "./api";

export type OverviewSeries = {
  /** Of every visit of the window. The ones of the points do not add up to it. */
  durationP95Ms: number | null;
  points?: { errorCount: number; requestCount: number }[];
};

export type AttentionItem = {
  detail:
    | { type: "disabled" }
    | { type: "health"; status: "degraded" | "failing" }
    | { type: "capacity"; queued: number; rejected: number; timedOut: number }
    | { type: "recent-error"; code?: string; count: number };
  kind: "capacity" | "disabled" | "health" | "recent-error";
  name: string;
  severity: "critical" | "warning";
  version?: string;
};

export type OverviewSummary = ReturnType<typeof buildOverviewSummary>;

export function buildOverviewSummary(
  data: RuntimeData,
  series?: OverviewSeries,
) {
  const points = series?.points ?? [];
  const runtimeWorkers = data.metricsStats?.workers ?? [];
  const health = {
    degraded: 0,
    failing: 0,
    healthy: 0,
    unobserved: 0,
  };
  const processes = {
    active: 0,
    idle: 0,
    max: 0,
    queued: 0,
    terminating: 0,
  };
  const attention: AttentionItem[] = [];

  for (const worker of data.workers) {
    if (worker.status === "disabled") {
      attention.push({
        detail: { type: "disabled" },
        kind: "disabled",
        name: worker.name,
        severity: "warning",
        version: worker.version,
      });
    }
  }

  // The table and the health distribution speak of the same versions: the
  // enabled ones in the catalog. A version the metrics snapshot still
  // remembers but the catalog no longer lists (deleted) — or a disabled
  // one — counts in neither, nor in health/capacity attention. Process
  // and queue totals still sum every runtime worker.
  const enabledKeys = new Set(
    data.workers
      .filter((worker) => worker.status !== "disabled")
      .map((worker) => `${worker.name}@${worker.version}`),
  );
  for (const worker of runtimeWorkers) {
    processes.active += worker.activeProcesses ?? 0;
    processes.idle += worker.idleProcesses ?? 0;
    processes.max += worker.maxProcesses ?? 0;
    processes.queued += worker.queued ?? 0;
    processes.terminating += worker.terminatingProcesses ?? 0;
    if (!enabledKeys.has(`${worker.name}@${worker.version}`)) continue;

    const status = normalizeHealth(worker.health?.status);
    health[status] += 1;

    if (status === "degraded" || status === "failing") {
      attention.push({
        detail: { type: "health", status },
        kind: "health",
        name: worker.name,
        severity: status === "failing" ? "critical" : "warning",
        version: worker.version,
      });
    }

    const rejected = worker.rejectedTotal ?? 0;
    const timedOut = worker.timeoutTotal ?? 0;
    const queued = worker.queued ?? 0;
    if (rejected > 0 || timedOut > 0 || queued > 0) {
      attention.push({
        detail: { type: "capacity", queued, rejected, timedOut },
        kind: "capacity",
        name: worker.name,
        severity: "warning",
        version: worker.version,
      });
    }
  }

  for (const [name, value] of Object.entries(data.workerErrors)) {
    if ((value.count ?? 0) === 0) continue;
    attention.push({
      detail: {
        type: "recent-error",
        code: value.latest?.code,
        count: value.count ?? 0,
      },
      kind: "recent-error",
      name,
      severity: "warning",
    });
  }

  const requests5m = points.reduce(
    (sum, point) => sum + point.requestCount,
    0,
  );
  const errors5m = points.reduce((sum, point) => sum + point.errorCount, 0);
  const pool = data.metricsStats?.pool;
  const hits = pool?.cacheHits ?? 0;
  const misses = pool?.cacheMisses ?? 0;
  const cacheHitRate =
    hits + misses === 0 ? null : Math.round((hits / (hits + misses)) * 100);
  const runtimeWorkerKeys = new Set(
    runtimeWorkers.map((worker) => `${worker.name}@${worker.version}`),
  );
  const catalogOnlyWorkers: RuntimeWorker[] = data.workers
    .filter(
      (worker) =>
        worker.status !== "disabled" &&
        !runtimeWorkerKeys.has(`${worker.name}@${worker.version}`),
    )
    .map((worker) => ({
      health: { status: "unobserved" },
      name: worker.name,
      version: worker.version,
    }));
  // An enabled version with no visits at all is unobserved too.
  health.unobserved += catalogOnlyWorkers.length;
  const topWorkers = [
    ...runtimeWorkers.filter((worker) =>
      enabledKeys.has(`${worker.name}@${worker.version}`)
    ),
    ...catalogOnlyWorkers,
  ]
    .sort(compareWorkerActivity)
    .slice(0, 6);
  const appKeys = new Set(
    data.workers.map((worker) => `${worker.namespace ?? ""}/${worker.name}`),
  );
  const status: "critical" | "degraded" | "healthy" =
    health.failing > 0
      ? "critical"
      : attention.length > 0 || errors5m > 0
        ? "degraded"
        : "healthy";

  return {
    apps: appKeys.size,
    attention,
    cacheHitRate,
    errors5m,
    health,
    p95Ms: series?.durationP95Ms ?? null,
    processes,
    requests5m,
    routable: data.workers.filter((worker) => worker.status !== "disabled")
      .length,
    status,
    topWorkers,
    versions: data.workers.length,
  };
}

function normalizeHealth(
  status?: string,
): "degraded" | "failing" | "healthy" | "unobserved" {
  if (["degraded", "failing", "healthy"].includes(status ?? "")) {
    return status as "degraded" | "failing" | "healthy";
  }
  return "unobserved";
}

function compareWorkerActivity(a: RuntimeWorker, b: RuntimeWorker) {
  const byRequests = (b.requestTotal ?? 0) - (a.requestTotal ?? 0);
  if (byRequests !== 0) return byRequests;
  return (b.requestDurationMsP95 ?? 0) - (a.requestDurationMsP95 ?? 0);
}
