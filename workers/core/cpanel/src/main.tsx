import { zipSync } from "fflate";
import {
  QueryClient,
  QueryClientProvider,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import {
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import * as React from "react";
import { createPortal } from "react-dom";
import { createRoot } from "react-dom/client";
import { CartesianGrid, Line, LineChart, XAxis } from "recharts";

import { Badge } from "@edger/ui/components/ui/badge";
import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import {
  ChartContainer,
  ChartTooltip,
  ChartTooltipContent,
  type ChartConfig,
} from "@edger/ui/components/ui/chart";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@edger/ui/components/ui/dropdown-menu";
import { Input } from "@edger/ui/components/ui/input";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupInput,
} from "@edger/ui/components/ui/input-group";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@edger/ui/components/ui/select";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@edger/ui/components/ui/sheet";
import { Skeleton } from "@edger/ui/components/ui/skeleton";
import {
  Sidebar,
  SidebarContent,
  SidebarGroup,
  SidebarGroupLabel,
  SidebarHeader,
  SidebarInset,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarProvider,
} from "@edger/ui/components/ui/sidebar";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@edger/ui/components/ui/table";
import {
  Tabs,
  TabsContent,
  TabsList,
  TabsTrigger,
} from "@edger/ui/components/ui/tabs";
import { TooltipProvider } from "@edger/ui/components/ui/tooltip";
import {
  ActivityIcon,
  ArrowLeftIcon,
  CircleAlertIcon,
  CopyIcon,
  CpuIcon,
  DownloadIcon,
  ExternalLinkIcon,
  FileIcon,
  FolderIcon,
  FolderOpenIcon,
  GaugeIcon,
  KeyRoundIcon,
  LayoutDashboardIcon,
  LogOutIcon,
  RefreshCwIcon,
  SearchIcon,
  SettingsIcon,
  ShieldCheckIcon,
  Trash2Icon,
  UploadIcon,
} from "@edger/ui/icons/lucide";
import { ThemeProvider } from "@edger/ui/lib/theme";

import "./app.css";
import { AccessMetrics } from "./components/access-metrics";
import { AppList } from "./components/app-list";
import { EnvFileResult, type ImportedEnv } from "./components/deploy-result";
import { SavedOutput } from "./components/saved-output";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  useDataTable,
  type DataTableColumnDef,
} from "./components/data-table";
import { ConsoleSessions } from "./components/console-sessions";
import { ConsoleSettings } from "./components/console-settings";
import { ApiKeys } from "./components/api-keys";
import { PageTitleHelp } from "./components/page-title-help";
import { PasswordChangeScreen } from "./components/password-change";
import { Overview } from "./components/overview";
import { PublishDialog } from "./components/publish-dialog";
import { ReasonedButton } from "./components/reasoned-button";
import { WorkerEnv } from "./components/worker-env";
import { WorkerSecrets } from "./components/worker-secrets";
import { RoutingPolicyPanel } from "./components/routing-policy";
import { ConfirmDialog } from "./components/confirm-dialog";
import { FirstLoadError } from "./components/first-load-error";
import { AdminLogin } from "./components/login";
import { ChangePasswordDialog, ConsoleUsers } from "./components/console-users";
import { LanguageMenu, ThemeMenu } from "./components/preference-menus";
import {
  fill,
  I18nProvider,
  type TranslationKey,
  useI18n,
} from "./lib/i18n";
import { dataStaleSince, oldest, useLiveQuery } from "./lib/live-query";
import { servingVersion } from "./lib/versions";
import {
  adminSession,
  apiDownload,
  apiJson,
  can,
  compareSemver,
  canChangeApp,
  canManageKeys,
  clearSession,
  isCredentialRefused,
  isPasswordChangeRequired,
  isSessionToken,
  isUserManager,
  loadAll,
  missingReason,
  retryRead,
  SESSION_KEY,
  type OperationalEvent,
  type Principal,
  type RuntimeData,
  workerBasePath,
  workerUrl,
} from "./lib/api";
import {
  deleteDialogText,
  deleteEntriesCacheUpdates,
  deletablePaths,
  REVISION_FILE,
  type DeleteTarget,
  type FileEntry,
  type FilesDeleteResponse,
} from "./lib/files";
import {
  ActionError,
  LoadError,
  MissingPermission,
  StaleNotice,
} from "./components/live-state";
import { AppBreadcrumb, AppTabs } from "./components/app-frame";
import { AppDeployments } from "./components/app-deployments";
import {
  ActionButton,
  clearVersionActionNotices,
} from "./components/version-actions";
import { MetricCard } from "./components/metric-card";
import {
  cpanelBasePath,
  readRoute,
  routePath,
  type RouteState,
  type Target,
  type View,
} from "./lib/route";

// The mount comes from the runtime-injected <base href>; every SPA URL is
// built under this prefix so navigation stays inside the proxy prefix.
const cpanelBase = cpanelBasePath(workerBasePath);

const NAVIGATION = [
  {
    descriptionKey: "nav.overview.description" as TranslationKey,
    icon: GaugeIcon,
    id: "overview" as const,
    titleKey: "nav.overview" as TranslationKey,
  },
  {
    // The name of the screen and its table say it all.
    descriptionKey: undefined,
    icon: CpuIcon,
    id: "workers" as const,
    titleKey: "nav.workers" as TranslationKey,
  },
  {
    descriptionKey: "nav.metrics.description" as TranslationKey,
    icon: LayoutDashboardIcon,
    id: "metrics" as const,
    titleKey: "nav.metrics" as TranslationKey,
  },
  {
    descriptionKey: "nav.observability.description" as TranslationKey,
    icon: ActivityIcon,
    id: "observability" as const,
    titleKey: "nav.observability" as TranslationKey,
  },
  {
    descriptionKey: "nav.keys.description" as TranslationKey,
    icon: KeyRoundIcon,
    id: "keys" as const,
    titleKey: "nav.keys" as TranslationKey,
  },
  {
    descriptionKey: "nav.users.description" as TranslationKey,
    icon: ShieldCheckIcon,
    id: "users" as const,
    titleKey: "nav.users" as TranslationKey,
  },
  {
    descriptionKey: "nav.sessions.description" as TranslationKey,
    icon: LogOutIcon,
    id: "sessions" as const,
    titleKey: "nav.sessions" as TranslationKey,
  },
  {
    descriptionKey: "nav.settings.description" as TranslationKey,
    icon: SettingsIcon,
    id: "settings" as const,
    titleKey: "nav.settings" as TranslationKey,
  },
];

function formatBytes(bytes: number, locale?: string) {
  if (!bytes) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const formatted = new Intl.NumberFormat(locale, {
    maximumFractionDigits: unit === 0 ? 0 : 1,
    minimumFractionDigits: unit === 0 ? 0 : 1,
  }).format(value);
  return `${formatted} ${units[unit]}`;
}

function formatCount(locale: string | undefined, count: number) {
  return new Intl.NumberFormat(locale).format(count);
}

function bytesBody(bytes: Uint8Array): ArrayBuffer {
  return bytes.buffer.slice(
    bytes.byteOffset,
    bytes.byteOffset + bytes.byteLength,
  ) as ArrayBuffer;
}

const PageActionsContext = React.createContext<HTMLElement | null>(null);

function PageActions({ children }: { children: React.ReactNode }) {
  const target = React.useContext(PageActionsContext);
  return target ? createPortal(children, target) : null;
}

// The two actions of the app itself (EDG-221), in the header of every tab:
// Open, at the address of the version that answers, off with the reason of
// the version menu when no visit reaches it; and Publish, which accepts only
// this app's package. The verb is Publish everywhere; system apps follow the
// root rule through canChangeApp.
function AppHeaderActions({
  apiKey,
  app,
  data,
  onDeployed,
}: {
  apiKey: string;
  app: string;
  data: RuntimeData;
  onDeployed(): Promise<void>;
}) {
  const { t } = useI18n();
  const [publishOpen, setPublishOpen] = React.useState(false);
  const versions = data.workers.filter((worker) => worker.name === app);
  const served = servingVersion(versions);
  const serving = versions.find((worker) => worker.version === served);
  const url = serving ? workerUrl(serving, data.appsUrl) : null;
  const noUrl =
    app === "cpanel"
      ? t("workers.action.openUrl.console")
      : serving?.status === "disabled"
        ? t("workers.action.openUrl.disabled")
        : url === null
          ? t("workers.action.openUrl.none")
          : undefined;
  return (
    <>
      {url && noUrl === undefined ? (
        <Button
          onClick={() => window.open(url, "_blank", "noopener,noreferrer")}
          variant="outline"
        >
          <ExternalLinkIcon />
          {t("app.open")}
        </Button>
      ) : (
        <ReasonedButton
          reason={noUrl ?? t("workers.action.openUrl.none")}
          variant="outline"
        >
          <ExternalLinkIcon />
          {t("app.open")}
        </ReasonedButton>
      )}
      {can(data.principal, "workers:install") &&
        (canChangeApp(data.principal, "workers:install", app) ? (
          <Button onClick={() => setPublishOpen(true)}>
            <UploadIcon />
            {t("deploy.publish")}
          </Button>
        ) : (
          // A system app publishes only with the root credential.
          <ReasonedButton reason={t("deploy.publish.core")} variant="outline">
            <UploadIcon />
            {t("deploy.publish")}
          </ReasonedButton>
        ))}
      <PublishDialog
        answering={serving !== undefined}
        apiKey={apiKey}
        app={app}
        appsUrl={data.appsUrl}
        onClosed={() => undefined}
        onDeployed={onDeployed}
        onOpenChange={setPublishOpen}
        open={publishOpen}
        principal={data.principal}
      />
    </>
  );
}

function Observability({
  apiKey,
  data,
  staleSince,
  target,
}: {
  apiKey: string;
  data: RuntimeData;
  staleSince?: number;
  target?: Target;
}) {
  const { locale, t } = useI18n();
  const seriesQuery = useLiveQuery({
    queryKey: ["cpanel", "series", apiKey, target],
    queryFn: () =>
      apiJson<{
        bucketMs: number;
        durationP95Ms: number | null;
        partialWindow?: boolean;
        points: Array<{
          durationP95Ms: number | null;
          errorCount: number;
          requestCount: number;
          startMs: number;
        }>;
      }>(
        apiKey,
        `/api/admin/observability/series?windowMs=300000&bucketMs=15000${target ? `&worker=${encodeURIComponent(target.name)}&version=${encodeURIComponent(target.version)}` : ""}`,
      ),
    refetchInterval: 5000,
  });
  const points = seriesQuery.data?.points ?? [];
  // A count is a fact about the app, so it waits for the first answer.
  const measured = (value: string) =>
    seriesQuery.data ? value : seriesQuery.error ? t("observability.noData") : undefined;
  const chartData = points.map((point) => ({
    at: new Date(point.startMs).toLocaleTimeString(locale, {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    }),
    errors: point.errorCount,
    latency: point.durationP95Ms ?? 0,
    requests: point.requestCount,
  }));
  const runtimeWorkers = target
    ? (data.metricsStats?.workers?.filter(
        (worker) =>
          worker.name === target.name && worker.version === target.version,
      ) ?? [])
    : (data.metricsStats?.workers ?? []);
  const active = runtimeWorkers.reduce(
    (sum, worker) => sum + (worker.activeProcesses ?? 0),
    0,
  );
  const idle = runtimeWorkers.reduce(
    (sum, worker) => sum + (worker.idleProcesses ?? 0),
    0,
  );
  const requests = points.reduce((sum, point) => sum + point.requestCount, 0);
  const errors = points.reduce((sum, point) => sum + point.errorCount, 0);
  const p95 = seriesQuery.data?.durationP95Ms;
  const config = {
    requests: { color: "var(--chart-2)", label: t("observability.requests.label") },
    errors: { color: "var(--chart-5)", label: t("observability.errors.label") },
    latency: { color: "var(--chart-4)", label: t("observability.latency.unit") },
  } satisfies ChartConfig;
  return (
    <div className="grid gap-4">
      <StaleNotice
        since={oldest(
          staleSince,
          data.metricsFailure?.since,
          seriesQuery.staleSince,
        )}
      />
      {seriesQuery.loading && (
        <p className="sr-only" role="status">
          {t("observability.loading")}
        </p>
      )}
      <LoadError
        messages={[
          seriesQuery.error?.message,
          missingReason(data.metricsFailure),
        ]}
      />
      <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
        <MetricCard
          description={t("observability.requests.description")}
          icon={GaugeIcon}
          label={t("observability.requests.label")}
          value={measured(formatCount(locale, requests))}
        />
        <MetricCard
          description={t("observability.latency.description")}
          icon={ActivityIcon}
          label={t("observability.latency.label")}
          value={measured(p95 == null ? t("observability.noData") : `${formatCount(locale, p95)} ms`)}
        />
        <MetricCard
          description={t("observability.errors.description")}
          icon={CircleAlertIcon}
          label={t("observability.errors.label")}
          value={measured(formatCount(locale, errors))}
        />
        <MetricCard
          description={t("observability.processes.description")}
          icon={CpuIcon}
          label={t("observability.processes.label")}
          value={
            data.metricsStats
              ? fill(t("observability.processes.activeIdle"), {
                  active: formatCount(locale, active),
                  idle: formatCount(locale, idle),
                })
              : t("observability.noData")
          }
        />
      </div>
      <Card>
        <CardHeader>
          <CardTitle>{t("observability.title")}</CardTitle>
          <CardDescription>
            {t("observability.description")}
          </CardDescription>
          <CardAction>
            <Badge variant="outline">{t("observability.liveBadge")}</Badge>
          </CardAction>
        </CardHeader>
        <CardContent>
          {seriesQuery.loading ? (
            <Skeleton className="h-72 w-full" />
          ) : (
            <ChartContainer className="h-72 w-full" config={config}>
              <LineChart data={chartData}>
                <CartesianGrid vertical={false} />
                <XAxis
                  dataKey="at"
                  tickLine={false}
                  axisLine={false}
                  minTickGap={24}
                />
                <ChartTooltip content={<ChartTooltipContent />} />
                <Line
                  dataKey="requests"
                  stroke="var(--color-requests)"
                  strokeWidth={2}
                  dot={false}
                />
                <Line
                  dataKey="errors"
                  stroke="var(--color-errors)"
                  strokeWidth={2}
                  dot={false}
                />
                <Line
                  dataKey="latency"
                  stroke="var(--color-latency)"
                  strokeWidth={2}
                  dot={false}
                />
              </LineChart>
            </ChartContainer>
          )}
        </CardContent>
      </Card>
    </div>
  );
}

function Logs({
  apiKey,
  openedEvent,
  target,
}: {
  apiKey: string;
  /** An event chosen in another screen, whose details open with this one. */
  openedEvent?: OperationalEvent;
  target?: Target;
}) {
  const { locale, t } = useI18n();
  const [levels, setLevels] = React.useState<string[]>([]);
  const [query, setQuery] = React.useState("");
  const [selectedEvent, setSelectedEvent] =
    React.useState<OperationalEvent | null>(openedEvent ?? null);
  const levelLabels: Record<string, string> = {
    all: t("logs.level.all"),
    error: t("logs.level.error"),
    info: t("logs.level.info"),
    warn: t("logs.level.warn"),
  };
  const formatLogTime = (atMs: number) => new Date(atMs).toLocaleString(locale);
  const eventsQuery = useLiveQuery({
    queryKey: ["cpanel", "events", apiKey, target],
    queryFn: () => {
      const params = new URLSearchParams({ limit: "500" });
      if (target) {
        params.set("worker", target.name);
        params.set("version", target.version);
      }
      return apiJson<{
        events: OperationalEvent[];
        stats?: Record<string, number>;
      }>(apiKey, `/api/admin/observability/events?${params}`);
    },
    refetchInterval: 5000,
  });
  const events = (eventsQuery.data?.events ?? []).filter(
    (event) =>
      (levels.length === 0 ||
        levels.some((selected) => event.level === selected)) &&
      (!query ||
        JSON.stringify(event).toLowerCase().includes(query.toLowerCase())),
  );
  const columns = React.useMemo<DataTableColumnDef<OperationalEvent>[]>(
    () => [
      {
        accessorKey: "atMs",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("logs.table.time")} />
        ),
        cell: ({ row }) => (
          <span className="text-muted-foreground">
            {formatLogTime(Number(row.original.atMs))}
          </span>
        ),
      },
      {
        accessorKey: "level",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("logs.table.level")} />
        ),
        cell: ({ row }) => (
          <Badge
            className={
              row.original.level === "error"
                ? "border-rose-200 bg-rose-50 text-rose-700 dark:border-rose-800 dark:bg-rose-950/40 dark:text-rose-300"
                : row.original.level === "warn"
                  ? "border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-800 dark:bg-amber-950/40 dark:text-amber-300"
                  : "border-sky-200 bg-sky-50 text-sky-700 dark:border-sky-800 dark:bg-sky-950/40 dark:text-sky-300"
            }
            variant="outline"
          >
            {levelLabels[row.original.level ?? "info"] ?? row.original.level ?? t("logs.level.info")}
          </Badge>
        ),
      },
      {
        accessorFn: (event) =>
          event.worker ? `${event.worker}@${event.version}` : "runtime",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("logs.table.worker")} />
        ),
        id: "worker",
        cell: ({ getValue }) => (
          <span className="font-mono text-xs">{String(getValue())}</span>
        ),
      },
      {
        accessorFn: (event) => event.kind ?? event.source ?? "-",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("logs.table.event")} />
        ),
        id: "event",
      },
      {
        accessorFn: (event) => event.outcome ?? event.status ?? "-",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("logs.table.outcome")} />
        ),
        id: "outcome",
      },
      {
        // Without a duration the event goes last, in both orders.
        accessorFn: (event) => event.durationMs ?? undefined,
        sortUndefined: "last",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("logs.table.duration")} />
        ),
        id: "durationMs",
        cell: ({ row }) =>
          row.original.durationMs == null
            ? "-"
            : `${formatCount(locale, row.original.durationMs)} ms`,
      },
    ],
    // eslint-disable-next-line react-hooks/exhaustive-deps -- levelLabels and formatLogTime are recreated with locale through t
    [locale, t],
  );
  const { table } = useDataTable<OperationalEvent>({
    columns,
    data: events,
    initialState: {
      pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE },
      sorting: [{ desc: true, id: "atMs" }],
    },
  });
  React.useEffect(() => {
    table.setPageIndex(0);
  }, [levels, query, table]);
  const detailFields = selectedEvent
    ? [
        [t("logs.detail.id"), selectedEvent.id],
        [
          t("logs.detail.timestamp"),
          selectedEvent.atMs == null
            ? undefined
            : new Date(selectedEvent.atMs).toLocaleString(locale),
        ],
        [t("logs.detail.source"), selectedEvent.source],
        [
          t("logs.detail.level"),
          selectedEvent.level
            ? (levelLabels[selectedEvent.level] ?? selectedEvent.level)
            : undefined,
        ],
        [t("logs.detail.namespace"), selectedEvent.namespace],
        [t("logs.detail.worker"), selectedEvent.worker],
        [t("logs.detail.version"), selectedEvent.version],
        [t("logs.detail.event"), selectedEvent.kind],
        [t("logs.detail.method"), selectedEvent.method],
        [t("logs.detail.path"), selectedEvent.path],
        [t("logs.detail.outcome"), selectedEvent.outcome],
        [t("logs.detail.status"), selectedEvent.status],
        [
          t("logs.detail.duration"),
          selectedEvent.durationMs == null
            ? undefined
            : `${formatCount(locale, selectedEvent.durationMs)} ms`,
        ],
        [t("logs.detail.processId"), selectedEvent.processId],
        [t("logs.detail.requestId"), selectedEvent.requestId],
        [t("logs.detail.traceId"), selectedEvent.traceId],
        [t("logs.detail.code"), selectedEvent.code],
        [t("logs.detail.message"), selectedEvent.message],
        [t("logs.detail.truncated"), selectedEvent.truncated],
        [t("logs.detail.droppedCount"), selectedEvent.droppedCount],
      ].filter(([, value]) => value !== undefined && value !== null)
    : [];
  return (
    <>
      <Card className="gap-3 overflow-visible rounded-none bg-transparent py-0 ring-0">
      <CardHeader className="px-0">
        <CardTitle className="col-start-1">
          {target
            ? fill(t("logs.titleWorker"), {
                name: target.name,
                version: target.version,
              })
            : t("logs.titleRuntime")}
        </CardTitle>
        <CardDescription className="col-start-1">
          {t("logs.description")}
        </CardDescription>
        <CardAction className="@max-xl/card-header:col-span-full @max-xl/card-header:col-start-1 @max-xl/card-header:row-span-1 @max-xl/card-header:row-start-3 @max-xl/card-header:w-full">
          <div className="flex gap-2">
            <InputGroup className="w-56 min-w-0 @max-xl/card-header:flex-1">
              <InputGroupAddon>
                <SearchIcon />
              </InputGroupAddon>
              <InputGroupInput
                aria-label={t("logs.search.aria")}
                value={query}
                onChange={(event) => setQuery(event.currentTarget.value)}
              />
            </InputGroup>
            <Select
              multiple
              value={levels}
              onValueChange={(value) => setLevels(value)}
            >
              <SelectTrigger aria-label={t("logs.filterLevels")} className="w-32">
                <SelectValue>
                  {levels.length === 0
                    ? levelLabels.all
                    : levels
                        .map((value) => levelLabels[value])
                        .join(", ")}
                </SelectValue>
              </SelectTrigger>
              <SelectContent>
                <SelectGroup>
                  {["info", "warn", "error"].map((value) => (
                    <SelectItem key={value} value={value}>
                      {levelLabels[value]}
                    </SelectItem>
                  ))}
                </SelectGroup>
              </SelectContent>
            </Select>
          </div>
        </CardAction>
      </CardHeader>
      <CardContent className="grid gap-3 px-0">
        <StaleNotice since={eventsQuery.staleSince} />
        {eventsQuery.data ? (
          <DataGrid
            emptyText={t("logs.empty")}
            onRowClick={setSelectedEvent}
            rowLabel={(event) =>
              fill(t("logs.rowLabel"), {
                kind: event.kind ?? event.source ?? t("logs.detail.event"),
              })
            }
            table={table}
          />
        ) : eventsQuery.error ? (
          <LoadError messages={[eventsQuery.error.message]} />
        ) : (
          <div className="grid gap-2">
            <p className="text-sm text-foreground" role="status">
              {t("logs.loading")}
            </p>
            <Skeleton className="h-24 w-full" />
          </div>
        )}
      </CardContent>
      </Card>
      <Sheet
        onOpenChange={(open) => {
          if (!open) setSelectedEvent(null);
        }}
        open={selectedEvent !== null}
      >
        <SheetContent
          className="data-[side=right]:w-full data-[side=right]:sm:max-w-2xl"
          closeLabel={t("dialog.close")}
        >
          <SheetHeader>
            <SheetTitle>{t("logs.details.title")}</SheetTitle>
            <SheetDescription>
              {t("logs.details.description")}
            </SheetDescription>
          </SheetHeader>
          {selectedEvent && (
            <div className="grid gap-4 overflow-y-auto px-4 pb-4">
              <dl className="grid gap-3">
                {detailFields.map(([label, value]) => (
                  <div
                    className="grid gap-1 border-b pb-3 last:border-0"
                    key={String(label)}
                  >
                    <dt className="font-medium text-muted-foreground text-xs uppercase tracking-wide">
                      {String(label)}
                    </dt>
                    <dd className="break-words font-mono text-sm">
                      {String(value)}
                    </dd>
                  </div>
                ))}
              </dl>
              <div className="grid gap-2">
                <div className="flex items-center justify-between">
                  <strong className="text-sm">{t("logs.json")}</strong>
                  <Button
                    onClick={() =>
                      void navigator.clipboard.writeText(
                        JSON.stringify(selectedEvent, null, 2),
                      )
                    }
                    size="sm"
                    variant="outline"
                  >
                    <CopyIcon />
                    {t("logs.copyJson")}
                  </Button>
                </div>
                <pre className="overflow-x-auto rounded-md bg-muted p-3 text-xs">
                  {JSON.stringify(selectedEvent, null, 2)}
                </pre>
              </div>
            </div>
          )}
        </SheetContent>
      </Sheet>
    </>
  );
}

/** The files, at the root of a version, that say what the app is. */
const MANIFEST_FILES = new Set(["manifest.yaml", "manifest.yml", "package.json"]);

function Files({
  apiKey,
  deletable,
  mutable,
  path,
  principal,
  setPath,
  target,
}: {
  apiKey: string;
  deletable: boolean;
  mutable: boolean;
  path: string;
  principal: Principal;
  setPath(path: string): void;
  target: Target;
}) {
  const { locale, plural, t } = useI18n();
  const queryClient = useQueryClient();
  const fileInput = React.useRef<HTMLInputElement>(null);
  const [downloadError, setDownloadError] = React.useState<Error | null>(null);
  const [downloading, setDownloading] = React.useState<string | null>(null);
  const [fileErrors, setFileErrors] = React.useState<string[]>([]);
  const [pendingDelete, setPendingDelete] =
    React.useState<DeleteTarget[] | null>(null);
  const [selected, setSelected] = React.useState<Set<string>>(
    () => new Set(),
  );
  const canDownload = can(principal, "files:read");
  const filesKey = ["cpanel", "files", apiKey, target, path];
  const filesQuery = useQuery({
    queryKey: filesKey,
    queryFn: () =>
      apiJson<{ entries: FileEntry[] }>(
        apiKey,
        `/api/admin/workers/${encodeURIComponent(target.name)}/files?${new URLSearchParams({ path, version: target.version })}`,
      ),
  });
  const entries = filesQuery.data?.entries ?? [];
  // The revision bookkeeping file is listed at the version root but is never
  // a deletion target: no checkbox, no row action, not part of "select all".
  const selectable = entries.filter((entry) => entry.name !== REVISION_FILE);
  React.useEffect(() => {
    setSelected(new Set());
    setFileErrors([]);
  }, [path, target.name, target.version]);
  const upload = useMutation({
    mutationFn: async (files: File[]) => {
      const map: Record<string, Uint8Array> = {};
      for (const file of files)
        map[file.webkitRelativePath || file.name] = new Uint8Array(
          await file.arrayBuffer(),
        );
      return apiJson<{ env?: ImportedEnv }>(
        apiKey,
        `/api/admin/workers/${encodeURIComponent(target.name)}/files?${new URLSearchParams({ path, version: target.version })}`,
        {
          body: bytesBody(zipSync(map)),
          headers: { "content-type": "application/zip" },
          method: "POST",
        },
      );
    },
    onSuccess: () => {
      setFileErrors([]);
      queryClient.invalidateQueries({ queryKey: ["cpanel", "files", apiKey, target] });
    },
  });
  // The route answers with the ROOT listing of the version: apply it to the
  // root query only and refetch the open folder when it is not the root.
  // Partial failure is a 200 with a per-path errors list, and the per-item
  // notices clear on the next successful action.
  function showDeletion(data: FilesDeleteResponse) {
    setSelected(new Set());
    setFileErrors(data.errors.map((error) => `${error.path}: ${error.message}`));
    for (const update of deleteEntriesCacheUpdates(path)) {
      // The write/invalidation keys must match the read key exactly —
      // including the worker target — or the mounted listing keeps showing
      // the deleted file.
      const queryKey = ["cpanel", "files", apiKey, target, update.path];
      if (update.action === "set")
        queryClient.setQueryData(queryKey, { entries: data.entries });
      else queryClient.invalidateQueries({ queryKey });
    }
  }
  function toggleSelected(name: string, checked: boolean) {
    setSelected((current) => {
      const next = new Set(current);
      if (checked) next.add(name);
      else next.delete(name);
      return next;
    });
  }
  function openBatchDelete() {
    const names = deletablePaths(entries, selected);
    if (!names.length) return;
    setPendingDelete(
      names.map((name) => {
        const entry = entries.find((candidate) => candidate.name === name);
        return {
          isDir: entry?.kind === "dir",
          path: path ? `${path}/${name}` : name,
        };
      }),
    );
  }
  function pick(event: React.ChangeEvent<HTMLInputElement>) {
    const files = [...(event.currentTarget.files ?? [])];
    // Without it, the browser says nothing when the same file is chosen again.
    event.currentTarget.value = "";
    if (files.length) upload.mutate(files);
  }
  async function downloadPath(downloadPath: string) {
    setDownloadError(null);
    setDownloading(downloadPath);
    try {
      const { blob, filename } = await apiDownload(
        apiKey,
        `/api/admin/workers/${encodeURIComponent(target.name)}/files/download?${new URLSearchParams({ path: downloadPath, version: target.version })}`,
      );
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = filename;
      link.click();
      window.setTimeout(() => URL.revokeObjectURL(url), 0);
    } catch (error) {
      setDownloadError(error instanceof Error ? error : new Error(String(error)));
    } finally {
      setDownloading(null);
    }
  }
  const crumbs = path ? path.split("/") : [];
  const deleteText = pendingDelete
    ? deleteDialogText(pendingDelete, t, locale)
    : null;
  const deleteDescription = [
    deleteText?.description,
    fill(t("files.delete.version"), {
      name: target.name,
      version: target.version,
    }),
    pendingDelete?.some((item) => MANIFEST_FILES.has(item.path)) &&
      t("files.delete.manifest"),
  ]
    .filter(Boolean)
    .join(" ");
  return (
    <>
      <PageActions>
        {canDownload && (
          <Button
            disabled={downloading === ""}
            onClick={() => void downloadPath("")}
            variant="outline"
          >
            <DownloadIcon />
            {t("files.download")}
          </Button>
        )}
        {mutable && (
          <Button onClick={() => fileInput.current?.click()} variant="outline">
            <UploadIcon />
            {t("files.upload")}
          </Button>
        )}
      </PageActions>
      <Input
        className="hidden"
        multiple
        onChange={pick}
        ref={fileInput}
        type="file"
      />
      <Card className="gap-3 overflow-visible rounded-none bg-transparent py-0 ring-0">
        <CardContent className="px-0">
          {path && (
            <div className="mb-3 flex items-center gap-1 text-sm text-muted-foreground">
              <button
                className="hover:text-foreground"
                onClick={() => setPath("")}
                type="button"
              >
                {target.name}
              </button>
              {crumbs.map((crumb, index) => (
                <React.Fragment key={`${crumb}-${index}`}>
                  <span>/</span>
                  <button
                    className="font-mono hover:text-foreground"
                    onClick={() =>
                      setPath(crumbs.slice(0, index + 1).join("/"))
                    }
                    type="button"
                  >
                    {crumb}
                  </button>
                </React.Fragment>
              ))}
            </div>
          )}
          <div className="mb-3 empty:hidden" role="status">
            <EnvFileResult env={upload.data?.env} />
          </div>
          <ActionError className="mb-3" error={upload.error}>
            {upload.error?.message}
          </ActionError>
          <ActionError className="mb-3" error={downloadError}>
            {downloadError?.message}
          </ActionError>
          <ActionError
            className="mb-3 space-y-1 rounded-lg border border-destructive/30 bg-destructive/10 p-3 text-red-700 dark:text-destructive"
            error={fileErrors.length > 0 && fileErrors}
          >
            {fileErrors.map((line, index) => (
              <p key={`${line}-${index}`}>{line}</p>
            ))}
          </ActionError>
          {deletable && selected.size > 0 && (
            <div className="mb-3 flex items-center gap-2">
              <span className="text-sm font-medium">
                {plural(selected.size, "files.selected.one", "files.selected.other")}
              </span>
              <div className="bg-border h-4 w-px" />
              <Button
                onClick={openBatchDelete}
                size="sm"
                variant="destructive"
              >
                <Trash2Icon />
                {t("files.delete")}
              </Button>
              <Button
                onClick={() => setSelected(new Set())}
                size="sm"
                variant="ghost"
              >
                {t("files.clear")}
              </Button>
            </div>
          )}
          <div className="mb-3 flex items-center justify-between gap-3 empty:hidden">
            <StaleNotice
              since={dataStaleSince(queryClient, filesKey, filesQuery)}
            />
            {!filesQuery.data && (
              <LoadError messages={[filesQuery.error?.message]} />
            )}
            {filesQuery.isError && (
              <Button
                onClick={() => void filesQuery.refetch()}
                size="sm"
                variant="outline"
              >
                {t("live.retry")}
              </Button>
            )}
            {filesQuery.isLoading && (
              <p className="text-sm text-foreground" role="status">
                {t("files.loading")}
              </p>
            )}
          </div>
          <div className="overflow-hidden rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  {deletable && (
                    <TableHead className="w-10">
                      <input
                        aria-label={t("files.selectAll")}
                        className="size-4"
                        checked={
                          selectable.length > 0 &&
                          selectable.every((entry) => selected.has(entry.name))
                        }
                        onChange={(event) =>
                          setSelected(
                            event.target.checked
                              ? new Set(selectable.map((entry) => entry.name))
                              : new Set(),
                          )
                        }
                        type="checkbox"
                      />
                    </TableHead>
                  )}
                  <TableHead>{t("files.table.name")}</TableHead>
                  <TableHead className="text-right">{t("files.table.size")}</TableHead>
                  <TableHead className="w-24 text-right">{t("files.table.actions")}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {path && (
                  <TableRow
                    className="cursor-pointer"
                    onClick={() => setPath(crumbs.slice(0, -1).join("/"))}
                  >
                    {deletable && <TableCell />}
                    <TableCell colSpan={3}>
                      <FolderOpenIcon className="mr-2 inline size-4" />
                      ..
                    </TableCell>
                  </TableRow>
                )}
                {entries.map((entry) => {
                  const entryPath = path
                    ? `${path}/${entry.name}`
                    : entry.name;
                  const selectableEntry =
                    deletable && entry.name !== REVISION_FILE;
                  return (
                    <TableRow
                      className={entry.kind === "dir" ? "cursor-pointer" : ""}
                      key={entry.name}
                      onClick={
                        entry.kind === "dir"
                          ? () => setPath(entryPath)
                          : undefined
                      }
                    >
                      {deletable && (
                        <TableCell>
                          {selectableEntry && (
                            <input
                              aria-label={fill(t("files.select"), { name: entry.name })}
                              className="size-4"
                              checked={selected.has(entry.name)}
                              onClick={(event) => event.stopPropagation()}
                              onChange={(event) =>
                                toggleSelected(entry.name, event.target.checked)
                              }
                              type="checkbox"
                            />
                          )}
                        </TableCell>
                      )}
                      <TableCell>
                        <span className="flex items-center gap-2 font-mono text-sm">
                          {entry.kind === "dir" ? (
                            <FolderIcon className="size-4 text-primary" />
                          ) : (
                            <FileIcon className="size-4 text-muted-foreground" />
                          )}
                          {entry.name}
                        </span>
                      </TableCell>
                      <TableCell className="text-right text-muted-foreground">
                        {entry.kind === "dir"
                          ? "—"
                          : formatBytes(entry.size, locale)}
                      </TableCell>
                      <TableCell className="text-right">
                        <div className="flex justify-end">
                          {canDownload && (
                            <ActionButton
                              label={fill(t("files.downloadOne"), { name: entry.name })}
                              disabled={downloading === entryPath}
                              onClick={(event) => {
                                event.stopPropagation();
                                void downloadPath(entryPath);
                              }}
                            >
                              <DownloadIcon />
                            </ActionButton>
                          )}
                          {selectableEntry && (
                            <ActionButton
                              label={fill(t("files.deleteOne"), { name: entry.name })}
                              variant="destructive"
                              onClick={(event) => {
                                event.stopPropagation();
                                setPendingDelete([
                                  {
                                    isDir: entry.kind === "dir",
                                    path: entryPath,
                                  },
                                ]);
                              }}
                            >
                              <Trash2Icon />
                            </ActionButton>
                          )}
                        </div>
                      </TableCell>
                    </TableRow>
                  );
                })}
                {filesQuery.data && entries.length === 0 && (
                  <TableRow>
                    {deletable && <TableCell />}
                    <TableCell
                      className="h-32 text-center text-muted-foreground"
                      colSpan={3}
                    >
                      {t("files.empty")}
                    </TableCell>
                  </TableRow>
                )}
              </TableBody>
            </Table>
          </div>
        </CardContent>
      </Card>
      {pendingDelete && (
        <ConfirmDialog
          action={() =>
            apiJson<FilesDeleteResponse>(
              apiKey,
              `/api/admin/workers/${encodeURIComponent(target.name)}/files/delete?${new URLSearchParams({ version: target.version })}`,
              {
                body: JSON.stringify({
                  paths: pendingDelete.map((item) => item.path),
                }),
                headers: { "content-type": "application/json" },
                method: "POST",
              },
            )
          }
          cancelLabel={t("files.cancel")}
          confirmLabel={t("files.delete")}
          description={deleteDescription}
          onClose={() => setPendingDelete(null)}
          onDone={showDeletion}
          title={deleteText?.title ?? ""}
        />
      )}
    </>
  );
}

function AccountMenu({
  apiKey,
  logout,
  onNewSession,
  onPasswordNoticeSeen,
  onRequireLogin,
  passwordChanged,
  principal,
}: {
  apiKey: string;
  logout(): void;
  onNewSession(token: string): void;
  onPasswordNoticeSeen(): void;
  onRequireLogin(): void;
  passwordChanged: boolean;
  principal: RuntimeData["principal"];
}) {
  const { t } = useI18n();
  const name = principal.name ?? "—";
  const initials = name.slice(0, 2).toLocaleUpperCase();
  const namespaces = principal.namespaces?.join(", ") || "*";
  const [passwordOpen, setPasswordOpen] = React.useState(false);
  // Only `ses-` session credentials may change a password: root keys,
  // egk_ and OIDC tokens are not user sessions and never see the item.
  const canChangePassword = isSessionToken(apiKey);
  return (
    <>
      {passwordChanged && (
        <p role="status" className="self-center text-sm text-emerald-700 dark:text-emerald-400">
          {t("account.changePassword.success")}
        </p>
      )}
      <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <button
            aria-label={t("account.label")}
            className="grid size-7 shrink-0 place-items-center rounded-full bg-primary text-xs font-semibold text-primary-foreground outline-none transition-opacity hover:opacity-90 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2"
            title={name}
            type="button"
          />
        }
      >
        {initials}
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-56" side="bottom">
        <DropdownMenuGroup>
          <DropdownMenuLabel className="font-normal">
            <div className="flex items-center gap-3 py-1">
              <span className="grid size-9 shrink-0 place-items-center rounded-full bg-primary text-xs font-semibold text-primary-foreground">
                {initials}
              </span>
              <div className="min-w-0">
                <strong className="block truncate text-sm">{name}</strong>
                <span className="block truncate text-xs text-muted-foreground">
                  {t("account.role")}: {principal.role ?? "—"}
                </span>
                <span className="block truncate text-xs text-muted-foreground">
                  {t("account.namespaces")}: {namespaces}
                </span>
              </div>
            </div>
          </DropdownMenuLabel>
        </DropdownMenuGroup>
        <DropdownMenuSeparator />
        {canChangePassword && (
          <>
            <DropdownMenuItem
              onClick={() => {
                onPasswordNoticeSeen();
                setPasswordOpen(true);
              }}
            >
              <KeyRoundIcon />
              {t("account.changePassword")}
            </DropdownMenuItem>
            <DropdownMenuSeparator />
          </>
        )}
        <DropdownMenuItem onClick={logout} variant="destructive">
          <LogOutIcon />
          {t("account.logout")}
        </DropdownMenuItem>
      </DropdownMenuContent>
      <ChangePasswordDialog
        apiKey={apiKey}
        onNewSession={onNewSession}
        onOpenChange={setPasswordOpen}
        onRequireLogin={onRequireLogin}
        open={passwordOpen}
      />
      </DropdownMenu>
    </>
  );
}

// The Settings screen of one app (EDG-221): the routing policy of its
// versions. The list used to open the same panel on expansion; the page of
// the app now has it as its third tab, and the panel itself keeps drawing
// only what each feature flag allows.
function AppSettings({
  apiKey,
  app,
  data,
}: {
  apiKey: string;
  app: string;
  data: RuntimeData;
}) {
  const versions = data.workers
    .filter((worker) => worker.name === app)
    .sort((left, right) => compareSemver(right.version, left.version));
  if (versions.length === 0) return null;
  return (
    <RoutingPolicyPanel
      apiKey={apiKey}
      principal={data.principal}
      tenantRoutingEnabled={data.tenantRoutingEnabled === true}
      versions={versions}
      weightedRoutingEnabled={data.weightedRoutingEnabled === true}
    />
  );
}

function Shell({
  apiKey,
  data,
  logout,
  onNewSession,
  onPasswordNoticeSeen,
  onRequireLogin,
  passwordChanged,
  staleSince,
}: {
  apiKey: string;
  data: RuntimeData;
  logout(): void;
  onNewSession(token: string): void;
  onPasswordNoticeSeen(): void;
  onRequireLogin(): void;
  /** The person has just changed their own password. */
  passwordChanged: boolean;
  /** When `data` was read, set only while it is not up to date. */
  staleSince?: number;
}) {
  const { t } = useI18n();
  const queryClient = useQueryClient();
  const [pageActionsElement, setPageActionsElement] =
    React.useState<HTMLDivElement | null>(null);
  const [openedEvent, setOpenedEvent] = React.useState<OperationalEvent>();
  const [address, setRoute] = React.useState(() =>
    readRoute(location.pathname, cpanelBase, location.search),
  );
  const routingPolicyEnabled =
    data.tenantRoutingEnabled === true ||
    data.weightedRoutingEnabled === true;
  // The Settings of an app exist only while a routing feature is on: an
  // address kept from before opens the page of the app.
  const route: RouteState =
    address.view === "settings" && address.app && !routingPolicyEnabled
      ? { ...address, view: "deployments" }
      : address;
  const active =
    NAVIGATION.find((entry) => entry.id === route.view) ??
    NAVIGATION.find(
      (entry) => entry.id === (route.target ? "workers" : "observability"),
    ) ??
    NAVIGATION[0];
  const visibleNavigation = NAVIGATION.filter(
    (entry) =>
      (entry.id !== "keys" || canManageKeys(data.principal)) &&
      (entry.id !== "workers" || can(data.principal, "workers:read")) &&
      (entry.id !== "observability" || can(data.principal, "observability:read")) &&
      (entry.id !== "metrics" || can(data.principal, "observability:read")) &&
      (!["users", "sessions"].includes(entry.id) || isUserManager(data.principal)) &&
      (entry.id !== "settings" || data.principal.isRoot),
  );
  // The menu in three groups (EDG-221): the work of the installation first,
  // without a label of its own; then who gets in; then the machine itself.
  const navigationGroups = [
    {
      entries: visibleNavigation.filter((entry) =>
        ["overview", "workers", "metrics", "observability"].includes(entry.id),
      ),
      label: undefined as string | undefined,
    },
    {
      entries: visibleNavigation.filter((entry) =>
        ["keys", "users", "sessions"].includes(entry.id),
      ),
      label: t("nav.access"),
    },
    {
      entries: visibleNavigation.filter((entry) => entry.id === "settings"),
      label: t("nav.system"),
    },
  ].filter((group) => group.entries.length > 0);
  React.useEffect(() => {
    const pop = () => {
      setOpenedEvent(undefined);
      setRoute(readRoute(location.pathname, cpanelBase, location.search));
    };
    addEventListener("popstate", pop);
    return () => removeEventListener("popstate", pop);
  }, []);
  function navigate(next: RouteState, event?: OperationalEvent) {
    setOpenedEvent(event);
    history.pushState(null, "", routePath(next, cpanelBase));
    setRoute(next);
  }
  const [rescanError, setRescanError] = React.useState<Error | null>(null);
  React.useEffect(() => setRescanError(null), [route.view]);
  const refresh = async () => {
    setRescanError(null);
    await apiJson(apiKey, "/api/admin/workers/rescan", {
      body: JSON.stringify({ dryRun: false }),
      headers: { "content-type": "application/json" },
      method: "POST",
    }).catch((reason: Error) => {
      // Without the permission, Refresh only reads the data again.
      if (!isCredentialRefused(reason)) setRescanError(reason);
    });
    await queryClient.invalidateQueries({ queryKey: ["cpanel"] });
  };
  const canObserve = can(data.principal, "observability:read");
  const canReadFiles = can(data.principal, "files:read");
  const canReadSecrets = can(data.principal, "secrets:read");
  // The routing policy section only exists while at least one runtime
  // routing feature is on: with both flags off the Settings tab is not
  // drawn, the panel is not mounted at all (no policy API call) and no
  // disabled-policy message is shown.
  const hasTabs = route.target
    ? canReadFiles || canObserve || canReadSecrets
    : canObserve && ["observability", "logs"].includes(route.view);
  // The screens of one app carry the shared frame (EDG-221): the breadcrumb
  // in the header and the Metrics/Deployments/Settings tabs in place of the
  // title.
  const appScreen =
    route.app !== undefined &&
    ["metrics", "deployments", "settings"].includes(route.view);
  // The permission that the open screen needs and the credential lacks. The
  // screen is then not mounted, so it asks the API for nothing.
  const missingPermission =
    ["files", "env"].includes(route.view) && !canReadFiles
      ? "files:read"
      : route.view === "secrets" && !canReadSecrets
        ? "secrets:read"
      : ["observability", "logs"].includes(route.view) && !canObserve
        ? "observability:read"
        : route.view === "metrics" && !canObserve
          ? "observability:read"
          : (["overview", "workers", "deployments"].includes(route.view) ||
              (route.view === "settings" && route.app !== undefined)) &&
              !can(data.principal, "workers:read")
          ? "workers:read"
          : undefined;
  const targetWorker = route.target
    ? data.workers.find(
        (worker) =>
          worker.name === route.target?.name &&
          worker.version === route.target?.version,
      )
    : undefined;
  const title = route.view === "missing"
    ? t("route.notFound")
    : route.app
      ? route.app
      : route.target
        ? route.target.name
        : t(active.titleKey);
  const description = route.view === "missing"
    ? ""
    : route.app
      ? ""
      : route.target
      ? fill(t("shell.targetDescription"), {
          version: route.target.version,
          view:
            route.view === "files"
              ? t("files.tab")
              : route.view === "env"
                ? t("env.tab")
                : route.view === "secrets"
                  ? t("secrets.tab")
                  : route.view === "logs"
                    ? t("logs.tab")
                    : t("observability.tab"),
        })
      : active.descriptionKey
        ? t(active.descriptionKey)
        : "";
  return (
    <SidebarProvider className="h-screen min-h-0">
      <Sidebar>
        <SidebarHeader>
          <div className="flex items-center gap-2 px-2 py-2">
            <CpuIcon className="size-5" />
            <span>
              <strong className="block text-sm">EdgeR</strong>
              <small className="text-xs text-muted-foreground">cPanel</small>
            </span>
          </div>
        </SidebarHeader>
        <SidebarContent>
          {navigationGroups.map((group) => (
            <SidebarGroup key={group.label ?? "main"}>
              {group.label && (
                <SidebarGroupLabel>{group.label}</SidebarGroupLabel>
              )}
              <SidebarMenu>
                {group.entries.map((entry) => (
                <SidebarMenuItem key={entry.id}>
                  <SidebarMenuButton
                    isActive={
                      route.target || route.app
                        ? entry.id === "workers"
                        : route.view === entry.id ||
                          (route.view === "logs" &&
                            entry.id === "observability")
                    }
                    onClick={() => navigate({ path: "", view: entry.id })}
                  >
                    <entry.icon />
                    <span>{t(entry.titleKey)}</span>
                  </SidebarMenuButton>
                </SidebarMenuItem>
                ))}
              </SidebarMenu>
            </SidebarGroup>
          ))}
        </SidebarContent>
      </Sidebar>
      <SidebarInset className="min-w-0">
        <header className="flex min-h-16 items-center gap-3 border-b px-4">
          {/* In the page of an app, the breadcrumb is the way back. */}
          {route.target && (
            <ActionButton
              label={t("shell.backToWorkers")}
              onClick={() => navigate({ path: "", view: "workers" })}
            >
              <ArrowLeftIcon />
            </ActionButton>
          )}
          <div className="min-w-0">
            {/* The breadcrumb of an app screen replaces the title (EDG-221);
                the app is not repeated as a title below it. */}
            {route.app ? (
              <AppBreadcrumb
                appName={route.app}
                href={routePath({ path: "", view: "workers" }, cpanelBase)}
                onOpenWorkers={() => navigate({ path: "", view: "workers" })}
              />
            ) : (
              <div className="flex min-w-0 items-center gap-1">
                <h1 className="truncate font-heading text-lg font-medium">
                  {title}
                </h1>
                {(route.view === "keys" || route.view === "users") && (
                  <PageTitleHelp
                    content={
                      route.view === "keys" ? t("keys.lead") : t("users.lead")
                    }
                    label={t("keys.help")}
                  />
                )}
              </div>
            )}
            {description && (
              <p className="truncate text-sm text-muted-foreground">
                {description}
              </p>
            )}
          </div>
          <div
            className="ml-auto flex items-center gap-1"
            data-slot="header-preferences"
          >
            <LanguageMenu />
            <ThemeMenu />
            <AccountMenu
              apiKey={apiKey}
              logout={logout}
              onNewSession={onNewSession}
              onPasswordNoticeSeen={onPasswordNoticeSeen}
              onRequireLogin={onRequireLogin}
              passwordChanged={passwordChanged}
              principal={data.principal}
            />
          </div>
        </header>
        <div className="min-h-0 flex-1 overflow-y-auto p-4">
          <PageActionsContext.Provider value={pageActionsElement}>
            <div
              className={
                (["workers", "users", "keys", "sessions", "settings"].includes(
                  route.view,
                ) ||
                  (!hasTabs && !appScreen && !can(data.principal, "workers:install"))) &&
                !appScreen
                  ? "hidden"
                  : "mb-4 flex min-h-8 flex-wrap items-center gap-3"
              }
            >
              {appScreen && !route.target && (
                <AppTabs
                  onOpen={(view) =>
                    navigate({ app: route.app, path: "", view })
                  }
                  principal={data.principal}
                  routingEnabled={routingPolicyEnabled}
                  view={
                    route.view === "settings"
                      ? "settings"
                      : route.view === "deployments"
                        ? "deployments"
                        : "metrics"
                  }
                />
              )}
              {route.target && hasTabs && (
                <Tabs
                  className="max-w-full overflow-x-auto"
                  value={route.view}
                  onValueChange={(value) =>
                    navigate({
                      path: value === "files" ? route.path : "",
                      target: route.target,
                      view: value as View,
                    })
                  }
                >
                  <TabsList>
                    {canReadFiles && (
                      <TabsTrigger value="files">{t("files.tab")}</TabsTrigger>
                    )}
                    {canObserve && (
                      <>
                        <TabsTrigger value="observability">
                          {t("observability.tab")}
                        </TabsTrigger>
                        <TabsTrigger value="logs">{t("logs.tab")}</TabsTrigger>
                      </>
                    )}
                    {canReadFiles && (
                      <TabsTrigger value="env">{t("env.tab")}</TabsTrigger>
                    )}
                    {canReadSecrets && (
                      <TabsTrigger value="secrets">
                        {t("secrets.tab")}
                      </TabsTrigger>
                    )}
                  </TabsList>
                </Tabs>
              )}
              {!route.target && hasTabs && (
                  <Tabs
                    value={route.view}
                    onValueChange={(value) =>
                      navigate({ path: "", view: value as View })
                    }
                  >
                    <TabsList>
                      <TabsTrigger value="observability">{t("observability.overviewTab")}</TabsTrigger>
                      <TabsTrigger value="logs">{t("logs.tab")}</TabsTrigger>
                    </TabsList>
                  </Tabs>
                )}
              <div
                className="ml-auto flex flex-wrap items-center justify-end gap-2"
                data-slot="page-actions"
              >
                {/* Without a screen there is nothing to read again. */}
                {can(data.principal, "workers:install") &&
                  !missingPermission &&
                  route.view !== "missing" && (
                  <Button onClick={() => void refresh()} variant="outline">
                    <RefreshCwIcon />
                    {t("overview.refresh")}
                  </Button>
                )}
                {route.app && (
                  <AppHeaderActions
                    apiKey={apiKey}
                    app={route.app}
                    data={data}
                    onDeployed={async () => {
                      clearVersionActionNotices();
                      await refresh();
                    }}
                  />
                )}
                <div className="contents" ref={setPageActionsElement} />
              </div>
            </div>
            <ActionError error={rescanError}>
              {fill(t("refresh.rescanError"), {
                reason: rescanError?.message ?? "",
              })}
            </ActionError>
            {route.view === "missing" && (
              <div className="grid gap-3">
                <div>
                  <Button
                    onClick={() => navigate({ path: "", view: "overview" })}
                    variant="outline"
                  >
                    {t("route.notFound.overview")}
                  </Button>
                </div>
              </div>
            )}
            {route.view === "overview" && !missingPermission && (
              <Overview
                apiKey={apiKey}
                data={data}
                onLogs={(event) => navigate({ path: "", view: "logs" }, event)}
                onWorker={(name, version) =>
                  navigate({
                    path: "",
                    target: { name, version },
                    view: "observability",
                  })
                }
                onWorkers={() => navigate({ path: "", view: "workers" })}
                staleSince={staleSince}
              />
            )}
            {route.view === "workers" && !missingPermission && (
              <AppList
                apiKey={apiKey}
                data={data}
                onOpenApp={(name) =>
                  navigate({ app: name, path: "", view: "deployments" })
                }
                onRefresh={refresh}
                staleSince={staleSince}
              />
            )}
            {route.view === "deployments" &&
              !missingPermission &&
              route.app && (
                <AppDeployments
                  apiKey={apiKey}
                  app={route.app}
                  data={data}
                  key={route.app}
                  onOpenTarget={(worker, view) =>
                    navigate({
                      path: "",
                      target: {
                        name: worker.name,
                        version: worker.version,
                      },
                      view,
                    })
                  }
                  staleSince={staleSince}
                />
              )}
            {route.view === "metrics" && !missingPermission && (
              <AccessMetrics
                apiKey={apiKey}
                app={route.app}
                basePath={cpanelBase}
                // Drilling into one app keeps the period the screen shows.
                onOpenApp={(name) =>
                  navigate({
                    app: name,
                    path: "",
                    range: route.range,
                    view: "metrics",
                  })
                }
                onRange={(range) =>
                  navigate({ app: route.app, path: "", range, view: "metrics" })
                }
                range={route.range ?? "24h"}
              />
            )}
            {route.view === "keys" && (
              <ApiKeys
                apiKey={apiKey}
                onRefresh={refresh}
                principal={data.principal}
              />
            )}
            {route.view === "users" && (
              <ConsoleUsers
                apiKey={apiKey}
                onRefresh={refresh}
                principal={data.principal}
              />
            )}
            {route.view === "sessions" && (
              <ConsoleSessions apiKey={apiKey} principal={data.principal} />
            )}
            {route.view === "settings" &&
              !missingPermission &&
              (route.app ? (
                <AppSettings
                  apiKey={apiKey}
                  app={route.app}
                  data={data}
                  key={route.app}
                />
              ) : (
                <ConsoleSettings
                  apiKey={apiKey}
                  principal={data.principal}
                />
              ))}
            {missingPermission && (
              <MissingPermission permission={missingPermission} />
            )}
            {route.view === "observability" && !missingPermission && (
              <Observability
                apiKey={apiKey}
                data={data}
                staleSince={staleSince}
                target={route.target}
              />
            )}
            {route.view === "logs" &&
              !missingPermission &&
              (data.savedOutputEnabled && route.target ? (
                <Tabs
                  defaultValue="recent"
                  key={`${route.target.name}@${route.target.version}`}
                >
                  <TabsList>
                    <TabsTrigger value="recent">
                      {t("saved.tabRecent")}
                    </TabsTrigger>
                    <TabsTrigger value="saved">{t("saved.tab")}</TabsTrigger>
                  </TabsList>
                  <TabsContent value="recent">
                    <Logs
                      apiKey={apiKey}
                      openedEvent={openedEvent}
                      target={route.target}
                    />
                  </TabsContent>
                  <TabsContent value="saved">
                    <SavedOutput apiKey={apiKey} target={route.target} />
                  </TabsContent>
                </Tabs>
              ) : (
                <Logs
                  apiKey={apiKey}
                  openedEvent={openedEvent}
                  target={route.target}
                />
              ))}
            {route.view === "env" && !missingPermission && route.target && (
              <WorkerEnv
                apiKey={apiKey}
                canRecycle={can(data.principal, "workers:toggle")}
                key={`${route.target.name}@${route.target.version}`}
                mutable={
                  can(data.principal, "files:write") &&
                  targetWorker?.origin === "user"
                }
                target={route.target}
              />
            )}
            {route.view === "secrets" && !missingPermission && route.target && (
              <WorkerSecrets
                apiKey={apiKey}
                app={route.target.name}
                canRecycle={can(data.principal, "workers:toggle")}
                key={route.target.name}
                mutable={canChangeApp(
                  data.principal,
                  "secrets:write",
                  route.target.name,
                )}
              />
            )}
            {route.view === "files" && !missingPermission && route.target &&
              // Without the list nothing says whether the app exists: the server does.
              (targetWorker || !can(data.principal, "workers:read")) && (
              <Files
                apiKey={apiKey}
                // Its errors and choices are of one version.
                key={`${route.target.name}@${route.target.version}`}
                deletable={
                  can(data.principal, "files:delete") &&
                  targetWorker?.origin === "user"
                }
                mutable={
                  can(data.principal, "files:write") &&
                  targetWorker?.origin === "user"
                }
                path={route.path}
                principal={data.principal}
                setPath={(path) => navigate({ ...route, path })}
                target={route.target}
              />
            )}
          </PageActionsContext.Provider>
        </div>
      </SidebarInset>
    </SidebarProvider>
  );
}

function CpanelApp() {
  const [apiKey, setApiKey] = React.useState(
    () => sessionStorage.getItem(SESSION_KEY) ?? "",
  );
  const queryClient = useQueryClient();
  // The latest credential at call time: a completion captured by an older
  // render (a password change that finished after logout) may still hold a
  // stale handler, but this ref reads the current state.
  const credentialRef = React.useRef(apiKey);
  credentialRef.current = apiKey;
  // Identity first: the session read stays answerable while the password is
  // temporary, so the app can show the change screen without touching any
  // data route (those answer 403 PASSWORD_CHANGE_REQUIRED for a pending
  // session, which used to kill the restored session outright).
  const identity$ = useQuery({
    queryKey: ["cpanel", "identity", apiKey],
    queryFn: ({ signal }) => adminSession(apiKey, signal),
    enabled: Boolean(apiKey),
    // Until the first answer; the runtime load reads it again from then on.
    refetchInterval: ({ state }) => (state.data === undefined ? 5000 : false),
  });
  const runtimeKey = ["cpanel", "runtime", apiKey];
  const runtime$ = useQuery({
    queryKey: runtimeKey,
    queryFn: ({ signal }) => {
      const last = queryClient.getQueryState<RuntimeData>(runtimeKey);
      return loadAll(
        apiKey,
        undefined,
        signal,
        last?.data && { data: last.data, updatedAt: last.dataUpdatedAt },
      );
    },
    enabled:
      identity$.data !== undefined &&
      identity$.data.mustChangePassword === false,
    refetchInterval: 5000,
    refetchOnWindowFocus: true,
  });
  // The console has what it needs to open, or the password screen does.
  const ready =
    identity$.data !== undefined &&
    (identity$.data.mustChangePassword || runtime$.data !== undefined);
  // Why the first load failed. React Query drops the error at the start of the
  // next attempt; this one stays until there is data.
  const [firstError, setFirstError] = React.useState<Error | null>(null);
  const [refused, setRefused] = React.useState(false);
  const [passwordChanged, setPasswordChanged] = React.useState(false);
  const checkedAgain = React.useRef<Error | null>(null);
  React.useEffect(() => {
    if (!apiKey) return;
    const errors = [identity$.error, runtime$.error].filter(
      (error) => error !== null,
    );
    // Only a refused credential ends the session. A server that fails or does
    // not answer says nothing about it.
    if (
      errors.some(
        (error) => isCredentialRefused(error) && !isPasswordChangeRequired(error),
      )
    ) {
      sessionStorage.removeItem(SESSION_KEY);
      setFirstError(null);
      setRefused(true);
      setApiKey("");
      return;
    }
    const pending = errors.find(isPasswordChangeRequired);
    if (pending && checkedAgain.current !== pending) {
      // The credential is still valid: the operator marked the password as
      // temporary. Read the identity again, once for each such answer, so the
      // change screen comes back.
      checkedAgain.current = pending;
      void queryClient.invalidateQueries({
        queryKey: ["cpanel", "identity", apiKey],
      });
    }
    if (ready) setFirstError(null);
    else {
      const failure = errors.find((error) => error !== pending);
      if (failure) setFirstError(failure);
    }
  }, [apiKey, identity$.error, queryClient, ready, runtime$.error]);
  async function retryFirstLoad() {
    // An attempt that waits for its answer would swallow this one.
    await queryClient.cancelQueries({ queryKey: ["cpanel"] });
    await (identity$.data === undefined ? identity$ : runtime$).refetch();
  }
  function logout() {
    // `ses-` sessions are revoked best-effort; every credential kind is
    // cleared locally before network I/O (see clearSession). The UI also
    // returns to login immediately if the revocation request stalls.
    void clearSession(apiKey);
    endSession();
  }
  function applyCredential(token: string) {
    // A credential switch must never render the previous one's cached data:
    // drop every ["cpanel", …] query before the new credential's queries
    // start — including component keys that still lack the token.
    queryClient.removeQueries({ queryKey: ["cpanel"] });
    setFirstError(null);
    setRefused(false);
    setPasswordChanged(false);
    sessionStorage.setItem(SESSION_KEY, token);
    setApiKey(token);
  }
  function endSession() {
    queryClient.removeQueries({ queryKey: ["cpanel"] });
    setFirstError(null);
    setRefused(false);
    setPasswordChanged(false);
    sessionStorage.removeItem(SESSION_KEY);
    setApiKey("");
  }
  function requireLogin(fromCredential: string) {
    // As in onNewSession: a late answer must not end the session of another.
    if (credentialRef.current === fromCredential) endSession();
  }
  function onNewSession(newToken: string, fromCredential: string) {
    // A completion belonging to a session that ended or changed must never
    // restore the credential: compare the credential that started the
    // request with the one held now (read at call time, so a stale handler
    // captured by an older render is still rejected after logout).
    if (credentialRef.current !== fromCredential) return;
    applyCredential(newToken);
    // Only a password change brings a new session. The notice lives here
    // because the shell is mounted again with the new credential.
    setPasswordChanged(true);
  }
  if (!apiKey)
    return (
      <AdminLogin
        refused={refused}
        onAuthenticated={(token) => applyCredential(token)}
      />
    );
  if (!ready && firstError)
    return (
      <FirstLoadError
        message={firstError.message}
        onLogout={logout}
        onRetry={retryFirstLoad}
      />
    );
  if (identity$.data?.mustChangePassword)
    return (
      <PasswordChangeScreen
        apiKey={apiKey}
        onLogout={logout}
        onNewSession={onNewSession}
        onRequireLogin={() => requireLogin(apiKey)}
      />
    );
  if (!identity$.data || !runtime$.data)
    return (
      <div
        className="grid min-h-screen place-items-center text-muted-foreground"
        role="status"
      >
        Restoring session…
      </div>
    );
  return (
    <Shell
      apiKey={apiKey}
      data={runtime$.data}
      logout={logout}
      onNewSession={(token) => onNewSession(token, apiKey)}
      onPasswordNoticeSeen={() => setPasswordChanged(false)}
      passwordChanged={passwordChanged}
      onRequireLogin={() => requireLogin(apiKey)}
      staleSince={dataStaleSince(
        queryClient,
        runtimeKey,
        runtime$,
      )}
    />
  );
}

const rootRoute = createRootRoute({ component: CpanelApp });
// The router mounts on the same derived prefix: hardcoding the fallback
// made it rewrite URLs out of the proxy prefix on navigation.
const router = createRouter({ routeTree: rootRoute, basepath: cpanelBase });
declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}
const queryClient = new QueryClient({
  defaultOptions: {
    // Without a network an action fails at once. It never waits to run later,
    // when the person no longer expects it.
    mutations: { networkMode: "always" },
    queries: { retry: retryRead, staleTime: 10_000 },
  },
});
const root = document.getElementById("root");
if (!root) throw new Error("root element not found");
createRoot(root).render(
  <React.StrictMode>
    <QueryClientProvider client={queryClient}>
      <ThemeProvider>
        <I18nProvider>
          <TooltipProvider delay={200}>
            <RouterProvider router={router} />
          </TooltipProvider>
        </I18nProvider>
      </ThemeProvider>
    </QueryClientProvider>
  </React.StrictMode>,
);
