import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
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
  PencilIcon,
  PlusIcon,
  RotateCcwIcon,
  Trash2Icon,
} from "@edger/ui/icons/lucide";
import * as React from "react";

import { apiJson } from "../lib/api";
import { fill, type TranslationKey, useI18n } from "../lib/i18n";
import { useLiveQuery } from "../lib/live-query";
import { ConfirmDialog } from "./confirm-dialog";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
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

/** The secrets of an app, which all of its versions share. */
export function WorkerSecrets({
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
  const [restoring, setRestoring] = React.useState<AppSecret>();
  const [deleting, setDeleting] = React.useState<AppSecret>();
  const [notice, setNotice] = React.useState("");
  const refresh = () => void queryClient.invalidateQueries({ queryKey });
  const time = React.useCallback(
    (seconds: number) => new Date(seconds * 1000).toLocaleString(locale),
    [locale],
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
        accessorKey: "version",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("secrets.version")} />
        ),
        size: 100,
      },
      ...(["createdAt", "updatedAt"] as const).map(
        (field): DataTableColumnDef<AppSecret> => ({
          accessorKey: field,
          header: ({ column }) => (
            <DataGridColumnHeader
              column={column}
              label={t(`secrets.${field}`)}
            />
          ),
          cell: ({ row }) => (
            <span className="block truncate text-sm text-muted-foreground">
              {time(row.original[field])}
            </span>
          ),
          size: 210,
        }),
      ),
      {
        id: "actions",
        enableSorting: false,
        header: () => (
          <span className="block text-right">{t("values.actions")}</span>
        ),
        cell: ({ row: { original } }) => {
          const label = (key: TranslationKey) =>
            fill(t(key), { name: original.name });
          // EDG-227: the actions of every visible row stay on the row,
          // disabled with the true reason when they cannot be done. The
          // permission comes first: the server would refuse on it before it
          // ever looked at the secret's versions.
          const readOnly = !mutable ? t("secrets.reasonReadOnly") : "";
          const restorable = mutable && original.versions.length > 1;
          const restoreReason =
            readOnly || t("secrets.reasonRestoreSingle");
          return (
            <div className="flex justify-end gap-1">
              {restorable ? (
                <Button
                  aria-label={label("secrets.restore.accessible")}
                  onClick={() => setRestoring(original)}
                  size="icon-sm"
                  title={label("secrets.restore.accessible")}
                  variant="ghost"
                >
                  <RotateCcwIcon />
                </Button>
              ) : (
                <ReasonedButton
                  aria-label={label("secrets.restore.accessible")}
                  reason={restoreReason}
                  size="icon-sm"
                  variant="ghost"
                >
                  <RotateCcwIcon />
                </ReasonedButton>
              )}
              {mutable ? (
                <Button
                  aria-label={label("values.edit.accessible")}
                  onClick={() => setEditing(original)}
                  size="icon-sm"
                  title={label("values.edit.accessible")}
                  variant="ghost"
                >
                  <PencilIcon />
                </Button>
              ) : (
                <ReasonedButton
                  aria-label={label("values.edit.accessible")}
                  reason={readOnly}
                  size="icon-sm"
                  variant="ghost"
                >
                  <PencilIcon />
                </ReasonedButton>
              )}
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
    [mutable, t, time],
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
    <div className="space-y-4">
      <p className="max-w-3xl text-sm text-muted-foreground">
        {t("secrets.lead")}
      </p>
      <div className="flex flex-wrap items-center gap-2">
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
        {mutable && query.data && (
          <Button className="ml-auto" onClick={() => setEditing("new")}>
            <PlusIcon />
            {t("secrets.new")}
          </Button>
        )}
      </div>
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
          recycleLabel={t("secrets.recycle")}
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
          title={
            edited
              ? fill(t("secrets.edit.title"), { name: edited.name })
              : t("secrets.new")
          }
        />
      )}
      {restoring && (
        <RestoreDialog
          apiKey={apiKey}
          base={base}
          canRecycle={canRecycle}
          key={restoring.name}
          onClose={() => setRestoring(undefined)}
          onRestored={(result) => {
            setRestoring(undefined);
            changed(result);
          }}
          secret={restoring}
          time={time}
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
          confirmLabel={t("values.delete")}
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
    </div>
  );
}

/** An earlier value in use again, without anybody knowing it. */
function RestoreDialog({
  apiKey,
  base,
  canRecycle,
  onClose,
  onRestored,
  secret,
  time,
}: {
  apiKey: string;
  base: string;
  canRecycle: boolean;
  onClose(): void;
  onRestored(result: Changed): void;
  secret: AppSecret;
  time(seconds: number): string;
}) {
  const { t } = useI18n();
  const earlier = secret.versions.filter((it) => it.version !== secret.version);
  const [version, setVersion] = React.useState(earlier[0]?.version);
  const [recycle, setRecycle] = React.useState(false);
  const restore = useMutation({
    mutationFn: () =>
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
  return (
    <Dialog onOpenChange={(open) => !open && !restore.isPending && onClose()} open>
      <DialogContent closeLabel={t("dialog.close")}>
        <DialogHeader>
          <DialogTitle>
            {fill(t("secrets.restore.accessible"), { name: secret.name })}
          </DialogTitle>
          <DialogDescription>
            {fill(t("secrets.restore.description"), { version: secret.version })}
          </DialogDescription>
        </DialogHeader>
        <fieldset
          className="grid max-h-60 gap-2 overflow-y-auto"
          disabled={restore.isPending}
        >
          <legend className="mb-1.5 text-sm font-medium">
            {t("secrets.version")}
          </legend>
          {earlier.map((it) => (
            <label className="flex items-center gap-2 text-sm" key={it.version}>
              <input
                checked={it.version === version}
                className="size-4 accent-primary"
                name="version"
                onChange={() => setVersion(it.version)}
                type="radio"
              />
              <span>{it.version}</span>
              <span className="text-muted-foreground">{time(it.createdAt)}</span>
            </label>
          ))}
        </fieldset>
        {canRecycle && (
          <RecycleChoice
            checked={recycle}
            disabled={restore.isPending}
            label={t("secrets.recycle")}
            onChange={setRecycle}
          />
        )}
        <ActionError error={restore.error}>{restore.error?.message}</ActionError>
        <DialogFooter>
          <Button disabled={restore.isPending} onClick={onClose} variant="outline">
            {t("values.cancel")}
          </Button>
          <Button disabled={restore.isPending} onClick={() => restore.mutate()}>
            {t("secrets.restore")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
