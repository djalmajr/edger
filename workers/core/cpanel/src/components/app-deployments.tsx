import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import { Skeleton } from "@edger/ui/components/ui/skeleton";
import * as React from "react";

import {
  can,
  compareSemver,
  type DeploymentPage,
  type DeploymentRow,
  listDeployments,
  type Principal,
  type RuntimeData,
  type Worker,
} from "../lib/api";
import {
  byLine,
  historyLines,
  type HistoryLine,
  liveBackTo,
  liveChange,
  versionNote,
} from "../lib/deployments";
import { formatFull, formatWhen } from "../lib/format";
import { fill, useI18n } from "../lib/i18n";
import { missingPermission } from "../lib/permissions";
import { dataStaleSince, oldest } from "../lib/live-query";
import { servingVersion } from "../lib/versions";
import { ConfirmDialog } from "./confirm-dialog";
import { Health, LoadError, StaleNotice } from "./live-state";
import { ReasonedButton } from "./reasoned-button";
import {
  useVersionActions,
  VersionActionDialogs,
  VersionActionNotices,
  VersionRowActions,
} from "./version-actions";

// The Deployments screen of one app (EDG-221): the version answering the
// visits, and the other versions as its history, to go back to. The rows
// come from the deployments store; the versions of the runtime list the
// buttons that the unreadable history could not label. Mount it with the app
// as its `key`: what it keeps (the last answer, the open dialog, the older
// pages, the notices) is of one app.

export function AppDeployments({
  apiKey,
  app,
  data,
  onOpenTarget,
  staleSince,
}: {
  apiKey: string;
  app: string;
  data: RuntimeData;
  /** Opens the screen of one version. */
  onOpenTarget(
    worker: { name: string; version: string },
    view: "env" | "files" | "logs" | "observability",
  ): void;
  /** When the runtime data was read, set only while it is not up to date. */
  staleSince?: number;
}) {
  const { t } = useI18n();
  const queryClient = useQueryClient();
  const api = useVersionActions({ apiKey, onChanged: async () => {} });
  const [olderCount, setOlderCount] = React.useState(0);
  const queryKey = ["cpanel", "deployments", apiKey, app, olderCount] as const;
  const query = useQuery<DeploymentPage[]>({
    // The older pages are part of the same read: an invalidation refreshes
    // the whole set that is on the screen.
    placeholderData: (previous) => previous,
    queryFn: async () => {
      const pages = [await listDeployments(apiKey, app, { limit: 100 })];
      while (
        pages.length <= olderCount &&
        pages[pages.length - 1].next !== null
      )
        pages.push(
          await listDeployments(apiKey, app, {
            before: pages[pages.length - 1].next as number,
            limit: 100,
          }),
        );
      return pages;
    },
    queryKey,
  });
  const pages = query.data ?? [];
  const last: DeploymentPage | undefined = pages[pages.length - 1];
  const rows: DeploymentRow[] = pages.flatMap((page) => page.deployments);
  const failed = query.isError && query.data === undefined;
  const loading = query.isPending && query.data === undefined;
  // Without the history, the version answering is the one the runtime
  // serves; with it, the answer of the store is the truth of now.
  const live = failed ? (servingVersion(data.workers.filter((w) => w.name === app)) ?? null) : (last?.defaultVersion ?? null);
  const versions = data.workers.filter((worker) => worker.name === app);
  const entryFor = (version: string): Worker | undefined =>
    versions.find((worker) => worker.version === version);
  const canObserve = can(data.principal, "observability:read");
  const words = { today: t("format.today"), yesterday: t("format.yesterday") };
  const byLabels = {
    actorKey: t("deployments.actorKey"),
    actorOtherKey: t("deployments.actorOtherKey"),
    actorPerson: t("deployments.actorPerson"),
    api: "API",
    cleanup: t("deployments.viaCleanup"),
    console: t("deployments.viaConsole"),
    mcp: "MCP",
    template: t("deployments.by"),
  };
  const [goBackTarget, setGoBackTarget] = React.useState<Worker | null>(null);
  const listRef = React.useRef<HTMLDivElement>(null);
  const askedOlder = React.useRef(false);
  // With the last page the button leaves, and the focus stays in the list.
  React.useEffect(() => {
    if (!askedOlder.current || query.isFetching) return;
    askedOlder.current = false;
    if (document.activeElement === document.body) listRef.current?.focus();
  }, [query.isFetching, pages.length]);
  const lines: HistoryLine[] = failed
    ? versions
        .filter((worker) => worker.version !== live)
        .map((worker) => ({
          entry: undefined,
          installed: true,
          unrecorded: false,
          version: worker.version,
        }))
        .sort((left, right) => compareSemver(right.version, left.version))
    : historyLines({
        complete: last?.next === null,
        installed: versions.map((worker) => worker.version),
        live,
        rows,
        unrecorded: last?.unrecorded,
      });
  const liveEntry = live === null ? undefined : entryFor(live);
  const takenLive = liveChange(rows, live);
  const backTo = liveBackTo(
    rows,
    live,
    new Set(versions.map((worker) => worker.version)),
  );
  const goBackEntry = failed || backTo === undefined ? undefined : entryFor(backTo);
  const liveNote = versionNote(rows, live);
  const stale = oldest(
    staleSince,
    dataStaleSince(queryClient, queryKey, {
      data: query.data,
      isError: query.isError,
      isPaused: query.isPaused,
    }),
  );
  return (
    <div className="grid gap-4">
      <VersionActionNotices api={api} />
      <LoadError
        messages={[
          failed ? t("deployments.readError") : undefined,
          failed ? t("deployments.listStays") : undefined,
        ]}
      />
      <StaleNotice since={stale} />
      {loading && (
        <div
          aria-busy
          aria-label={t("deployments.loading")}
          className="grid gap-4"
          role="status"
        >
          <Skeleton className="h-24 w-full" />
          <Skeleton className="h-48 w-full" />
        </div>
      )}
      {!loading && (
        <Card className="gap-0 py-0">
          <CardHeader className="items-center border-b py-3">
            <CardTitle className="text-sm">{t("deployments.live")}</CardTitle>
            {goBackEntry !== undefined && (
              <CardAction className="row-span-1 self-center">
                <GoBackButton
                  busy={api.busy}
                  label={fill(t("deployments.goBack"), {
                    version: goBackEntry.version,
                  })}
                  onClick={() => setGoBackTarget(goBackEntry)}
                  principal={data.principal}
                  worker={goBackEntry}
                />
              </CardAction>
            )}
          </CardHeader>
          <CardContent className="flex flex-wrap items-center gap-x-6 gap-y-3 py-4">
            {live === null ? (
              <p className="text-muted-foreground">
                {t("deployments.noneAnswering")}
              </p>
            ) : (
              <>
                <div className="min-w-0 flex-1">
                  <p className="text-lg font-semibold break-all">{live}</p>
                  {liveNote !== undefined && (
                    <p className="break-words text-muted-foreground">
                      {liveNote}
                    </p>
                  )}
                </div>
                {takenLive !== undefined && (
                  <WhenByLine labels={byLabels} row={takenLive} words={words} />
                )}
                {canObserve && (
                  <Health
                    health={data.metricsStats?.workers?.find(
                      (worker) =>
                        worker.name === app && worker.version === live,
                    )?.health}
                  />
                )}
                {liveEntry !== undefined && (
                  <VersionRowActions
                    api={api}
                    busy={api.busy}
                    data={data}
                    onOpen={onOpenTarget}
                    testId={`deployment-line-${live}`}
                    versions={versions}
                    worker={liveEntry}
                  />
                )}
              </>
            )}
          </CardContent>
        </Card>
      )}
      {!loading && (
        <Card className="gap-0 py-0">
          <CardHeader className="border-b py-3">
            <CardTitle className="text-sm">{t("deployments.history")}</CardTitle>
          </CardHeader>
          {lines.length === 0 && (
            <CardContent className="py-4 text-muted-foreground">
              {t("deployments.noOther")}
            </CardContent>
          )}
          {/* One grid for all the lines, so that the times are in a column. */}
          <div
            className="grid grid-cols-[minmax(0,1fr)_minmax(0,auto)_auto] divide-y outline-none"
            ref={listRef}
            tabIndex={-1}
          >
            {lines.map((line) => {
              const entry = entryFor(line.version);
              return (
                <div
                  className="col-span-3 grid min-h-14 grid-cols-subgrid items-center gap-x-6 px-4 py-2"
                  data-testid={`deployment-line-${line.version}`}
                  key={line.version}
                >
                  <div className="min-w-0">
                    <p
                      className={
                        line.installed
                          ? "font-medium break-all"
                          : "break-all text-muted-foreground"
                      }
                    >
                      {line.version}
                    </p>
                    {line.entry?.note && (
                      <p className="break-words text-muted-foreground">
                        {line.entry.note}
                      </p>
                    )}
                  </div>
                  <div>
                    {line.entry !== undefined ? (
                      <WhenByLine
                        labels={byLabels}
                        row={line.entry}
                        words={words}
                      />
                    ) : line.unrecorded ? (
                      <small className="text-muted-foreground">
                        {t("deployments.beforeHistory")}
                      </small>
                    ) : null}
                  </div>
                  {line.installed ? (
                    <div className="flex items-center justify-end gap-1">
                      <GoBackButton
                        busy={api.busy}
                        label={t("deployments.goBackThis")}
                        onClick={() => entry && setGoBackTarget(entry)}
                        principal={data.principal}
                        worker={entry}
                      />
                      {entry !== undefined && (
                        <VersionRowActions
                          api={api}
                          busy={api.busy}
                          data={data}
                          onOpen={onOpenTarget}
                          versions={versions}
                          worker={entry}
                        />
                      )}
                    </div>
                  ) : (
                    <span className="text-right text-muted-foreground">
                      {t("deployments.removed")}
                    </span>
                  )}
                </div>
              );
            })}
          </div>
          {last !== undefined && last.next !== null && (
            <div className="border-t p-3">
              <Button
                disabled={api.busy || query.isFetching}
                onClick={() => {
                  askedOlder.current = true;
                  setOlderCount((count) => count + 1);
                }}
                size="sm"
                variant="outline"
              >
                {t("deployments.showOlder")}
              </Button>
            </div>
          )}
        </Card>
      )}
      {goBackTarget !== null && (
        <ConfirmDialog
          action={() => api.promoteRequest(goBackTarget)}
          cancelLabel={t("workers.confirm.cancel")}
          confirmLabel={t("deployments.confirm.go")}
          confirmVariant="default"
          description={fill(t("deployments.confirm.text"), {
            live: live ?? "",
          })}
          key={`${goBackTarget.name}@${goBackTarget.version}`}
          onClose={() => setGoBackTarget(null)}
          // The promotion notice (with the retired versions) speaks the
          // result; the mutation already read the runtime and the history
          // again.
          onDone={() => {}}
          title={fill(t("deployments.confirm.title"), {
            version: goBackTarget.version,
          })}
        />
      )}
      <VersionActionDialogs apiKey={apiKey} api={api} />
    </div>
  );
}

/** Goes back to a version. Who may not do it sees why, as in every table. */
function GoBackButton({
  busy,
  label,
  onClick,
  principal,
  worker,
}: {
  busy: boolean;
  label: string;
  onClick(): void;
  principal: Principal;
  /** Absent while the list of versions does not have it. */
  worker?: Worker;
}) {
  const { locale, t } = useI18n();
  const reason = !can(principal, "workers:promote")
    ? missingPermission(locale, t, "workers:promote")
    : worker !== undefined && worker.origin !== "user"
      ? t("workers.menu.reason.core")
      : worker?.visibility === "internal"
        ? t("workers.menu.reason.internal")
        : undefined;
  if (reason)
    return (
      <ReasonedButton reason={reason} size="sm" variant="outline">
        {label}
      </ReasonedButton>
    );
  return (
    <Button
      disabled={busy || worker === undefined}
      onClick={onClick}
      size="sm"
      variant="outline"
    >
      {label}
    </Button>
  );
}

/** The time and the author of a row, as plain text: a name is what a person
 * wrote, never markup. The short time has the whole one in its `title`. */
function WhenByLine({
  labels,
  row,
  words,
}: {
  labels: Parameters<typeof byLine>[0];
  row: DeploymentRow;
  words: { today: string; yesterday: string };
}) {
  const { locale } = useI18n();
  const full = formatFull(locale, row.at);
  return (
    <div className="min-w-0">
      <p>
        <time aria-label={full} dateTime={row.at} title={full}>
          {formatWhen(locale, row.at, words)}
        </time>
      </p>
      <p className="text-xs break-words text-muted-foreground">
        {byLine(labels, row)}
      </p>
    </div>
  );
}
