import { Button } from "@edger/ui/components/ui/button";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupInput,
} from "@edger/ui/components/ui/input-group";
import {
  RefreshCwIcon,
  RocketIcon,
  SearchIcon,
} from "@edger/ui/icons/lucide";
import * as React from "react";

import {
  apiJson,
  can,
  type LiveDeployment,
  listLiveDeployments,
  missingReason,
  type RuntimeData,
  type Worker,
  workerBasePath,
  workerUrl,
} from "../lib/api";
import { actorLabel, byLine, type ByLabels } from "../lib/deployments";
import { formatFull, formatWhen } from "../lib/format";
import { fill, useI18n } from "../lib/i18n";
import { oldest, useLiveQuery } from "../lib/live-query";
import { cpanelBasePath, routePath, type Target } from "../lib/route";
import { servingVersion } from "../lib/versions";
import type { AccessStats } from "./access-metrics";
import { DeployDialog } from "./deploy-dialog";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  type DataTableColumnDef,
  useDataTable,
} from "./data-table";
import { Health, LoadError, StaleNotice } from "./live-state";

// The list of applications (EDG-221): one row per app, as in Cloudflare. The
// versions live in the page of the app; the row says what answers, when it
// went live, and what it served in the last day. The deployments and the
// visits come from their own reads, which never hold the table back: without
// them the table still shows the apps and the versions from the runtime list.

const cpanelBase = cpanelBasePath(workerBasePath);

/** One line of the table: the app and the version answering its visits. */
type AppRow = {
  name: string;
  /** The version the unversioned route answers; absent when nothing answers. */
  serving?: Worker;
  versions: Worker[];
};

export function AppList({
  apiKey,
  data,
  onOpen,
  onOpenApp,
  onRefresh,
  staleSince,
}: {
  apiKey: string;
  data: RuntimeData;
  /** Opens the screen of one version (the deploy result's buttons). */
  onOpen(
    worker: Target,
    view: "files" | "logs" | "observability" | "secrets",
  ): void;
  /** Opens the Deployments screen of one app (the name and the result). */
  onOpenApp(name: string): void;
  onRefresh(): Promise<void>;
  /** When `data` was read, set only while it is not up to date. */
  staleSince?: number;
}) {
  const [query, setQuery] = React.useState("");
  const [deployOpen, setDeployOpen] = React.useState(false);
  const { locale, t } = useI18n();
  const principal = data.principal;
  const canDeploy = can(principal, "workers:install");
  const canObserve = can(principal, "observability:read");
  const words = React.useMemo(
    () => ({ today: t("format.today"), yesterday: t("format.yesterday") }),
    [t],
  );
  const byLabels: ByLabels = React.useMemo(
    () => ({
      actorKey: t("deployments.actorKey"),
      actorOtherKey: t("deployments.actorOtherKey"),
      actorPerson: t("deployments.actorPerson"),
      api: "API",
      console: t("deployments.viaConsole"),
      mcp: "MCP",
      template: t("deployments.by"),
    }),
    [t],
  );
  // The row that took each answering default in place. Its failure says so
  // above the table; the versions still come from the runtime list.
  const live$ = useLiveQuery({
    queryFn: () => listLiveDeployments(apiKey),
    queryKey: ["cpanel", "live-deployments", apiKey],
    refetchInterval: 5000,
  });
  const liveByApp = React.useMemo(
    () => new Map<string, LiveDeployment>((live$.data ?? []).map((r) => [r.app, r])),
    [live$.data],
  );
  // The same 24-hour read the all-apps Metrics screen makes, under the same
  // key; without the permission there is no column and no read.
  const visits$ = useLiveQuery({
    enabled: canObserve,
    queryFn: () =>
      apiJson<AccessStats>(
        apiKey,
        `/api/admin/observability/access?${new URLSearchParams({
          range: "24h",
        })}`,
      ),
    queryKey: ["cpanel", "access", apiKey, null, "24h"],
    // The screen's own cadence: a row that stops answering goes stale with
    // the rest of the table, so the notice of it is said once.
    refetchInterval: 5000,
  });
  const visitsData = visits$.data;
  const visitsError = visits$.error;
  const visitsByApp = React.useMemo(
    () =>
      new Map<string, number>(
        (visitsData?.apps ?? []).map((app) => [app.name, app.requests]),
      ),
    [visitsData],
  );
  const grouped = new Map<string, Worker[]>();
  data.workers.forEach((worker) =>
    grouped.set(worker.name, [...(grouped.get(worker.name) ?? []), worker]),
  );
  const rows: AppRow[] = [...grouped.entries()]
    .map(([name, versions]) => {
      const version = servingVersion(versions);
      return {
        name,
        serving: versions.find((worker) => worker.version === version),
        versions,
      };
    })
    .sort((left, right) => (left.name < right.name ? -1 : 1));
  const normalized = query.trim().toLowerCase();
  const visible = rows.filter(
    (row) =>
      !normalized ||
      row.name.toLowerCase().includes(normalized) ||
      row.versions.some((worker) => worker.version.includes(normalized)),
  );
  const columns = React.useMemo<DataTableColumnDef<AppRow>[]>(
    () => [
      {
        accessorKey: "name",
        header: ({ column }) => (
          <DataGridColumnHeader
            column={column}
            label={t("workers.table.app")}
          />
        ),
        cell: ({ row }) => {
          const url = row.original.serving
            ? workerUrl(row.original.serving, data.appsUrl)
            : null;
          // The address without its scheme: the line says where the app is,
          // it is not a second way to open it. No address, no second line.
          const shown = url?.replace(/^[a-z][a-z0-9+.-]*:\/\//i, "");
          return (
            <div className="min-w-0">
              <a
                aria-label={fill(t("deployments.appDescription"), {
                  app: row.original.name,
                })}
                className="block truncate font-medium hover:underline"
                href={routePath(
                  { app: row.original.name, path: "", view: "deployments" },
                  cpanelBase,
                )}
                onClick={(event) => {
                  if (event.metaKey || event.ctrlKey) return;
                  event.preventDefault();
                  onOpenApp(row.original.name);
                }}
                title={row.original.name}
              >
                {row.original.name}
              </a>
              {shown && (
                <a
                  className="block truncate text-xs text-muted-foreground hover:underline"
                  href={url ?? undefined}
                  rel="noopener noreferrer"
                  target="_blank"
                  title={url ?? undefined}
                >
                  {shown}
                </a>
              )}
            </div>
          );
        },
        // The one that stretches; the others fit beside it at 820 pixels.
        size: 125,
      },
      {
        accessorFn: (row: AppRow) => (row.serving ? "live" : "off"),
        header: ({ column }) => (
          <DataGridColumnHeader
            column={column}
            label={t("workers.table.status")}
          />
        ),
        cell: ({ row }) => {
          if (!row.original.serving)
            return (
              <span className="inline-flex items-center gap-2 text-sm">
                <span className="size-2 rounded-full bg-muted-foreground/40" />
                {t("workers.status.off")}
              </span>
            );
          // The health of the answering version only belongs to someone who
          // may read the runtime.
          if (!canObserve) return <span aria-hidden>—</span>;
          return (
            <Health
              health={data.metricsStats?.workers?.find(
                (candidate) =>
                  candidate.name === row.original.name &&
                  candidate.version === row.original.serving?.version,
              )?.health}
            />
          );
        },
        id: "status",
        size: 135,
      },
      {
        accessorFn: (row: AppRow) => row.serving?.version ?? "",
        cell: ({ row }) => {
          const serving = row.original.serving;
          if (!serving) return <span aria-hidden>—</span>;
          // The two reads are apart: a change that one of them does not have
          // yet never gives the time of a version to another one.
          const found = liveByApp.get(row.original.name);
          const live = found?.default === serving.version ? found : undefined;
          return (
            <div className="min-w-0">
              <span className="block truncate">
                {serving.version}
              </span>
              {live !== undefined && (
                <LiveByLine labels={byLabels} row={live} words={words} />
              )}
            </div>
          );
        },
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("workers.table.live")} />
        ),
        id: "live",
        size: 165,
      },
      ...(canObserve
        ? ([
            {
              accessorFn: (row: AppRow) => visitsByApp.get(row.name) ?? 0,
              cell: ({ row }) => {
                // Not read yet, or the installation does not count visits:
                // that is not the same as no visit.
                if (!visitsData?.enabled) return "—";
                const visits = visitsByApp.get(row.original.name) ?? 0;
                return (
                  <span title={new Intl.NumberFormat(locale).format(visits)}>
                    {new Intl.NumberFormat(locale, {
                      notation: "compact",
                      maximumFractionDigits: 1,
                    }).format(visits)}
                  </span>
                );
              },
              header: ({ column }) => (
                <DataGridColumnHeader
                  column={column}
                  label={t("workers.table.visits")}
                />
              ),
              id: "visits",
              size: 145,
            },
          ] as DataTableColumnDef<AppRow>[])
        : []),
    ],
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the data reads and the locale are the inputs
    [
      byLabels,
      canObserve,
      data.appsUrl,
      data.metricsStats,
      liveByApp,
      locale,
      t,
      visitsByApp,
      visitsData,
      words,
    ],
  );
  const { table } = useDataTable<AppRow>({
    columns,
    data: visible,
    initialState: {
      pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE },
      sorting: [{ desc: false, id: "name" }],
    },
  });
  // An account that could see every app says the installation has none; one
  // whose scope matches nothing keeps the scope's own text. A scope is open
  // when the list is absent or carries `*` (an empty list allows nothing).
  const openScope = (list?: string[]) =>
    list === undefined || list.includes("*");
  const seesEveryApp =
    principal.isRoot === true ||
    (openScope(principal.namespaces) && openScope(principal.workers));
  const noApps = data.workers.length === 0 && seesEveryApp;
  const searchWithoutResult =
    data.workers.length > 0 && visible.length === 0 && normalized !== "";
  return (
    <div className="grid gap-4">
      <div className="flex flex-wrap items-center gap-2">
        {/* Without an app there is nothing to search, and the button to
            deploy is in the middle of the page. */}
        {!noApps && (
          <InputGroup className="w-64">
            <InputGroupAddon>
              <SearchIcon />
            </InputGroupAddon>
            <InputGroupInput
              aria-label={t("workers.search")}
              onChange={(event) => {
                setQuery(event.currentTarget.value);
                table.setPageIndex(0);
              }}
              placeholder={t("workers.search.placeholder")}
              value={query}
            />
          </InputGroup>
        )}
        <div className="ml-auto flex items-center gap-2">
          {canDeploy && (
            <Button onClick={() => void onRefresh()} variant="outline">
              <RefreshCwIcon />
              {t("workers.refresh")}
            </Button>
          )}
          {canDeploy && !noApps && (
            <Button onClick={() => setDeployOpen(true)}>
              <RocketIcon />
              {t("workers.deploy")}
            </Button>
          )}
        </div>
      </div>
      <StaleNotice
        since={oldest(
          staleSince,
          data.metricsFailure?.since,
          data.workerErrorsFailure?.since,
          live$.staleSince,
          visits$.staleSince,
        )}
      />
      <LoadError
        messages={[
          missingReason(data.metricsFailure),
          missingReason(data.workerErrorsFailure),
          live$.error && live$.data === undefined
            ? t("workers.liveError")
            : undefined,
          canObserve && visitsError && visitsData === undefined
            ? t("workers.visitsError")
            : undefined,
        ]}
      />
      {noApps ? (
        <div className="grid justify-items-center gap-3 py-16 text-center">
          <span className="grid size-14 place-items-center rounded-full bg-primary/15 text-primary">
            <RocketIcon className="size-7" />
          </span>
          <strong className="text-lg">{t("workers.empty.title")}</strong>
          <p className="max-w-prose text-sm text-muted-foreground">
            {t("workers.empty.hint")}
          </p>
          {canDeploy && (
            <Button onClick={() => setDeployOpen(true)}>
              <RocketIcon />
              {t("workers.deploy")}
            </Button>
          )}
        </div>
      ) : data.workers.length === 0 ? (
        <p className="py-8 text-center text-sm text-muted-foreground">
          {t("workers.none")}
        </p>
      ) : (
        <DataGrid
          elasticColumnId="name"
          emptyText={
            searchWithoutResult ? (
              <span className="grid justify-items-center gap-2">
                {t("workers.empty")}
                <Button
                  onClick={() => {
                    setQuery("");
                    table.setPageIndex(0);
                  }}
                  size="sm"
                  variant="outline"
                >
                  {t("workers.clearSearch")}
                </Button>
              </span>
            ) : (
              t("workers.none")
            )
          }
          fixedLayout
          table={table}
        />
      )}
      <DeployDialog
        apiKey={apiKey}
        appsUrl={data.appsUrl}
        onDeployed={() => onRefresh()}
        onOpen={(worker, view) => onOpen(worker, view)}
        onOpenApp={onOpenApp}
        onOpenChange={setDeployOpen}
        open={deployOpen}
        principal={principal}
      />
    </div>
  );
}

/** "{when}, by {name}" under the version. The channel of the way stays in
 * the `title`, where the whole moment and the whole line fit. */
function LiveByLine({
  labels,
  row,
  words,
}: {
  labels: ByLabels;
  row: LiveDeployment;
  words: { today: string; yesterday: string };
}) {
  const { locale, t } = useI18n();
  const full = formatFull(locale, row.at);
  return (
    <small
      className="block truncate text-muted-foreground"
      title={`${full} · ${byLine(labels, row)}`}
    >
      <time aria-label={full} dateTime={row.at}>
        {formatWhen(locale, row.at, words)}
      </time>
      {`, ${fill(t("workers.liveBy"), { name: actorLabel(labels, row) })}`}
    </small>
  );
}
