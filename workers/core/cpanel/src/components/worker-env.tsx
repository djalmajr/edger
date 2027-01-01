import { useQueryClient } from "@tanstack/react-query";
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
import type { Target } from "../lib/route";
import { ConfirmDialog } from "./confirm-dialog";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  TABLE_CARD_CONTENT,
  useDataTable,
  type DataTableColumnDef,
} from "./data-table";
import { FailedRead } from "./live-state";
import { ReasonedButton } from "./reasoned-button";
import { ValueDialog } from "./value-dialog";

export type EnvVariable = {
  inPackage: boolean;
  name: string;
  source: "file" | "manifest" | "operator";
  /** `null` for one of the package that somebody took away. */
  value: string | null;
};
type Changed = { recycled?: number; variable: string };

const SOURCES: Record<EnvVariable["source"], TranslationKey> = {
  file: "env.source.file",
  manifest: "env.source.manifest",
  operator: "env.source.operator",
};

/** The rule of the server (`validate_env_name`), which has the last word. */
export function isEnvName(name: string): boolean {
  return (
    /^[A-Za-z_][A-Za-z0-9_]{0,127}$/.test(name) &&
    !/^(edger_|ld_|dyld_)/i.test(name) &&
    !/^(gconv_path|glibc_tunables|node_v8_coverage)$/i.test(name) &&
    !/^deno_(?!(auth_tokens|deployment_id|env|kv_access_token|region)$)/i.test(name)
  );
}

/**
 * The variables of one version of an app: the Environment tab of a version,
 * or the Variables card of the app's Data and secrets tab (EDG-221). The
 * card variant carries its own chrome and says which version it shows; the
 * page variant keeps the layout of the version screen.
 */
export function WorkerEnv({
  apiKey,
  canRecycle,
  mutable,
  note,
  target,
  variant = "page",
}: {
  apiKey: string;
  canRecycle: boolean;
  mutable: boolean;
  /** The card note naming the version the variables are of. */
  note?: string;
  target: Target;
  variant?: "card" | "page";
}) {
  const { t } = useI18n();
  const queryClient = useQueryClient();
  const base = `/api/admin/workers/${encodeURIComponent(target.name)}/env`;
  const queryKey = ["cpanel", "env", apiKey, target];
  const query = useLiveQuery({
    queryFn: () =>
      apiJson<{ variables: EnvVariable[] }>(
        apiKey,
        `${base}?${new URLSearchParams({ version: target.version })}`,
      ),
    queryKey,
  });
  const variables = query.data?.variables ?? [];
  const [search, setSearch] = React.useState("");
  const [editing, setEditing] = React.useState<EnvVariable | "new">();
  const [asking, setAsking] = React.useState<{
    action: "remove" | "restore";
    variable: EnvVariable;
  }>();
  const [notice, setNotice] = React.useState("");

  function changed(result: Changed) {
    setNotice(
      fill(
        t(result.recycled === undefined ? "env.changed" : "env.changedNow"),
        { name: result.variable },
      ),
    );
    void queryClient.invalidateQueries({ queryKey });
  }
  function change(method: string, name: string, more: string, init?: RequestInit) {
    const query = new URLSearchParams({ version: target.version });
    if (more) query.set("recycle", more);
    return apiJson<Changed>(
      apiKey,
      `${base}/${encodeURIComponent(name)}${method === "POST" ? "/restore" : ""}?${query}`,
      { ...init, method },
    );
  }

  const columns = React.useMemo<DataTableColumnDef<EnvVariable>[]>(
    () => [
      {
        accessorKey: "name",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("values.name")} />
        ),
        cell: ({ row }) => (
          <span
            className="block truncate font-mono text-xs"
            title={row.original.name}
          >
            {row.original.name}
          </span>
        ),
        size: 150,
      },
      {
        accessorKey: "value",
        enableSorting: false,
        header: () => t("values.value"),
        cell: ({ row: { original } }) =>
          original.value ? (
            <span
              className="block truncate font-mono text-xs"
              title={original.value}
            >
              {original.value}
            </span>
          ) : (
            <span className="text-sm text-muted-foreground">
              {t(original.value === null ? "env.removed" : "env.empty")}
            </span>
          ),
        size: 150,
      },
      {
        accessorKey: "source",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("env.source")} />
        ),
        cell: ({ row }) => (
          <Badge variant="secondary">{t(SOURCES[row.original.source])}</Badge>
        ),
        size: 115,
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
          // EDG-227: an action that cannot be done from this row stays as a
          // disabled icon with the true reason, never an empty cell. The
          // permission comes first: the server would refuse on it before it
          // ever looked at the row's data.
          const readOnly = !mutable ? t("env.reasonReadOnly") : "";
          const restorable =
            mutable && original.source === "operator" && original.inPackage;
          const restoreReason =
            readOnly ||
            (original.source !== "operator"
              ? t("env.reasonRestorePackage")
              : t("env.reasonRestoreNoPackage"));
          const removeReason = readOnly || t("env.reasonRemoveGone");
          const removable = mutable && original.value !== null;
          return (
            <div className="flex justify-end gap-1">
              {restorable ? (
                <Button
                  aria-label={label("env.restore.accessible")}
                  onClick={() =>
                    setAsking({ action: "restore", variable: original })
                  }
                  size="icon-sm"
                  title={label("env.restore.accessible")}
                  variant="ghost"
                >
                  <RotateCcwIcon />
                </Button>
              ) : (
                <ReasonedButton
                  aria-label={label("env.restore.accessible")}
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
              {removable ? (
                <Button
                  aria-label={label("values.delete.accessible")}
                  onClick={() =>
                    setAsking({ action: "remove", variable: original })
                  }
                  size="icon-sm"
                  title={label("values.delete.accessible")}
                  variant="ghost"
                >
                  <Trash2Icon />
                </Button>
              ) : (
                <ReasonedButton
                  aria-label={label("values.delete.accessible")}
                  reason={removeReason}
                  size="icon-sm"
                  variant="ghost"
                >
                  <Trash2Icon />
                </ReasonedButton>
              )}
            </div>
          );
        },
        size: 116,
      },
    ],
    [mutable, t],
  );
  const filtered = React.useMemo(() => {
    const term = search.trim().toLowerCase();
    return variables.filter(({ name }) => name.toLowerCase().includes(term));
  }, [search, query.data]);
  const { table } = useDataTable<EnvVariable>({
    columns,
    data: filtered,
    initialState: { pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE } },
  });
  const edited = editing === "new" ? undefined : editing;
  // The card only shows the search once the list is long enough to need it.
  const showSearch = variant === "page" || variables.length > 10;
  const searchField = showSearch && (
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
  );
  const addButton = mutable && (
    <Button
      className="ml-auto"
      onClick={() => setEditing("new")}
      variant={variant === "card" ? "outline" : "default"}
    >
      <PlusIcon />
      {t("env.new")}
    </Button>
  );
  const body = (
    <>
      <p className="text-sm empty:hidden" role="status">
        {query.loading ? t("env.loading") : notice}
      </p>
      <FailedRead
        message={(error) =>
          fill(t("env.loadError"), { reason: error.message })
        }
        query={query}
      />
      {query.data && (
        <DataGrid
          elasticColumnIds={["name", "value"]}
          emptyText={t(search.trim() ? "values.noResults" : "env.none")}
          fixedLayout
          table={table}
        />
      )}
    </>
  );
  const dialogs = (
    <>
      {editing && (
        <ValueDialog<Changed>
          canRecycle={canRecycle}
          description={t("env.dialog.description")}
          initialValue={edited?.value ?? ""}
          key={edited?.name ?? ""}
          name={edited?.name}
          nameProblem={(name) =>
            !isEnvName(name)
              ? t("env.name.invalid")
              : variables.some((it) => it.name === name)
                ? t("values.name.taken")
                : undefined
          }
          onClose={() => setEditing(undefined)}
          onSaved={(result) => {
            setEditing(undefined);
            changed(result);
          }}
          recycleHint={t("values.restartHint")}
          recycleLabel={t("values.applyNow")}
          save={(name, value, recycle) =>
            change("PUT", name, recycle ? "true" : "", {
              body: JSON.stringify({ value }),
              headers: { "content-type": "application/json" },
            })
          }
          submitLabel={edited ? undefined : t("values.add")}
          title={
            edited ? fill(t("env.edit.title"), { name: edited.name }) : t("env.new")
          }
        />
      )}
      {asking && (
        <ConfirmDialog
          action={() =>
            change(
              asking.action === "remove" ? "DELETE" : "POST",
              asking.variable.name,
              "",
            )
          }
          cancelLabel={t("values.cancel")}
          confirmLabel={t(
            asking.action === "remove" ? "values.delete" : "env.restore",
          )}
          description={t(
            asking.action === "restore"
              ? "env.restore.description"
              : asking.variable.inPackage
                ? "env.delete.fromPackage"
                : "env.delete.description",
          )}
          key={`${asking.action} ${asking.variable.name}`}
          onClose={() => setAsking(undefined)}
          onDone={changed}
          title={fill(
            t(
              asking.action === "remove"
                ? "values.delete.accessible"
                : "env.restore.accessible",
            ),
            { name: asking.variable.name },
          )}
        />
      )}
    </>
  );
  if (variant === "card") {
    return (
      <Card className="gap-0 py-0">
        <CardHeader className="items-center border-b py-3">
          <CardTitle className="text-sm">{t("data.cardVariables")}</CardTitle>
          {(searchField || addButton) && (
            <CardAction className="flex items-center gap-2">
              {searchField}
              {addButton}
            </CardAction>
          )}
          {note && (
            <CardDescription className="col-start-1">
              {note}
            </CardDescription>
          )}
        </CardHeader>
        <CardContent className={TABLE_CARD_CONTENT}>
          {body}
        </CardContent>
        {dialogs}
      </Card>
    );
  }
  return (
    <div className="space-y-4">
      <p className="max-w-3xl text-sm text-muted-foreground">{t("env.lead")}</p>
      <div className="flex flex-wrap items-center gap-2">
        {searchField}
        {addButton}
      </div>
      {body}
      {dialogs}
    </div>
  );
}
