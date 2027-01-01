import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@edger/ui/components/ui/dialog";
import { Input } from "@edger/ui/components/ui/input";
import { Trash2Icon } from "@edger/ui/icons/lucide";
import * as React from "react";

import {
  apiJson,
  can,
  canChangeApp,
  compareSemver,
  getRoutingPolicy,
  listCronJobs,
  listDeployments,
  type Principal,
  type RuntimeData,
  type Worker,
  workerUrl,
} from "../lib/api";
import { formatWhen } from "../lib/format";
import { fill, type Locale, translatePlural, useI18n } from "../lib/i18n";
import { missingPermission } from "../lib/permissions";
import {
  limitDurationWords,
  putBackOnAir,
  scheduleInWords,
} from "../lib/settings";
import { useLiveQuery } from "../lib/live-query";
import { ConfirmDialog } from "./confirm-dialog";
import { ActionError, FailedRead } from "./live-state";
import { ReasonedButton } from "./reasoned-button";
import { RoutingPolicyPanel } from "./routing-policy";
import { servingVersion } from "../lib/versions";

// The Settings tab of one app (EDG-221): three cards, one below the other —
// what the installation lets the app use, the tasks its manifest schedules,
// and the two actions that take the whole app off the air or remove it. The
// routing policy keeps its own card in between, only while a routing feature
// is on. The tab itself is open to anyone who may read the app: what a card
// needs beyond `workers:read` it says itself, and the others work.

/** The Scheduled tasks card re-reads while it is on the screen. */
const CRON_READ_EVERY_MS = 10_000;

export function AppSettings({
  apiKey,
  app,
  data,
  onDeleted,
}: {
  apiKey: string;
  app: string;
  data: RuntimeData;
  /** The app left with everything it had. */
  onDeleted(): void;
}) {
  const { t } = useI18n();
  const queryClient = useQueryClient();
  // Here and not in its card: the versions leave the list before the dialog
  // has said whether something of the app stayed.
  const [deleting, setDeleting] = React.useState(false);
  const versions = data.workers
    .filter((worker) => worker.name === app)
    .sort((left, right) => compareSemver(right.version, left.version));
  const refresh = React.useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: ["cpanel"] });
  }, [queryClient]);
  const routing =
    data.tenantRoutingEnabled === true || data.weightedRoutingEnabled === true;
  return (
    <>
      {versions.length === 0 ? (
        <p className="text-muted-foreground" role="status">
          {t("appSettings.gone")}
        </p>
      ) : (
        <div className="grid gap-4">
          <GeneralCard appsUrl={data.appsUrl} versions={versions} />
          {routing && (
            <Card className="gap-0 py-0 [&>section]:border-t-0">
              <RoutingPolicyPanel
                apiKey={apiKey}
                principal={data.principal}
                tenantRoutingEnabled={data.tenantRoutingEnabled === true}
                versions={versions}
                weightedRoutingEnabled={data.weightedRoutingEnabled === true}
              />
            </Card>
          )}
          <TasksCard
            answers={servingVersion(versions) !== undefined}
            apiKey={apiKey}
            app={app}
            principal={data.principal}
          />
          <DangerCard
            apiKey={apiKey}
            app={app}
            data={data}
            onChanged={refresh}
            onDelete={() => setDeleting(true)}
            versions={versions}
          />
        </div>
      )}
      {deleting && (
        <DeleteDialog
          apiKey={apiKey}
          app={app}
          onClose={() => setDeleting(false)}
          onDeleted={onDeleted}
          onDone={refresh}
          root={data.principal.isRoot === true}
        />
      )}
    </>
  );
}

function SettingsCard({
  children,
  note,
  title,
}: {
  children: React.ReactNode;
  note?: string;
  title: string;
}) {
  return (
    <Card className="gap-0 py-0">
      <CardHeader className="border-b py-3">
        <CardTitle className="text-sm">{title}</CardTitle>
        {note && <CardDescription>{note}</CardDescription>}
      </CardHeader>
      <CardContent className="divide-y px-0">{children}</CardContent>
    </Card>
  );
}

/** What it is at the left, and its value or its button at the right. */
function Row({
  children,
  note,
  title,
}: {
  children: React.ReactNode;
  note?: string;
  title: string;
}) {
  return (
    <div className="flex items-center justify-between gap-4 px-4 py-3 text-sm">
      <div className="min-w-0">
        <p className="font-medium">{title}</p>
        {note && <p className="text-xs text-muted-foreground">{note}</p>}
      </div>
      <div className="max-w-[60%] shrink-0 text-right break-all">{children}</div>
    </div>
  );
}

/** The version that answers the visits, or the newest installed. */
function shownVersion(versions: Worker[]): Worker {
  const serving = servingVersion(versions);
  return (
    versions.find((worker) => worker.version === serving) ?? versions[0]
  );
}

/** As in the list of the applications: where the app is, without the scheme. */
function shownAddress(
  versions: Worker[],
  appsUrl: RuntimeData["appsUrl"],
): string | undefined {
  if (servingVersion(versions) === undefined) return undefined;
  return workerUrl(shownVersion(versions), appsUrl)?.replace(
    /^[a-z][a-z0-9+.-]*:\/\//i,
    "",
  );
}

/**
 * What the version that answers may use. A row is left out when the server
 * sent no value for it: an older server, or a kind without that limit.
 */
function GeneralCard({
  appsUrl,
  versions,
}: {
  appsUrl: RuntimeData["appsUrl"];
  versions: Worker[];
}) {
  const { locale, t } = useI18n();
  const { keepVersions, limits } = shownVersion(versions);
  const timeout = limits ? limitDurationWords(limits.timeoutMs) : null;
  const address = shownAddress(versions, appsUrl);
  const noAddress =
    servingVersion(versions) === undefined
      ? t("appSettings.offAirNone")
      : t("workers.action.openUrl.none");
  return (
    <SettingsCard title={t("appSettings.generalTitle")}>
      <Row
        note={t("appSettings.rowAddressNote")}
        title={t("appSettings.rowAddress")}
      >
        {address ? (
          <span className="font-mono text-xs">{address}</span>
        ) : (
          <span className="break-normal text-muted-foreground">
            {noAddress}
          </span>
        )}
      </Row>
      {limits?.memoryMb != null && (
        <Row
          note={t("appSettings.rowMemoryNote")}
          title={t("appSettings.rowMemory")}
        >
          {`${limits.memoryMb} MB`}
        </Row>
      )}
      {limits != null && (
        <Row
          note={t("appSettings.rowTimeoutNote")}
          title={t("appSettings.rowTimeout")}
        >
          {timeout === null
            ? `${limits.timeoutMs} ms`
            : translatePlural(
                locale,
                timeout.count,
                timeout.one,
                timeout.other,
              )}
        </Row>
      )}
      {keepVersions != null && (
        <Row
          note={t(
            keepVersions === 0
              ? "appSettings.rowKeepAllNote"
              : "appSettings.rowKeepNote",
          )}
          title={t("appSettings.rowKeep")}
        >
          {keepVersions === 0 ? t("appSettings.rowKeepAll") : keepVersions}
        </Row>
      )}
    </SettingsCard>
  );
}

/** The tasks the manifest schedules, read from the running scheduler. */
function TasksCard({
  answers,
  apiKey,
  app,
  principal,
}: {
  /** Without a version that answers nothing runs, whatever the last read said. */
  answers: boolean;
  apiKey: string;
  app: string;
  principal: Principal;
}) {
  const { locale, t } = useI18n();
  const allowed = can(principal, "observability:read");
  const query = useLiveQuery({
    enabled: allowed,
    queryFn: () => listCronJobs(apiKey),
    queryKey: ["cpanel", "cron", apiKey],
    refetchInterval: CRON_READ_EVERY_MS,
  });
  const jobs = query.data?.jobs.filter(
    (job) => job.worker === app && job.state !== "draining",
  );
  const days = {
    today: t("format.today"),
    tomorrow: t("format.tomorrow"),
    yesterday: t("format.yesterday"),
  };
  const said = !allowed
    ? missingPermission(locale, t, "observability:read")
    : query.loading
      ? t("appSettings.tasksLoading")
      : query.data?.enabled === false
        ? t("appSettings.tasksDisabled")
        : query.data && !answers
          ? t("appSettings.offAirNone")
          : jobs?.length === 0
            ? t("appSettings.tasksEmpty")
            : undefined;
  return (
    <SettingsCard
      note={t("appSettings.tasksNote")}
      title={t("appSettings.tasksTitle")}
    >
      {(query.error || query.staleSince !== undefined) && (
        <div className="px-4 py-3">
          <FailedRead
            message={(error) =>
              fill(t("appSettings.tasksError"), { reason: error.message })
            }
            query={query}
          />
        </div>
      )}
      {said !== undefined ? (
        <p className="px-4 py-3 text-sm text-muted-foreground" role="status">
          {said}
        </p>
      ) : (
        jobs?.map((job) => (
          <Row
            key={`${job.method} ${job.path} ${job.schedule}`}
            note={
              job.nextRunAt === null
                ? undefined
                : fill(t("appSettings.tasksNext"), {
                    when: formatWhen(locale, job.nextRunAt, days),
                  })
            }
            title={scheduleText(job.schedule, locale, t)}
          >
            <span className="font-mono text-xs">
              {job.method === "GET" ? job.path : `${job.method} ${job.path}`}
            </span>
          </Row>
        ))
      )}
    </SettingsCard>
  );
}

/** The schedule said in words, or the text the manifest holds. */
function scheduleText(
  schedule: string,
  locale: Locale,
  t: ReturnType<typeof useI18n>["t"],
): string {
  const words = scheduleInWords(schedule);
  if (words === null) return schedule;
  if ("key" in words) return fill(t(words.key), words.vars ?? {});
  return translatePlural(locale, words.count, words.one, words.other);
}

/** The two actions that change the whole app. */
function DangerCard({
  apiKey,
  app,
  data,
  onChanged,
  onDelete,
  versions,
}: {
  apiKey: string;
  app: string;
  data: RuntimeData;
  onChanged(): void;
  onDelete(): void;
  versions: Worker[];
}) {
  const { locale, t } = useI18n();
  const [asking, setAsking] = React.useState<"offAir" | "onAir">();
  const principal = data.principal;
  // Any version that is on counts: a draft answers at its own address too.
  const isOn = versions.some((worker) => worker.status !== "disabled");
  // Which version comes back: the one that answered before. Read only when
  // it is needed, and again each time, because a page kept from before does
  // not have the row that says so.
  const history = useQuery({
    enabled: !isOn,
    gcTime: 0,
    queryFn: () => listDeployments(apiKey, app, { limit: 100 }),
    queryKey: ["cpanel", "settings-history", apiKey, app],
    retry: false,
  });
  const version = history.isFetching
    ? undefined
    : putBackOnAir(history.data?.deployments ?? [], versions);
  const refused = (permission: string) =>
    versions.some((worker) => worker.origin !== "user")
      ? t("workers.menu.reason.core")
      : canChangeApp(principal, permission, app)
        ? undefined
        : missingPermission(locale, t, permission);
  const deleteReason = refused("workers:delete");
  const switchReason =
    refused("workers:toggle") ??
    (isOn || version
      ? undefined
      : version === null
        ? t("appSettings.onAirNothing")
        : t("appSettings.onAirLoading"));
  const switchLabel = t(isOn ? "appSettings.offAir" : "appSettings.onAir");
  return (
    <SettingsCard title={t("appSettings.dangerTitle")}>
      <Row
        note={
          isOn
            ? t("appSettings.offAirRowNote")
            : version
              ? fill(t("appSettings.onAirRowNote"), { version })
              : t("appSettings.offAirNone")
        }
        title={switchLabel}
      >
        {switchReason === undefined ? (
          <Button
            onClick={() => setAsking(isOn ? "offAir" : "onAir")}
            variant="outline"
          >
            {switchLabel}
          </Button>
        ) : (
          <ReasonedButton reason={switchReason} variant="outline">
            {switchLabel}
          </ReasonedButton>
        )}
      </Row>
      <Row
        note={t("appSettings.deleteRowNote")}
        title={t("appSettings.delete")}
      >
        {deleteReason === undefined ? (
          <Button onClick={onDelete} variant="destructive">
            <Trash2Icon />
            {t("workers.confirm.delete")}
          </Button>
        ) : (
          <ReasonedButton reason={deleteReason} variant="destructive">
            <Trash2Icon />
            {t("workers.confirm.delete")}
          </ReasonedButton>
        )}
      </Row>
      {asking === "offAir" && (
        <ConfirmDialog
          action={() =>
            apiJson(
              apiKey,
              `/api/admin/workers/${encodeURIComponent(app)}/disable?all=true`,
              { method: "POST" },
            )
          }
          cancelLabel={t("workers.confirm.cancel")}
          confirmLabel={t("appSettings.offAir")}
          description={fill(t("appSettings.offAirDescription"), {
            address: shownAddress(versions, data.appsUrl) ?? app,
          })}
          onClose={() => setAsking(undefined)}
          onDone={onChanged}
          title={fill(t("appSettings.offAirTitle"), { app })}
        />
      )}
      {asking === "onAir" && version && (
        <OnAirDialog
          apiKey={apiKey}
          app={app}
          onClose={() => setAsking(undefined)}
          onDone={onChanged}
          version={version}
          weighted={data.weightedRoutingEnabled === true}
        />
      )}
    </SettingsCard>
  );
}

/** Names the version that comes back, and warns when the visits are split. */
function OnAirDialog({
  apiKey,
  app,
  onClose,
  onDone,
  version,
  weighted,
}: {
  apiKey: string;
  app: string;
  onClose(): void;
  onDone(): void;
  version: string;
  weighted: boolean;
}) {
  const { t } = useI18n();
  const policy = useQuery({
    enabled: weighted,
    queryFn: () => getRoutingPolicy(apiKey, app),
    // The entry of the routing card: the same read.
    queryKey: ["cpanel", "routing-policy", app],
    retry: false,
  });
  const split = policy.data?.traffic?.versions.some(
    (entry) => entry.weight > 0 && entry.version !== version,
  );
  const comes = fill(t("appSettings.onAirRowNote"), { version });
  return (
    <ConfirmDialog
      action={() =>
        apiJson(
          apiKey,
          `/api/admin/workers/${encodeURIComponent(app)}/enable?version=${encodeURIComponent(version)}`,
          { method: "POST" },
        )
      }
      cancelLabel={t("workers.confirm.cancel")}
      confirmLabel={t("appSettings.onAir")}
      confirmVariant="default"
      description={split ? `${comes} ${t("appSettings.splitWarning")}` : comes}
      onClose={onClose}
      onDone={onDone}
      title={fill(t("appSettings.onAirTitle"), { app })}
    />
  );
}

/** What `DELETE /api/admin/workers/{name}?purge=true` could not remove. */
function failuresOf(answer: unknown): string[] {
  const failures = (answer as { failures?: unknown } | null)?.failures;
  return Array.isArray(failures) ? failures.map(String) : [];
}

/**
 * The name typed confirms it. When something of the app stayed, the dialog
 * says what, and the same request tries it again: the versions are gone then.
 */
function DeleteDialog({
  apiKey,
  app,
  onClose,
  onDeleted,
  onDone,
  root,
}: {
  apiKey: string;
  app: string;
  onClose(): void;
  onDeleted(): void;
  onDone(): void;
  root: boolean;
}) {
  const { t } = useI18n();
  const field = React.useId();
  const [typed, setTyped] = React.useState("");
  const run = useMutation({
    mutationFn: () =>
      apiJson<unknown>(
        apiKey,
        `/api/admin/workers/${encodeURIComponent(app)}?purge=true`,
        { method: "DELETE" },
      ).then(failuresOf),
    onSuccess: (failures) => {
      onDone();
      if (failures.length > 0) return;
      onClose();
      onDeleted();
    },
  });
  const failures = run.data ?? [];
  const ready = typed === app && !run.isPending;
  return (
    <Dialog onOpenChange={(open) => !open && !run.isPending && onClose()} open>
      <DialogContent closeLabel={t("dialog.close")}>
        <form
          className="grid gap-4"
          onSubmit={(event) => {
            event.preventDefault();
            if (ready) run.mutate();
          }}
        >
          <DialogHeader>
            <DialogTitle>
              {fill(t("appSettings.deleteTitle"), { app })}
            </DialogTitle>
            <DialogDescription>
              {t("appSettings.deleteDescription")}
              {root && ` ${t("appSettings.deleteDataNote")}`}
            </DialogDescription>
          </DialogHeader>
          <div className="grid gap-2">
            <label className="text-sm font-medium" htmlFor={field}>
              {fill(t("appSettings.deleteType"), { app })}
            </label>
            <Input
              autoComplete="off"
              disabled={run.isPending}
              id={field}
              onChange={(event) => setTyped(event.target.value)}
              spellCheck={false}
              value={typed}
            />
          </div>
          <ActionError error={run.error}>{run.error?.message}</ActionError>
          {failures.length > 0 && (
            <ActionError error={run.data}>
              {t("appSettings.deleteFailed")} {failures.join(" ")}
            </ActionError>
          )}
          <DialogFooter>
            <Button
              disabled={run.isPending}
              onClick={onClose}
              type="button"
              variant="outline"
            >
              {t("workers.confirm.cancel")}
            </Button>
            <Button disabled={!ready} type="submit" variant="destructive">
              {run.isPending
                ? t("appSettings.deleting")
                : failures.length > 0
                  ? t("live.retry")
                  : t("appSettings.delete")}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
