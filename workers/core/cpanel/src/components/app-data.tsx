import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import { CopyIcon } from "@edger/ui/icons/lucide";
import * as React from "react";

import {
  ApiError,
  apiJson,
  can,
  canChangeApp,
  compareSemver,
  type RuntimeData,
  type Worker,
} from "../lib/api";
import { formatBytes, formatWhen } from "../lib/format";
import { fill, type TranslationKey, useI18n } from "../lib/i18n";
import { permissionPhrase } from "../lib/permissions";
import { servingVersion } from "../lib/versions";
import { TABLE_CARD_CONTENT } from "./data-table";
import { ActionError } from "./live-state";
import { SecretsCard } from "./worker-secrets";
import { WorkerEnv } from "./worker-env";

// The Data and secrets tab of one app (EDG-221): three cards, one below the
// other — what the app keeps on this installation, the variables of the
// version that answers, and the secrets that every version shares. The Data
// card exists only for root and only where apps run on workerd; the other
// two follow the app, not one version. A card whose permission the credential
// lacks says which one it needs, and the others work. Mount it with the app
// as its `key`: what it keeps (the open dialog, the notices) is of one app.

/** The answer of `GET /api/admin/workers/{name}/data`. */
export type WorkerData = {
  bytes: number;
  /** When the newest copy was made, in milliseconds; `null` without one. */
  lastCopyAt: number | null;
  stores: { kind: string; name: string }[];
  /** The version that owns the data, `null` when nothing answers. */
  version: string | null;
};
type CopyAnswer = {
  backup: { bytes: number; durationMs: number; name: string };
};

const KINDS: Record<string, TranslationKey> = {
  d1: "data.kind.d1",
  durable_object: "data.kind.durable_object",
  kv: "data.kind.kv",
  queue: "data.kind.queue",
  r2: "data.kind.r2",
};

/** The refusal of an installation without workerd, which takes the card away. */
const NO_WORKERD_MESSAGE = "this installation does not run apps on workerd";

/** The highest semver that is on disk, answering or not. */
function newestInstalled(versions: Worker[]): string | undefined {
  let newest: string | undefined;
  for (const worker of versions)
    if (newest === undefined || compareSemver(worker.version, newest) > 0)
      newest = worker.version;
  return newest;
}

export function AppData({
  apiKey,
  app,
  data,
}: {
  apiKey: string;
  app: string;
  data: RuntimeData;
}) {
  const { locale, t } = useI18n();
  const principal = data.principal;
  const versions = data.workers.filter((worker) => worker.name === app);
  const target = servingVersion(versions) ?? newestInstalled(versions);
  const canRecycle = can(principal, "workers:toggle");
  return (
    <div className="grid gap-4">
      {principal.isRoot === true && (
        <DataCard apiKey={apiKey} app={app} key={app} />
      )}
      {can(principal, "files:read") ? (
        target === undefined ? (
          <NeedsCard
            note={t("data.noVersion")}
            title={t("data.cardVariables")}
          />
        ) : (
          <WorkerEnv
            apiKey={apiKey}
            canRecycle={canRecycle}
            key={`${app}@${target}`}
            mutable={
              can(principal, "files:write") &&
              versions.find((worker) => worker.version === target)?.origin ===
                "user"
            }
            note={variablesNote(versions, t)}
            target={{ name: app, version: target }}
            variant="card"
          />
        )
      ) : (
        <NeedsCard
          note={fill(t("data.cardNeedsFiles"), {
            permission: permissionPhrase(locale, "files:read"),
          })}
          title={t("data.cardVariables")}
        />
      )}
      {can(principal, "secrets:read") ? (
        <SecretsCard
          apiKey={apiKey}
          app={app}
          canRecycle={canRecycle}
          key={app}
          mutable={canChangeApp(principal, "secrets:write", app)}
        />
      ) : (
        <NeedsCard
          note={fill(t("data.cardNeedsSecrets"), {
            permission: permissionPhrase(locale, "secrets:read"),
          })}
          title={t("secrets.tab")}
        />
      )}
    </div>
  );
}

/** The line below the Variables title: which version the variables are of. */
function variablesNote(
  versions: Worker[],
  t: (key: TranslationKey) => string,
): string {
  const served = servingVersion(versions);
  if (served !== undefined) return fill(t("data.ofServing"), { version: served });
  const newest = newestInstalled(versions);
  return newest === undefined
    ? t("data.noVersion")
    : fill(t("data.ofNewest"), { version: newest });
}

/** A card that stays closed and says which permission would open it. */
function NeedsCard({ note, title }: { note: string; title: string }) {
  return (
    <Card className="gap-0 py-0">
      <CardHeader className="items-center border-b py-3">
        <CardTitle className="text-sm">{title}</CardTitle>
        <CardDescription className="col-start-1">{note}</CardDescription>
      </CardHeader>
    </Card>
  );
}

/** The Data card: what the app keeps, for root only, read once per opening. */
function DataCard({ apiKey, app }: { apiKey: string; app: string }) {
  const { locale, t } = useI18n();
  const today = t("format.today");
  const yesterday = t("format.yesterday");
  const queryClient = useQueryClient();
  const base = `/api/admin/workers/${encodeURIComponent(app)}/data`;
  const queryKey = ["cpanel", "worker-data", apiKey, app];
  const query = useQuery<WorkerData>({
    // The server reads the whole folder: once when the page opens, and
    // again after a copy. Never in an interval.
    gcTime: 0,
    queryFn: () => apiJson<WorkerData>(apiKey, base),
    queryKey,
    refetchOnReconnect: false,
    refetchOnWindowFocus: false,
    staleTime: Number.POSITIVE_INFINITY,
  });
  const [notice, setNotice] = React.useState("");
  const copy = useMutation({
    mutationFn: () =>
      apiJson<CopyAnswer>(apiKey, `${base}/backup`, { method: "POST" }),
    onMutate: () => setNotice(""),
    onSuccess: ({ backup }) => {
      setNotice(
        fill(t("data.copied"), {
          name: backup.name,
          size: formatBytes(backup.bytes, locale),
        }),
      );
      void queryClient.invalidateQueries({ queryKey });
    },
  });
  // Without workerd there is nothing to show: not even the card.
  const refused = query.error;
  if (
    refused instanceof ApiError &&
    refused.status === 503 &&
    refused.message === NO_WORKERD_MESSAGE
  )
    return null;
  const loading = query.isPending;
  const failed = query.isError;
  const summary = query.data;
  const empty =
    summary !== undefined && summary.stores.length === 0 && summary.bytes === 0;
  return (
    <Card className="gap-0 py-0">
      <CardHeader className="items-center border-b py-3">
        <CardTitle className="text-sm">{t("data.cardTitle")}</CardTitle>
        <CardDescription className="col-start-1">
          {summary === undefined
            ? t("data.note")
            : dataLine(summary, locale, t, today, yesterday)}
        </CardDescription>
        {summary !== undefined && !empty && (
          <CardAction>
            <Button
              disabled={copy.isPending}
              onClick={() => copy.mutate()}
              variant="outline"
            >
              {!copy.isPending && <CopyIcon />}
              {copy.isPending ? t("data.copying") : t("data.copyNow")}
            </Button>
          </CardAction>
        )}
      </CardHeader>
      <CardContent className={TABLE_CARD_CONTENT}>
        <p className="text-sm empty:hidden" role="status">
          {loading ? t("data.loading") : notice}
        </p>
        {failed && (
          <div className="flex flex-wrap items-center gap-2">
            <ActionError error={query.error}>
              {fill(t("data.loadError"), { reason: query.error.message })}
            </ActionError>
            <Button
              onClick={() => void query.refetch()}
              size="sm"
              variant="outline"
            >
              {t("live.retry")}
            </Button>
          </div>
        )}
        {empty && <p className="text-muted-foreground">{t("data.none")}</p>}
        {summary !== undefined && summary.stores.length > 0 && (
          <div data-slot="data-grid">
          <table className="w-full table-fixed text-sm">
            <thead>
              <tr className="text-left text-xs text-muted-foreground">
                <th className="h-10 font-medium">{t("data.type")}</th>
                <th className="h-10 font-medium">{t("values.name")}</th>
              </tr>
            </thead>
            <tbody>
              {summary.stores.map((store) => (
                <tr className="border-t" key={`${store.kind} ${store.name}`}>
                  <td className="py-2">
                    {KINDS[store.kind] === undefined
                      ? store.kind
                      : t(KINDS[store.kind])}
                  </td>
                  <td className="py-2">
                    <span
                      className="block truncate font-mono text-xs"
                      title={store.name}
                    >
                      {store.name}
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          </div>
        )}
        {copy.error !== null && copy.error !== undefined && (
          <ActionError error={copy.error}>{copy.error.message}</ActionError>
        )}
      </CardContent>
    </Card>
  );
}

/** The line below the title: "{size} in all. Last copy: {when}". */
function dataLine(
  summary: WorkerData,
  locale: string | undefined,
  t: (key: TranslationKey) => string,
  today: string,
  yesterday: string,
): string {
  const size = fill(t("data.inAll"), {
    size: formatBytes(summary.bytes, locale),
  });
  if (summary.lastCopyAt === null) return `${size} ${t("data.noCopy")}`;
  return `${size} ${t("data.lastCopy")} ${formatWhen(
    locale,
    summary.lastCopyAt,
    { today, yesterday },
  )}`;
}
