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
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@edger/ui/components/ui/dialog";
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
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@edger/ui/components/ui/tooltip";
import {
  ActivityIcon,
  ArrowLeftIcon,
  BoxIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CircleAlertIcon,
  CopyIcon,
  CpuIcon,
  DownloadIcon,
  ExternalLinkIcon,
  FileArchiveIcon,
  FileIcon,
  FolderIcon,
  FolderOpenIcon,
  GaugeIcon,
  HeartPulseIcon,
  KeyRoundIcon,
  Layers3Icon,
  LayoutDashboardIcon,
  LogOutIcon,
  MoreVerticalIcon,
  PanelsTopLeftIcon,
  PowerOffIcon,
  RefreshCwIcon,
  RocketIcon,
  RotateCcwIcon,
  RouteIcon,
  ScrollTextIcon,
  SearchIcon,
  ShieldCheckIcon,
  SettingsIcon,
  Trash2Icon,
  UploadCloudIcon,
  UploadIcon,
  WebhookIcon,
} from "@edger/ui/icons/lucide";
import StarIcon from "~icons/lucide/star";
import { ThemeProvider } from "@edger/ui/lib/theme";

import "./app.css";
import { AccessMetrics } from "./components/access-metrics";
import {
  DeployResult,
  EnvFileResult,
  type ImportedEnv,
  type InstalledWorker,
  RetiredVersions,
} from "./components/deploy-result";
import { ReasonedButton } from "./components/reasoned-button";
import { SavedOutput } from "./components/saved-output";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  useDataTable,
  type DataTableColumnDef,
} from "./components/data-table";
import { PaginationControls } from "./components/pagination-controls";
import { ConsoleSessions } from "./components/console-sessions";
import { ConsoleSettings } from "./components/console-settings";
import { ApiKeys } from "./components/api-keys";
import { PageTitleHelp } from "./components/page-title-help";
import { PasswordChangeScreen } from "./components/password-change";
import { Overview } from "./components/overview";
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
import {
  adminSession,
  apiDownload,
  apiJson,
  can,
  canChangeApp,
  canManageKeys,
  clearSession,
  compareSemver,
  isCredentialRefused,
  isPasswordChangeRequired,
  isSessionToken,
  isUserManager,
  kindLabel,
  loadAll,
  missingReason,
  retryRead,
  SESSION_KEY,
  type OperationalEvent,
  type Principal,
  type RuntimeData,
  type RuntimeWorker,
  type Worker,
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
import { MetricCard } from "./components/metric-card";
import {
  cpanelBasePath,
  readRoute,
  routePath,
  type RouteState,
  type Target,
  type View,
} from "./lib/route";
import { servingVersion, versionActions } from "./lib/versions";

// The mount comes from the runtime-injected <base href>; every SPA URL is
// built under this prefix so navigation stays inside the proxy prefix.
const cpanelBase = cpanelBasePath(workerBasePath);

function workerKindIcon(kind: unknown) {
  switch (kindLabel(kind).toLowerCase()) {
    case "fetch":
    case "fetchhandler":
      return WebhookIcon;
    case "fullstack":
      return Layers3Icon;
    case "routes":
    case "routestable":
      return RouteIcon;
    case "staticspa":
      return PanelsTopLeftIcon;
    case "wasm":
      return BoxIcon;
    default:
      return CpuIcon;
  }
}

const NAVIGATION = [
  {
    descriptionKey: "nav.overview.description" as TranslationKey,
    icon: GaugeIcon,
    id: "overview" as const,
    titleKey: "nav.overview" as TranslationKey,
  },
  {
    descriptionKey: "nav.workers.description" as TranslationKey,
    icon: CpuIcon,
    id: "workers" as const,
    titleKey: "nav.workers" as TranslationKey,
  },
  {
    descriptionKey: "nav.observability.description" as TranslationKey,
    icon: ActivityIcon,
    id: "observability" as const,
    titleKey: "nav.observability" as TranslationKey,
  },
  {
    descriptionKey: "nav.metrics.description" as TranslationKey,
    icon: LayoutDashboardIcon,
    id: "metrics" as const,
    titleKey: "nav.metrics" as TranslationKey,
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

function ActionButton({
  label,
  children,
  reason,
  ...props
}: React.ComponentProps<typeof Button> & {
  label: string;
  /** Why the action is not available. With it, the button is off. */
  reason?: string;
}) {
  if (reason)
    return (
      <ReasonedButton
        aria-label={label}
        reason={reason}
        size="icon-sm"
        variant="ghost"
      >
        {children}
      </ReasonedButton>
    );
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            aria-label={label}
            size="icon-sm"
            variant="ghost"
            {...props}
          />
        }
      >
        {children}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

const PageActionsContext = React.createContext<HTMLElement | null>(null);

function PageActions({ children }: { children: React.ReactNode }) {
  const target = React.useContext(PageActionsContext);
  return target ? createPortal(children, target) : null;
}

// Explains the group attention badge (disabled versions + registered
// errors). The badge span itself is the tooltip trigger (rendered outside
// the header button via the render prop): tabIndex makes it keyboard-
// focusable, so no interactive element nests inside the button. The
// breakdown text is linked with aria-describedby (PageTitleHelp pattern).
function WorkersBadgeTooltip({
  description,
  children,
}: {
  description: string;
  children: React.ReactElement;
}) {
  const descriptionId = React.useId();
  return (
    <Tooltip>
      <TooltipTrigger
        aria-describedby={descriptionId}
        render={children}
        tabIndex={0}
      />
      <TooltipContent
        className="whitespace-normal"
        id={descriptionId}
        role="tooltip"
        side="bottom"
      >
        {description}
      </TooltipContent>
    </Tooltip>
  );
}

type PromotedWorker = {
  name: string;
  retired?: string[];
  retireError?: string;
  version: string;
};

function Workers({
  apiKey,
  data,
  onMetrics,
  onOpen,
  onRefresh,
  staleSince,
}: {
  apiKey: string;
  data: RuntimeData;
  /** Opens the access statistics of one app (the name is the entry). */
  onMetrics(name: string): void;
  onOpen(
    worker: Target,
    view: "files" | "logs" | "observability" | "secrets",
  ): void;
  onRefresh(): Promise<void>;
  staleSince?: number;
}) {
  const [query, setQuery] = React.useState("");
  const [kind, setKind] = React.useState("all");
  const [expanded, setExpanded] = React.useState<Set<string>>(() => new Set());
  const [deployOpen, setDeployOpen] = React.useState(false);
  const [page, setPage] = React.useState(0);
  const [pageSize, setPageSize] = React.useState<number>(DEFAULT_PAGE_SIZE);
  const [actionError, setActionError] = React.useState<Error | null>(null);
  const [promoted, setPromoted] = React.useState<PromotedWorker | null>(null);
  const [deleteTarget, setDeleteTarget] = React.useState<Worker | null>(null);
  const [disableTarget, setDisableTarget] = React.useState<Worker | null>(null);
  const queryClient = useQueryClient();
  const { locale, plural, t } = useI18n();
  const principal = data.principal;
  // The routing policy section only exists while at least one runtime
  // routing feature is on: with both flags off the panel is not mounted at
  // all (no policy API call) and no disabled-policy message is shown. Each
  // control inside the panel still follows its own flag.
  const routingPolicyEnabled =
    data.tenantRoutingEnabled === true ||
    data.weightedRoutingEnabled === true;
  const canDeploy = can(principal, "workers:install");
  const canBrowseFiles = can(principal, "files:read");
  const canReadSecrets = can(principal, "secrets:read");
  const canObserve = can(principal, "observability:read");
  const canPromote = can(principal, "workers:promote");
  const canDeleteVersion = can(principal, "workers:delete");
  const grouped = new Map<string, Worker[]>();
  data.workers.forEach((worker) =>
    grouped.set(worker.name, [...(grouped.get(worker.name) ?? []), worker]),
  );
  const serving = new Map<string, string>();
  grouped.forEach((versions, name) => {
    const version = servingVersion(versions);
    if (version) serving.set(name, version);
  });
  const groups = [...grouped.values()].map((versions) => ({
    name: versions[0].name,
    versions: versions.sort((a, b) => compareSemver(b.version, a.version)),
  }));
  const normalized = query.trim().toLowerCase();
  const visible = groups.filter(
    (group) =>
      (!normalized ||
        group.name.toLowerCase().includes(normalized) ||
        group.versions.some((worker) => worker.version.includes(normalized))) &&
      (kind === "all" || kindLabel(group.versions[0].kind) === kind),
  );
  const pages = Math.max(1, Math.ceil(visible.length / pageSize));
  const rows = visible.slice(page * pageSize, page * pageSize + pageSize);
  React.useEffect(() => {
    if (page >= pages) setPage(pages - 1);
  }, [page, pages]);
  const kinds = [
    ...new Set(groups.map((group) => kindLabel(group.versions[0].kind))),
  ].sort();
  function clearNotices() {
    setActionError(null);
    setPromoted(null);
  }
  async function showChange() {
    await onRefresh();
    await queryClient.invalidateQueries({ queryKey: ["cpanel"] });
  }
  const toggleMutation = useMutation({
    mutationFn: ({ enable, worker }: { enable: boolean; worker: Worker }) =>
      apiJson(
        apiKey,
        `/api/admin/workers/${encodeURIComponent(worker.name)}/${enable ? "enable" : "disable"}?version=${encodeURIComponent(worker.version)}`,
        { method: "POST" },
      ),
    onMutate: clearNotices,
    onSuccess: showChange,
    onError: setActionError,
  });
  const promoteMutation = useMutation({
    mutationFn: (worker: Worker) =>
      apiJson<PromotedWorker>(
        apiKey,
        `/api/admin/workers/${encodeURIComponent(worker.name)}/promote?version=${encodeURIComponent(worker.version)}`,
        { method: "POST" },
      ),
    onMutate: clearNotices,
    onSuccess: async (answer) => {
      setPromoted(answer);
      await showChange();
    },
    onError: setActionError,
  });
  const deleteVersions = deleteTarget
    ? grouped.get(deleteTarget.name) ?? []
    : [];
  const deleteActions =
    deleteTarget && deleteVersions.length
      ? versionActions(deleteTarget, deleteVersions)
      : undefined;
  const deleteDescription = (() => {
    if (!deleteTarget) return "";
    const text = fill(t("workers.delete.description"), {
      name: deleteTarget.name,
      version: deleteTarget.version,
    });
    if (deleteActions?.isOnlyVersion)
      return `${text} ${t("workers.delete.onlyVersion")}`;
    if (deleteActions?.isDefault)
      return deleteActions.nextDefault
        ? `${text} ${fill(t("workers.delete.isDefaultNext"), {
            name: deleteTarget.name,
            nextDefault: deleteActions.nextDefault,
          })}`
        : `${text} ${fill(t("workers.delete.isDefaultNone"), {
            name: deleteTarget.name,
          })}`;
    return text;
  })();
  return (
    <div className="grid gap-4">
      <div className="flex flex-wrap items-center gap-2">
        <InputGroup className="w-64">
          <InputGroupAddon>
            <SearchIcon />
          </InputGroupAddon>
          <InputGroupInput
            aria-label={t("workers.search")}
            placeholder={t("workers.search.placeholder")}
            value={query}
            onChange={(event) => {
              setQuery(event.currentTarget.value);
              setPage(0);
            }}
          />
        </InputGroup>
        <Select
          value={kind}
          onValueChange={(value) => {
            setKind(value ?? "all");
            setPage(0);
          }}
        >
          <SelectTrigger aria-label={t("workers.filterKind")} className="w-44">
            <SelectValue>{kind === "all" ? t("workers.allKinds") : kind}</SelectValue>
          </SelectTrigger>
          <SelectContent>
            <SelectGroup>
              <SelectItem value="all">{t("workers.allKinds")}</SelectItem>
              {kinds.map((value) => (
                <SelectItem key={value} value={value}>
                  {value}
                </SelectItem>
              ))}
            </SelectGroup>
          </SelectContent>
        </Select>
        <div className="ml-auto flex items-center gap-2">
          {canDeploy && (
            <Button onClick={() => void onRefresh()} variant="outline">
              <RefreshCwIcon />
              {t("workers.refresh")}
            </Button>
          )}
          {canDeploy && (
            <Button onClick={() => setDeployOpen(true)}>
              <UploadCloudIcon />
              {t("workers.deploy")}
            </Button>
          )}
        </div>
      </div>
      <ActionError className="rounded-lg border border-destructive/30 bg-destructive/10 p-3 text-red-700 dark:text-destructive" error={actionError}>
        {actionError?.message}
      </ActionError>
      {promoted && (
        <div className="rounded-lg border p-3 text-sm" role="status">
          <p>
            {fill(t("workers.promoted"), {
              name: promoted.name,
              version: promoted.version,
            })}
          </p>
          <RetiredVersions
            retired={promoted.retired}
            retireError={promoted.retireError}
          />
        </div>
      )}
      <StaleNotice
        since={oldest(
          staleSince,
          data.metricsFailure?.since,
          data.workerErrorsFailure?.since,
        )}
      />
      <LoadError
        messages={[
          missingReason(data.metricsFailure),
          missingReason(data.workerErrorsFailure),
        ]}
      />
      <div className="grid gap-2">
        {rows.map((group) => {
          const open = expanded.has(group.name);
          const defaultVersion = serving.get(group.name);
          const KindIcon = workerKindIcon(group.versions[0].kind);
          const disabled = group.versions.filter(
            (worker) => worker.status === "disabled",
          ).length;
          const errors = data.workerErrors[group.name]?.count ?? 0;
          const showBadge = disabled > 0 || errors > 0;
          const badgeDescription = `${plural(disabled, "workers.badge.disabled.one", "workers.badge.disabled.other")} · ${plural(errors, "workers.badge.errors.one", "workers.badge.errors.other")}`;
          const identity = (
            <>
              <span className="grid size-9 place-items-center rounded-lg bg-primary/15 text-primary">
                <KindIcon className="size-5" />
              </span>
              <span className="min-w-0 flex-1">
                <strong className="block truncate">{group.name}</strong>
                <small className="text-muted-foreground">
                  {kindLabel(group.versions[0].kind)} ·{" "}
                  {plural(group.versions.length, "workers.versions.one", "workers.versions.other")}
                </small>
              </span>
              {defaultVersion && (
                <Badge variant="secondary">
                  <span className="font-mono">{defaultVersion}</span>
                </Badge>
              )}
            </>
          );
          // The chevron expands the version table; the app itself is the
          // entry to its Metrics screen (the name is the link), so the
          // disclosure and the entry are separate focusable elements and
          // neither nests inside the other.
          const headerButton = (
            <>
              <button
                aria-expanded={open}
                aria-label={fill(t("workers.expand"), { name: group.name })}
                className="grid size-8 shrink-0 place-items-center rounded-md text-muted-foreground hover:bg-muted"
                onClick={() =>
                  setExpanded((current) => {
                    const next = new Set(current);
                    next.has(group.name)
                      ? next.delete(group.name)
                      : next.add(group.name);
                    return next;
                  })
                }
                type="button"
              >
                {open ? <ChevronDownIcon /> : <ChevronRightIcon />}
              </button>
              {canObserve ? (
                <a
                  aria-label={fill(t("metrics.appDescription"), {
                    app: group.name,
                  })}
                  className="flex min-w-0 flex-1 items-center gap-3 text-left"
                  href={`${cpanelBase}/workers/${encodeURIComponent(group.name)}/metrics`}
                  onClick={(event) => {
                    if (event.metaKey || event.ctrlKey) return;
                    event.preventDefault();
                    onMetrics(group.name);
                  }}
                >
                  {identity}
                </a>
              ) : (
                <span className="flex min-w-0 flex-1 items-center gap-3">
                  {identity}
                </span>
              )}
            </>
          );
          // The attention badge lives outside the header as a sibling (a
          // focusable element nested in the link is invalid HTML) and is the
          // tooltip trigger.
          const alertBadge = showBadge ? (
            <WorkersBadgeTooltip description={badgeDescription}>
              <Badge variant="outline">
                <CircleAlertIcon />
                {disabled + errors}
              </Badge>
            </WorkersBadgeTooltip>
          ) : null;
          return (
            <Card className="gap-0 py-0" key={group.name}>
              {/* The row is a named group: the line of the app (name, kind,
                  number of versions, default) as one thing, the same with
                  and without the entry link. */}
              <div
                aria-label={group.name}
                className="flex w-full items-center gap-3 p-3"
                role="group"
              >
                {headerButton}
                {alertBadge}
              </div>
              {open && (
                <>
                <div className="border-t">
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>{t("workers.table.version")}</TableHead>
                        <TableHead>{t("workers.table.pathname")}</TableHead>
                        <TableHead>{t("workers.table.routing")}</TableHead>
                        {canObserve && (
                          <>
                            <TableHead>{t("workers.table.health")}</TableHead>
                            <TableHead>{t("workers.table.processes")}</TableHead>
                          </>
                        )}
                        <TableHead>
                          <span className="sr-only">{t("workers.table.actions")}</span>
                        </TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {group.versions.map((worker) => {
                        const latest = worker.version === defaultVersion;
                        const runtime = data.metricsStats?.workers?.find(
                          (candidate) =>
                            candidate.name === worker.name &&
                            candidate.version === worker.version,
                        );
                        const isCore = worker.origin !== "user";
                        const actions = versionActions(worker, group.versions);
                        // A menu item only renders when both the session
                        // permission and the version rule allow it; with no
                        // visible item the "..." trigger disappears entirely.
                        const showObservability = canObserve;
                        const showSetDefault = canPromote && actions.canSetDefault;
                        const showToggle = canChangeApp(
                          principal,
                          "workers:toggle",
                          worker.name,
                        );
                        const showDelete = canDeleteVersion && actions.canDelete;
                        const showActionsMenu =
                          showObservability ||
                          canReadSecrets ||
                          showSetDefault ||
                          showToggle ||
                          showDelete;
                        const url = workerUrl(worker, data.appsUrl);
                        const noUrl =
                          worker.name === "cpanel"
                            ? t("workers.action.openUrl.console")
                            : worker.status === "disabled"
                              ? t("workers.action.openUrl.disabled")
                              : url === null
                                ? t("workers.action.openUrl.none")
                                : undefined;
                        return (
                          <TableRow key={`${worker.name}@${worker.version}`}>
                            <TableCell>
                              <Badge variant="secondary">
                                <span className="font-mono">
                                  {worker.version}
                                </span>
                              </Badge>
                            </TableCell>
                            <TableCell className="font-mono text-xs">
                              {url ?? "—"}
                            </TableCell>
                            <TableCell>
                              {worker.status === "disabled" ? (
                                <span className="text-muted-foreground">
                                  {t("workers.status.disabled")}
                                </span>
                              ) : latest ? (
                                <span className="text-emerald-700">
                                  {t("workers.status.default")}
                                </span>
                              ) : (
                                <span className="text-primary">{t("workers.status.enabled")}</span>
                              )}
                            </TableCell>
                            {canObserve && (
                              <>
                                <TableCell>
                                  {worker.status === "disabled"
                                    ? "—"
                                    : <Health health={runtime?.health} />}
                                </TableCell>
                                <TableCell>
                                  {runtime
                                    ? fill(t("workers.processes.activeIdle"), {
                                        active: formatCount(locale, runtime.activeProcesses ?? 0),
                                        idle: formatCount(locale, runtime.idleProcesses ?? 0),
                                      })
                                    : "—"}
                                </TableCell>
                              </>
                            )}
                            <TableCell>
                              <div className="flex justify-end">
                                {canBrowseFiles && (
                                  <ActionButton
                                    label={t("workers.action.browseFiles")}
                                    onClick={() => onOpen(worker, "files")}
                                  >
                                    <FolderOpenIcon />
                                  </ActionButton>
                                )}
                                <ActionButton
                                  label={t("workers.action.openUrl")}
                                  reason={noUrl}
                                  onClick={() =>
                                    url &&
                                    window.open(
                                      url,
                                      "_blank",
                                      "noopener,noreferrer",
                                    )
                                  }
                                >
                                  <ExternalLinkIcon />
                                </ActionButton>
                                {showActionsMenu && (
                                  <DropdownMenu>
                                    <DropdownMenuTrigger
                                      render={
                                        <Button
                                          aria-label={t("workers.actions.aria")}
                                          size="icon-sm"
                                          variant="ghost"
                                        />
                                      }
                                    >
                                      <MoreVerticalIcon />
                                    </DropdownMenuTrigger>
                                    <DropdownMenuContent
                                      align="end"
                                      className="min-w-44 whitespace-nowrap"
                                    >
                                      {showObservability && (
                                        <>
                                          <DropdownMenuItem
                                            onClick={() =>
                                              onOpen(worker, "observability")
                                            }
                                          >
                                            <HeartPulseIcon />
                                            {t("workers.menu.observability")}
                                          </DropdownMenuItem>
                                          <DropdownMenuItem
                                            onClick={() =>
                                              onOpen(worker, "logs")
                                            }
                                          >
                                            <ScrollTextIcon />
                                            {t("workers.menu.viewLogs")}
                                          </DropdownMenuItem>
                                          <DropdownMenuItem
                                            onClick={() =>
                                              onMetrics(worker.name)
                                            }
                                          >
                                            <LayoutDashboardIcon />
                                            {t("workers.menu.metrics")}
                                          </DropdownMenuItem>
                                        </>
                                      )}
                                      {canReadSecrets && (
                                        <DropdownMenuItem
                                          onClick={() =>
                                            onOpen(worker, "secrets")
                                          }
                                        >
                                          <KeyRoundIcon />
                                          {t("secrets.tab")}
                                        </DropdownMenuItem>
                                      )}
                                      {(showObservability || canReadSecrets) &&
                                        (showSetDefault ||
                                          showToggle ||
                                          showDelete) && (
                                          <DropdownMenuSeparator />
                                        )}
                                      {showSetDefault && (
                                        <DropdownMenuItem
                                          onClick={() =>
                                            promoteMutation.mutate(worker)
                                          }
                                        >
                                          <StarIcon />
                                          {t("workers.menu.setDefault")}
                                        </DropdownMenuItem>
                                      )}
                                      {showToggle &&
                                        (worker.status === "disabled" ? (
                                          <DropdownMenuItem
                                            onClick={() =>
                                              toggleMutation.mutate({
                                                enable: true,
                                                worker,
                                              })
                                            }
                                          >
                                            <RotateCcwIcon />
                                            {t("workers.menu.enableVersion")}
                                          </DropdownMenuItem>
                                        ) : isCore && actions.stopsAnswering ? (
                                          <DropdownMenuItem disabled>
                                            <ShieldCheckIcon />
                                            {t("workers.menu.defaultRequired")}
                                          </DropdownMenuItem>
                                        ) : (
                                          <DropdownMenuItem
                                            onClick={() =>
                                              actions.stopsAnswering
                                                ? setDisableTarget(worker)
                                                : toggleMutation.mutate({
                                                    enable: false,
                                                    worker,
                                                  })
                                            }
                                          >
                                            <PowerOffIcon />
                                            {t("workers.menu.disableVersion")}
                                          </DropdownMenuItem>
                                        ))}
                                      {(showSetDefault || showToggle) &&
                                        showDelete && (
                                          <DropdownMenuSeparator />
                                        )}
                                      {showDelete && (
                                        <DropdownMenuItem
                                          variant="destructive"
                                          onClick={() => setDeleteTarget(worker)}
                                        >
                                          <Trash2Icon />
                                          {t("workers.menu.deleteVersion")}
                                        </DropdownMenuItem>
                                      )}
                                    </DropdownMenuContent>
                                  </DropdownMenu>
                                )}
                              </div>
                            </TableCell>
                          </TableRow>
                        );
                      })}
                    </TableBody>
                  </Table>
                </div>
                {routingPolicyEnabled && (
                  <RoutingPolicyPanel
                    apiKey={apiKey}
                    principal={principal}
                    tenantRoutingEnabled={data.tenantRoutingEnabled === true}
                    versions={group.versions}
                    weightedRoutingEnabled={
                      data.weightedRoutingEnabled === true
                    }
                  />
                )}
                </>
              )}
            </Card>
          );
        })}
        {rows.length === 0 && (
          <Card>
            <CardContent className="py-12 text-center text-muted-foreground">
              {t(data.workers.length > 0 ? "workers.empty" : "workers.none")}
            </CardContent>
          </Card>
        )}
      </div>
      <div className="flex flex-wrap items-center justify-between gap-3 text-sm text-muted-foreground">
        <span>
          {fill(
            plural(
              visible.length,
              "workers.showing.one",
              "workers.showing.other",
            ),
            {
              shown: formatCount(locale, Math.min((page + 1) * pageSize, visible.length)),
              total: formatCount(locale, visible.length),
            },
          )}
        </span>
        <nav aria-label={t("workers.pagination")}>
          <PaginationControls
            canNextPage={page < pages - 1}
            canPreviousPage={page > 0}
            onFirstPage={() => setPage(0)}
            onLastPage={() => setPage(pages - 1)}
            onNextPage={() => setPage((value) => value + 1)}
            onPageSizeChange={(value) => {
              setPageSize(value);
              setPage(0);
            }}
            onPreviousPage={() => setPage((value) => value - 1)}
            pageCount={pages}
            pageIndex={page}
            pageSize={pageSize}
          />
        </nav>
      </div>
      <DeployDialog
        apiKey={apiKey}
        appsUrl={data.appsUrl}
        onDeployed={async () => {
          // The new version may be the default one now.
          clearNotices();
          await onRefresh();
        }}
        onOpen={onOpen}
        onShow={(name) => {
          setQuery(name);
          setKind("all");
          setPage(0);
          setExpanded((current) => new Set(current).add(name));
        }}
        open={deployOpen}
        onOpenChange={setDeployOpen}
        principal={principal}
      />
      {deleteTarget && (
        <ConfirmDialog
          action={() =>
            apiJson(
              apiKey,
              `/api/admin/workers/${encodeURIComponent(deleteTarget.name)}?version=${encodeURIComponent(deleteTarget.version)}`,
              { method: "DELETE" },
            )
          }
          cancelLabel={t("workers.confirm.cancel")}
          confirmLabel={t("workers.confirm.delete")}
          description={deleteDescription}
          key={`${deleteTarget.name}@${deleteTarget.version}`}
          onClose={() => setDeleteTarget(null)}
          onDone={() => {
            clearNotices();
            void showChange();
          }}
          title={t("workers.delete.title")}
        />
      )}
      {disableTarget && (
        <ConfirmDialog
          action={() =>
            apiJson(
              apiKey,
              `/api/admin/workers/${encodeURIComponent(disableTarget.name)}/disable?version=${encodeURIComponent(disableTarget.version)}`,
              { method: "POST" },
            )
          }
          cancelLabel={t("workers.confirm.cancel")}
          confirmLabel={t("workers.confirm.disable")}
          description={fill(t("workers.disable.description"), {
            name: disableTarget.name,
            version: disableTarget.version,
          })}
          key={`${disableTarget.name}@${disableTarget.version}`}
          onClose={() => setDisableTarget(null)}
          onDone={() => {
            clearNotices();
            void showChange();
          }}
          title={t("workers.disable.title")}
        />
      )}
    </div>
  );
}

function Health({ health }: { health?: RuntimeWorker["health"] }) {
  const { t } = useI18n();
  const status = health?.status ?? "unobserved";
  const color =
    status === "healthy"
      ? "bg-emerald-500"
      : status === "failing"
        ? "bg-destructive"
        : status === "degraded"
          ? "bg-amber-500"
          : "bg-muted-foreground/40";
  return (
    <span className="inline-flex items-center gap-2 text-sm capitalize">
      <span className={`size-2 rounded-full ${color}`} />
      {status === "healthy"
        ? t("workers.health.healthy")
        : status === "failing"
          ? t("workers.health.failing")
          : status === "degraded"
            ? t("workers.health.degraded")
            : t("workers.health.unobserved")}
    </span>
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

interface InspectedPackage {
  adapter: string | null;
  base: string | null;
  currentDefault: string | null;
  entrypoint: string | null;
  expandedBytes: number;
  files: number;
  hosts: string[];
  kind: string;
  name: string;
  namespace: string | null;
  version: string;
  visibility: string;
  warnings: { code: string; message: string; names?: string[] }[];
}

const INSPECT_WARNING_KEYS: Record<string, string> = {
  ENV_FILE: "deploy.inspect.env_file",
  MISSING_SECRETS: "deploy.inspect.missing_secrets",
  NAME_FROM_FILE: "deploy.inspect.name_from_file",
  REPLACES_DEFAULT: "deploy.inspect.replaces_default",
  RUNS_RELEASE: "deploy.inspect.runs_release",
  SECRET_VERSION_MISSING: "deploy.inspect.secret_version_missing",
  VERSION_LATEST: "deploy.inspect.version_latest",
};

function DeployDialog({
  apiKey,
  appsUrl,
  onDeployed,
  onOpen,
  onOpenChange,
  onShow,
  open,
  principal,
}: {
  apiKey: string;
  appsUrl?: string | null;
  onDeployed(): Promise<void>;
  onOpen(worker: Target, view: "files" | "logs"): void;
  onOpenChange(open: boolean): void;
  /** Shows the app in the list. */
  onShow(name: string): void;
  open: boolean;
  principal: Principal;
}) {
  const [installed, setInstalled] = React.useState<InstalledWorker>();
  const [stage, setStage] = React.useState<{
    error?: Error;
    file?: File;
    inspecting?: boolean;
    inspection?: InspectedPackage;
    zip?: Uint8Array;
  }>({});
  const [dragging, setDragging] = React.useState(false);
  const { locale, plural, t } = useI18n();
  const input = React.useRef<HTMLInputElement>(null);
  const generation = React.useRef(0);
  const inspectController = React.useRef<AbortController | null>(null);
  React.useEffect(
    () => () => {
      generation.current += 1;
      inspectController.current?.abort();
    },
    [],
  );
  async function stageFile(file: File) {
    const current = ++generation.current;
    inspectController.current?.abort();
    const controller = new AbortController();
    inspectController.current = controller;
    if (file.size > 64 * 1024 * 1024) {
      setStage({
        error: new Error(t("deploy.error.tooLarge")),
        file,
      });
      return;
    }
    // Nothing to deploy while the new file is read: the accepted one is gone.
    setStage({ file, inspecting: true });
    let zip: Uint8Array;
    try {
      zip = new Uint8Array(await file.arrayBuffer());
    } catch {
      if (generation.current !== current) return;
      setStage({ error: new Error(t("deploy.error.unreadable")), file });
      return;
    }
    if (generation.current !== current) return;
    setStage({ file, inspecting: true, zip });
    try {
      const inspection = await apiJson<InspectedPackage>(
        apiKey,
        "/api/admin/workers/inspect",
        {
          body: bytesBody(zip),
          headers: {
            "content-type": "application/zip",
            "x-edger-package-name": file.name,
          },
          method: "POST",
          signal: controller.signal,
        },
      );
      if (generation.current !== current) return;
      setStage({ file, inspection, zip });
    } catch (reason) {
      if (generation.current !== current || controller.signal.aborted) return;
      setStage({
        error: reason instanceof Error ? reason : new Error(String(reason)),
        file,
        zip,
      });
    }
  }
  const deploy = useMutation({
    mutationFn: () =>
      apiJson<InstalledWorker>(
        apiKey,
        "/api/admin/workers/install",
        {
          body: stage.zip ? bytesBody(stage.zip) : undefined,
          headers: {
            "content-type": "application/zip",
            "x-edger-package-name": stage.file?.name ?? "app.zip",
          },
          method: "POST",
        },
      ),
    onSuccess: (answer) => {
      // The answer does not wait for the list, which is read again behind it.
      setInstalled(answer);
      setStage({});
      void onDeployed();
    },
    onMutate: () => setStage((current) => ({ ...current, error: undefined })),
    onError: (error) => setStage((current) => ({ ...current, error })),
  });
  function close() {
    if (deploy.isPending) return;
    inspectController.current?.abort();
    generation.current += 1;
    setStage({});
    setInstalled(undefined);
    onOpenChange(false);
  }
  if (installed) {
    const leaveFor = (go: () => void) => () => {
      close();
      go();
    };
    return (
      <Dialog onOpenChange={(next) => !next && close()} open={open}>
        <DialogContent className="sm:max-w-lg" closeLabel={t("dialog.close")}>
          <DialogHeader>
            <DialogTitle>{t("deploy.result.title")}</DialogTitle>
            <DialogDescription>
              {t("deploy.result.description")}
            </DialogDescription>
          </DialogHeader>
          <DeployResult appsUrl={appsUrl} installed={installed} />
          <DialogFooter className="flex-wrap">
            {can(principal, "observability:read") && (
              <Button
                onClick={leaveFor(() => onOpen(installed, "logs"))}
                variant="outline"
              >
                {t("workers.menu.viewLogs")}
              </Button>
            )}
            {can(principal, "files:read") && (
              <Button
                onClick={leaveFor(() => onOpen(installed, "files"))}
                variant="outline"
              >
                {t("workers.action.browseFiles")}
              </Button>
            )}
            <Button onClick={leaveFor(() => onShow(installed.name))}>
              {t("deploy.result.show")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    );
  }
  return (
    <Dialog onOpenChange={(next) => !next && close()} open={open}>
      <DialogContent
        className="sm:max-w-lg"
        closeLabel={t("dialog.close")}
        onDragOver={(event) => event.preventDefault()}
        onDrop={(event) => event.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle>{t("deploy.title")}</DialogTitle>
          <DialogDescription>
            {t("deploy.description")}
          </DialogDescription>
        </DialogHeader>
        <button
          className={
            dragging
              ? "grid min-h-44 place-items-center rounded-xl border-2 border-dashed border-primary bg-accent/50 p-6 text-center transition-colors"
              : "grid min-h-44 place-items-center rounded-xl border-2 border-dashed p-6 text-center transition-colors hover:bg-accent/50"
          }
          onDragEnter={(event) => {
            event.preventDefault();
            event.dataTransfer.dropEffect = "copy";
            setDragging(true);
          }}
          onDragLeave={() => setDragging(false)}
          onDragOver={(event) => {
            event.preventDefault();
            event.dataTransfer.dropEffect = "copy";
            setDragging(true);
          }}
          onDrop={(event) => {
            event.preventDefault();
            setDragging(false);
            const file = event.dataTransfer.files[0];
            if (!file) return;
            if (!file.name.toLowerCase().endsWith(".zip")) {
              generation.current += 1;
              inspectController.current?.abort();
              setStage({ error: new Error(t("deploy.error.onlyZip")), file });
              return;
            }
            void stageFile(file);
          }}
          onClick={() => input.current?.click()}
          type="button"
        >
          <span>
            <UploadCloudIcon className="mx-auto mb-2 size-8 text-muted-foreground" />
            <strong className="block text-sm">
              {t("deploy.drop")}
            </strong>
            <small className="text-muted-foreground">
              {t("deploy.limit")}
            </small>
            {stage.file && (
              <span className="mt-2 block text-sm break-all">{stage.file.name}</span>
            )}
          </span>
          <Input
            accept=".zip"
            className="hidden"
            ref={input}
            type="file"
            onChange={(event) => {
              const file = event.currentTarget.files?.[0];
              // The same file, corrected, can be chosen again.
              event.currentTarget.value = "";
              if (file) void stageFile(file);
            }}
          />
        </button>
        <ActionError className="rounded-lg border border-destructive/30 bg-destructive/10 p-3 text-red-700 dark:text-destructive" error={stage.error}>
          {stage.error?.message}
        </ActionError>
        {stage.inspecting && (
          <p role="status" className="text-sm text-muted-foreground">
            {t("deploy.inspecting")}
          </p>
        )}
        {stage.inspection && (
          <Card>
            <CardContent className="grid gap-2 p-4">
              <div className="flex items-center gap-2">
                <FileArchiveIcon className="size-5 text-primary" />
                <strong>
                  {stage.inspection.name}@{stage.inspection.version}
                </strong>
              </div>
              <p className="text-sm text-muted-foreground">
                {fill(t("deploy.entrypoint"), { entrypoint: stage.inspection.entrypoint ?? "—" })} ·{" "}
                {plural(
                  stage.inspection.files,
                  "deploy.files.one",
                  "deploy.files.other",
                )}{" "}
                ·{" "}
                {formatBytes(stage.inspection.expandedBytes, locale)}
              </p>
              {stage.inspection.hosts.length > 0 && (
                <p className="text-sm text-muted-foreground">
                  {t("deploy.inspect.hosts")}: {stage.inspection.hosts.join(", ")}
                </p>
              )}
              {stage.inspection.base && (
                <p className="text-sm text-muted-foreground">
                  {t("deploy.inspect.base")}: {stage.inspection.base}
                </p>
              )}
              {stage.inspection.currentDefault && (
                <p className="text-sm text-muted-foreground">
                  {t("deploy.inspect.currentDefault")}:{" "}
                  {stage.inspection.currentDefault}
                </p>
              )}
              {stage.inspection.warnings.length > 0 && (
                <ul className="list-disc pl-5 text-sm">
                  {stage.inspection.warnings.map((warning) => (
                    <li key={warning.code}>
                      {t(
                        (INSPECT_WARNING_KEYS[warning.code] ??
                          "deploy.inspect.unknown") as TranslationKey,
                      )}
                      {warning.names && warning.names.length > 0
                        ? `: ${warning.names.join(", ")}`
                        : ""}
                    </li>
                  ))}
                </ul>
              )}
            </CardContent>
          </Card>
        )}
        <DialogFooter>
          <Button
            disabled={deploy.isPending}
            onClick={close}
            variant="outline"
          >
            {t("deploy.cancel")}
          </Button>
          <Button
            disabled={!stage.inspection || stage.inspecting || deploy.isPending}
            onClick={() => deploy.mutate()}
          >
            <RocketIcon />
            {deploy.isPending ? t("deploy.deploying") : t("deploy.deploy")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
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
  const [route, setRoute] = React.useState(() =>
    readRoute(location.pathname, cpanelBase, location.search),
  );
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
  const navigationGroups = [
    {
      label: t("nav.management"),
      entries: visibleNavigation.filter((entry) => !["observability", "metrics", "sessions", "settings"].includes(entry.id)),
    },
    {
      label: t("nav.operations"),
      entries: visibleNavigation.filter((entry) => ["observability", "metrics"].includes(entry.id)),
    },
    {
      label: t("nav.system"),
      entries: visibleNavigation.filter((entry) => ["sessions", "settings"].includes(entry.id)),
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
  const hasTabs = route.target
    ? canReadFiles || canObserve || canReadSecrets
    : canObserve && ["observability", "logs"].includes(route.view);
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
          : ["overview", "workers"].includes(route.view) &&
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
      ? fill(t("metrics.appDescription"), { app: route.app })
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
      : t(active.descriptionKey);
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
            <SidebarGroup key={group.label}>
              <SidebarGroupLabel>{group.label}</SidebarGroupLabel>
              <SidebarMenu>
                {group.entries.map((entry) => (
                <SidebarMenuItem key={entry.id}>
                  <SidebarMenuButton
                    isActive={
                      route.target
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
          {/* Back is for a screen of one app: a version target or the
              Metrics screen of the app without a version. */}
          {(route.target || route.app) && (
            <ActionButton
              label={t("shell.backToWorkers")}
              onClick={() => navigate({ path: "", view: "workers" })}
            >
              <ArrowLeftIcon />
            </ActionButton>
          )}
          <div className="min-w-0">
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
            <p className="truncate text-sm text-muted-foreground">
              {description}
            </p>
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
                ["workers", "users", "keys", "sessions", "settings"].includes(route.view) ||
                (!hasTabs && !can(data.principal, "workers:install"))
                  ? "hidden"
                  : "mb-4 flex min-h-8 flex-wrap items-center gap-3"
              }
            >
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
              <Workers
                apiKey={apiKey}
                data={data}
                onMetrics={(name) =>
                  navigate({ app: name, path: "", view: "metrics" })
                }
                onOpen={(worker, view) =>
                  navigate({
                    path: "",
                    target: { name: worker.name, version: worker.version },
                    view,
                  })
                }
                onRefresh={refresh}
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
            {route.view === "settings" && (
              <ConsoleSettings apiKey={apiKey} principal={data.principal} />
            )}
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
