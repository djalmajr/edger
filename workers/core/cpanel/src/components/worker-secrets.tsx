import { useMutation, useQueryClient } from "@tanstack/react-query";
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
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@edger/ui/components/ui/dialog";
import { Input } from "@edger/ui/components/ui/input";
import {
  ArrowLeftRightIcon,
  HistoryIcon,
  PlusIcon,
  Trash2Icon,
} from "@edger/ui/icons/lucide";
import * as React from "react";

import { apiJson } from "../lib/api";
import { formatFull, formatWhen } from "../lib/format";
import { fill, type TranslationKey, useI18n } from "../lib/i18n";
import { useLiveQuery } from "../lib/live-query";
import { ConfirmDialog } from "./confirm-dialog";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  TABLE_CARD_CONTENT,
  useDataTable,
  type DataTableColumnDef,
} from "./data-table";
import { ActionError, FailedRead } from "./live-state";
import { ReasonedButton } from "./reasoned-button";
import { RecycleChoice, ValueDialog } from "./value-dialog";

/** Never a value: the server has no route that gives one. */
export type AppSecret = {
  createdAt: number;
  name: string;
  /** Where the value is, when it is in the external vault. */
  reference?: { field: string; key: string; version: number };
  updatedAt: number;
  /** The one in use. */
  version: number;
  versions: { createdAt: number; version: number }[];
};
type Changed = {
  recycled?: { version: string }[];
  secret: string;
  version: number;
};

/** The rule of the server (`validate_app_secret_name`), which has the last word. */
export function isSecretName(name: string): boolean {
  return /^[A-Z_][A-Z0-9_]{0,63}$/.test(name) && !name.startsWith("EDGER_");
}

/**
 * The Secrets card of the app's Data and secrets tab (EDG-221). The secrets
 * are of the app and every version of it shares them; the app only receives
 * the names that its manifest declares. Mount it with the app as its `key`.
 */
export function SecretsCard({
  apiKey,
  app,
  canRecycle,
  mutable,
}: {
  apiKey: string;
  app: string;
  canRecycle: boolean;
  mutable: boolean;
}) {
  const { locale, t } = useI18n();
  const queryClient = useQueryClient();
  const base = `/api/admin/workers/${encodeURIComponent(app)}/secrets`;
  const queryKey = ["cpanel", "secrets", apiKey, app];
  const query = useLiveQuery({
    queryFn: () => apiJson<AppSecret[]>(apiKey, base),
    queryKey,
  });
  const secrets = query.data ?? [];
  const [search, setSearch] = React.useState("");
  const [editing, setEditing] = React.useState<AppSecret | "new">();
  const [seeing, setSeeing] = React.useState<AppSecret>();
  const [deleting, setDeleting] = React.useState<AppSecret>();
  const [notice, setNotice] = React.useState("");
  const refresh = () => void queryClient.invalidateQueries({ queryKey });
  const today = t("format.today");
  const yesterday = t("format.yesterday");
  const changedTime = React.useCallback(
    (seconds: number) =>
      formatWhen(locale, seconds * 1000, { today, yesterday }),
    [locale, today, yesterday],
  );

  function changed({ recycled, secret, version }: Changed) {
    const versions = recycled?.map((it) => it.version).join(", ");
    setNotice(
      fill(
        t(
          recycled === undefined
            ? "secrets.changed"
            : versions
              ? "secrets.changedNow"
              : "secrets.changedNobody",
        ),
        { name: secret, version, versions: versions ?? "" },
      ),
    );
    refresh();
  }

  const columns = React.useMemo<DataTableColumnDef<AppSecret>[]>(
    () => [
      {
        accessorKey: "name",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("values.name")} />
        ),
        cell: ({ row }) => (
          <>
            <span
              className="block truncate font-mono text-xs"
              title={row.original.name}
            >
              {row.original.name}
            </span>
            {row.original.reference && (
              <span className="block text-xs text-muted-foreground wrap-anywhere">
                {fill(t("secrets.reference"), row.original.reference)}
              </span>
            )}
          </>
        ),
        size: 240,
      },
      {
        accessorKey: "updatedAt",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("secrets.updatedAt")} />
        ),
        cell: ({ row: { original } }) => (
          <span title={formatFull(locale, original.updatedAt * 1000)}>
            {changedTime(original.updatedAt)}
          </span>
        ),
        size: 170,
      },
      {
        id: "actions",
        enableSorting: false,
        header: () => (
          <span className="block text-right">{t("values.actions")}</span>
        ),
        cell: ({ row: { original } }) => {
          const label = (key: TranslationKey) =>
            fill(t(key), { name: original.name });
          // The versions are only a read: the clock stays open even for who
          // may not write, so nobody wonders whether the secret has more.
          const readOnly = !mutable ? t("secrets.reasonReadOnly") : "";
          return (
            <div className="flex justify-end gap-1">
              {mutable ? (
                <Button
                  aria-label={label("values.edit.accessible")}
                  onClick={() => setEditing(original)}
                  size="icon-sm"
                  title={label("values.edit.accessible")}
                  variant="ghost"
                >
                  <ArrowLeftRightIcon />
                </Button>
              ) : (
                <ReasonedButton
                  aria-label={label("values.edit.accessible")}
                  reason={readOnly}
                  size="icon-sm"
                  variant="ghost"
                >
                  <ArrowLeftRightIcon />
                </ReasonedButton>
              )}
              <Button
                aria-label={fill(t("secrets.versions.accessible"), {
                  name: original.name,
                })}
                onClick={() => setSeeing(original)}
                size="icon-sm"
                title={fill(t("secrets.versions.accessible"), {
                  name: original.name,
                })}
                variant="ghost"
              >
                <HistoryIcon />
              </Button>
              {mutable ? (
                <Button
                  aria-label={label("values.delete.accessible")}
                  onClick={() => setDeleting(original)}
                  size="icon-sm"
                  title={label("values.delete.accessible")}
                  variant="ghost"
                >
                  <Trash2Icon />
                </Button>
              ) : (
                <ReasonedButton
                  aria-label={label("values.delete.accessible")}
                  reason={readOnly}
                  size="icon-sm"
                  variant="ghost"
                >
                  <Trash2Icon />
                </ReasonedButton>
              )}
            </div>
          );
        },
        size: 120,
      },
    ],
    [changedTime, locale, mutable, t],
  );
  const filtered = React.useMemo(() => {
    const term = search.trim().toLowerCase();
    return secrets.filter(({ name }) => name.toLowerCase().includes(term));
  }, [search, query.data]);
  const { table } = useDataTable<AppSecret>({
    columns,
    data: filtered,
    initialState: { pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE } },
  });
  const edited = editing === "new" ? undefined : editing;
  return (
    <Card className="gap-0 py-0">
      <CardHeader className="items-center border-b py-3">
        <CardTitle className="text-sm">{t("secrets.tab")}</CardTitle>
        <CardDescription className="col-start-1">
          {t("secrets.card.note")}
        </CardDescription>
        <CardAction className="flex items-center gap-2">
          {/* The search only earns its place once the list is long. */}
          {secrets.length > 10 && (
            <Input
              aria-label={t("values.search")}
              className="max-w-xs"
              onChange={(event) => {
                setSearch(event.target.value);
                table.setPageIndex(0);
              }}
              placeholder={t("values.search")}
              value={search}
            />
          )}
          {mutable && query.data && (
            <Button onClick={() => setEditing("new")} variant="outline">
              <PlusIcon />
              {t("secrets.new")}
            </Button>
          )}
        </CardAction>
      </CardHeader>
      <CardContent className={TABLE_CARD_CONTENT}>
        <p className="text-sm empty:hidden" role="status">
          {query.loading ? t("secrets.loading") : notice}
        </p>
        <FailedRead
          message={(error) =>
            fill(t("secrets.loadError"), { reason: error.message })
          }
          query={query}
        />
        {query.data && (
          <DataGrid
            elasticColumnId="name"
            emptyText={t(search.trim() ? "values.noResults" : "secrets.none")}
            fixedLayout
            table={table}
          />
        )}
      </CardContent>
      {editing && (
        <ValueDialog<Changed>
          canRecycle={canRecycle}
          description={t("secrets.dialog.description")}
          key={edited?.name ?? ""}
          masked
          name={edited?.name}
          nameProblem={(name) =>
            !isSecretName(name)
              ? t("secrets.name.invalid")
              : secrets.some((it) => it.name === name)
                ? t("values.name.taken")
                : undefined
          }
          onClose={() => {
            setEditing(undefined);
            // A write whose answer was lost may have happened.
            refresh();
          }}
          onSaved={(result) => {
            setEditing(undefined);
            changed(result);
          }}
          recycleHint={t("values.restartHint")}
          recycleLabel={t("values.applyNow")}
          required
          save={(name, value, recycle) =>
            apiJson(
              apiKey,
              `${base}/${encodeURIComponent(name)}${recycle ? "?recycle=true" : ""}`,
              {
                body: JSON.stringify({ value }),
                headers: { "content-type": "application/json" },
                method: "PUT",
              },
            )
          }
          submitLabel={edited ? t("values.change") : t("values.add")}
          title={
            edited
              ? fill(t("secrets.edit.title"), { name: edited.name })
              : t("secrets.new")
          }
        />
      )}
      {seeing && (
        <VersionsDialog
          apiKey={apiKey}
          base={base}
          canRecycle={canRecycle}
          key={seeing.name}
          mutable={mutable}
          onClose={() => setSeeing(undefined)}
          onRestored={(result) => {
            setSeeing(undefined);
            changed(result);
          }}
          secret={seeing}
        />
      )}
      {deleting && (
        <ConfirmDialog
          action={() =>
            apiJson(apiKey, `${base}/${encodeURIComponent(deleting.name)}`, {
              method: "DELETE",
            })
          }
          cancelLabel={t("values.cancel")}
          confirmLabel={t("secrets.delete")}
          description={t("secrets.delete.description")}
          key={deleting.name}
          onClose={() => setDeleting(undefined)}
          onDone={() => {
            setNotice(fill(t("secrets.deleted"), { name: deleting.name }));
            refresh();
          }}
          title={fill(t("values.delete.accessible"), { name: deleting.name })}
        />
      )}
    </Card>
  );
}

/**
 * The versions of one secret, newest first: an earlier value in use again,
 * without anybody knowing it. It opens also for who may not write and with
 * one version only: the buttons are then off with the reason.
 */
function VersionsDialog({
  apiKey,
  base,
  canRecycle,
  onClose,
  onRestored,
  secret,
  mutable,
}: {
  apiKey: string;
  base: string;
  canRecycle: boolean;
  mutable: boolean;
  onClose(): void;
  onRestored(result: Changed): void;
  secret: AppSecret;
}) {
  const { locale, t } = useI18n();
  const today = t("format.today");
  const yesterday = t("format.yesterday");
  const id = React.useId();
  const [recycle, setRecycle] = React.useState(false);
  const restore = useMutation({
    // What the dialog chose does not stay in memory after it closes.
    gcTime: 0,
    mutationFn: (version: number) =>
      apiJson<Changed>(
        apiKey,
        `${base}/${encodeURIComponent(secret.name)}/restore?${new URLSearchParams({
          version: String(version),
          ...(recycle && { recycle: "true" }),
        })}`,
        { method: "POST" },
      ),
    onSuccess: onRestored,
  });
  // Newest first: the number only grows, so the last written is the highest.
  const ordered = [...secret.versions].sort((a, b) => b.version - a.version);
  return (
    <Dialog onOpenChange={(open) => !open && !restore.isPending && onClose()} open>
      <DialogContent closeLabel={t("dialog.close")}>
        <DialogHeader>
          <DialogTitle>
            {fill(t("secrets.versions.accessible"), { name: secret.name })}
          </DialogTitle>
          <DialogDescription>{t("secrets.versions.description")}</DialogDescription>
        </DialogHeader>
        <ul className="max-h-72 divide-y overflow-y-auto rounded-lg border">
          {ordered.map((it) => (
            <li
              className="flex items-center justify-between gap-3 px-3 py-2 text-sm"
              key={it.version}
            >
              <span className="grid" id={`${id}-${it.version}`}>
                <span className="font-medium">
                  {t("secrets.version")} {it.version}
                </span>
                <span
                  className="text-xs text-muted-foreground"
                  title={formatFull(locale, it.createdAt * 1000)}
                >
                  {formatWhen(locale, it.createdAt * 1000, { today, yesterday })}
                </span>
              </span>
              {it.version === secret.version ? (
                <Badge variant="secondary">{t("secrets.inUse")}</Badge>
              ) : mutable ? (
                <Button
                  aria-describedby={`${id}-${it.version}`}
                  disabled={restore.isPending}
                  onClick={() => restore.mutate(it.version)}
                  size="sm"
                  variant="outline"
                >
                  {t("secrets.useThis")}
                </Button>
              ) : (
                <ReasonedButton
                  reason={t("secrets.reasonReadOnly")}
                  size="sm"
                  variant="outline"
                >
                  {t("secrets.useThis")}
                </ReasonedButton>
              )}
            </li>
          ))}
        </ul>
        {canRecycle && (
          <RecycleChoice
            checked={recycle}
            disabled={restore.isPending}
            hint={t("values.restartHint")}
            label={t("values.applyNow")}
            onChange={setRecycle}
          />
        )}
        <ActionError error={restore.error}>{restore.error?.message}</ActionError>
        <DialogFooter>
          <Button disabled={restore.isPending} onClick={onClose} variant="outline">
            {t("dialog.close")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
