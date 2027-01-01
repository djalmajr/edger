import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { ColumnVisibilityState } from "@tanstack/react-table";
import { Badge } from "@edger/ui/components/ui/badge";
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
import { Label } from "@edger/ui/components/ui/label";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@edger/ui/components/ui/tooltip";
import {
  CheckIcon,
  CopyIcon,
  PencilIcon,
  PlusIcon,
  RefreshCwIcon,
  Trash2Icon,
} from "@edger/ui/icons/lucide";
import * as React from "react";
import {
  ColumnVisibilityMenu,
  columnVisibilityStorageKey,
  useColumnVisibility,
} from "./column-visibility";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  useDataTable,
  type DataTableColumnDef,
} from "./data-table";
import { ConfirmDialog } from "./confirm-dialog";
import { EditKeyDialog } from "./edit-key-dialog";
import { ActionError, FailedRead, MissingPermission, useForgetRefusal } from "./live-state";
import { PermissionBadges } from "./permission-badges";
import { RateLimitFields } from "./rate-limit-fields";
import { ReasonedButton } from "./reasoned-button";
import { RotateKeyDialog } from "./rotate-key-dialog";
import { ScopeError } from "./scope-error";
import {
  apiJson,
  canManageKeys,
  PERMISSION_CATALOG,
  UnreadableAnswerError,
  type ApiKey,
  type CreatedKey,
  type CreateKeyRequest,
  type Principal,
} from "../lib/api";
import { useI18n } from "../lib/i18n";
import { useLiveQuery } from "../lib/live-query";
import { captureFocus, restoreFocus, type FocusTarget } from "../lib/return-focus";
import { NO_RATE_LIMIT, readRateLimit } from "../lib/rate-limit";
import { csv, scopeProblem } from "../lib/scope";

// A gestão segue o padrão tenancit/Studio: escopos por checkbox, o segredo
// aparece UMA vez na criação, revogação é terminal e o delete só existe para
// key já revogada. O servidor aplica a anti-escalada (subconjunto do criador)
// — a UI só desabilita o que o principal visivelmente não pode conceder.

function formatEpoch(seconds: number | null | undefined, locale: string) {
  if (!seconds) return "—";
  return new Date(seconds * 1000).toLocaleString(locale);
}

type KeyStatus = "revoked" | "expired" | "active";

function keyStatus(key: ApiKey): KeyStatus {
  if (key.revokedAt) return "revoked";
  if (key.expiresAt && key.expiresAt * 1000 < Date.now()) return "expired";
  return "active";
}

// Sem lista e lista vazia são regras diferentes no servidor, então a célula
// nunca mostra as duas do mesmo jeito.
function hostsLabel(key: ApiKey, t: ReturnType<typeof useI18n>["t"]) {
  if (!key.hosts) return t("keys.hosts.absent");
  return key.hosts.length ? key.hosts.join(", ") : t("keys.hosts.empty");
}

const EXPIRY_CHOICES = [
  { days: 0, key: "keys.create.never" },
  { days: 30, key: "keys.create.days30" },
  { days: 90, key: "keys.create.days90" },
  { days: 365, key: "keys.create.days365" },
] as const;

// Columns the user can hide from the view menu; the actions column is always
// present. The ids mirror the column definitions below.
const HIDEABLE_KEY_COLUMNS = [
  "name",
  "keyPrefix",
  "permissions",
  "workers",
  "hosts",
  "status",
  "rateLimit",
  "lastUsedAt",
  "expiresAt",
] as const;
const DEFAULT_KEY_COLUMN_VISIBILITY: ColumnVisibilityState = {
  permissions: false,
  rateLimit: false,
};

export function ApiKeys({
  apiKey,
  onRefresh,
  principal,
  renderPageAction,
}: {
  apiKey: string;
  onRefresh?: () => void | Promise<void>;
  principal: Principal;
  renderPageAction?: (action: React.ReactNode) => React.ReactNode;
}) {
  const { locale, t } = useI18n();
  const queryClient = useQueryClient();
  const manageable = canManageKeys(principal);
  const listKeys = () =>
    apiJson<{ keys?: ApiKey[] } | null>(apiKey, "/api/admin/keys").then(
      (data) => {
        // An empty list would say that a key is gone.
        if (!Array.isArray(data?.keys)) throw new UnreadableAnswerError();
        return data.keys;
      },
    );
  const keysQuery = useLiveQuery({
    queryKey: ["cpanel", "keys", apiKey],
    queryFn: listKeys,
    enabled: manageable,
  });

  const [createOpen, setCreateOpen] = React.useState(false);
  const [revealed, setRevealed] = React.useState<CreatedKey | null>(null);
  const [confirmDelete, setConfirmDelete] = React.useState<ApiKey | null>(null);
  const [editingKey, setEditingKey] = React.useState<ApiKey | null>(null);
  const [rotatingKey, setRotatingKey] = React.useState<ApiKey | null>(null);
  const returnFocusRef = React.useRef<FocusTarget | null>(null);
  const openEdit = (key: ApiKey, trigger: HTMLElement) => {
    returnFocusRef.current = captureFocus(trigger);
    setEditingKey(key);
  };
  const closeEdit = () => {
    setEditingKey(null);
    restoreFocus(returnFocusRef.current);
    returnFocusRef.current = null;
  };
  const [search, setSearch] = React.useState("");

  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: ["cpanel", "keys"] });

  // Uma ação só na UI: deletar revoga primeiro (o servidor exige — revoke é
  // terminal e delete só remove key revogada) e então remove o registro. O
  // revoke isolado continua existindo na API/MCP para quem quer matar a
  // credencial mantendo a linha de auditoria.
  async function remove(key: ApiKey) {
    let known = key;
    try {
      if (!key.revokedAt) {
        await apiJson(apiKey, `/api/admin/keys/${key.id}/revoke`, {
          method: "POST",
        });
        known = { ...key, revokedAt: Math.floor(Date.now() / 1000) };
      }
      await apiJson(apiKey, `/api/admin/keys/${key.id}`, { method: "DELETE" });
    } catch (reason) {
      // Only the list says what the failed request left: it may have been
      // done without its answer, or stopped after the revocation.
      const keys = await listKeys().catch(() => undefined);
      const left = keys?.find(({ id }) => id === key.id);
      if (keys && !left) return;
      if (left) known = left;
      setConfirmDelete(known);
      void invalidate();
      throw new Error(
        t(
          // Neither state goes back, so the last one known is enough.
          keyStatus(known) !== "active"
            ? left
              ? "keys.delete.stopped"
              : "keys.delete.unconfirmed"
            : left
              ? "keys.delete.stillWorks"
              : "keys.delete.unknown",
        )
          .replace("{name}", () => key.name)
          .replace("{reason}", () =>
            reason instanceof Error ? reason.message : String(reason),
          ),
      );
    }
  }

  const columns = React.useMemo<DataTableColumnDef<ApiKey>[]>(
    () => [
      {
        accessorKey: "name",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.name")} />
        ),
        cell: ({ row }) => (
          <span className="block truncate" title={row.original.name}>
            {row.original.name}
          </span>
        ),
        size: 140,
      },
      {
        accessorKey: "keyPrefix",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.key")} />
        ),
        cell: ({ row }) => (
          <code className="block truncate text-xs" title={row.original.keyPrefix}>
            {row.original.keyPrefix}…
          </code>
        ),
        size: 124,
      },
      {
        accessorFn: (key) => key.permissions.join(", "),
        id: "permissions",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.permissions")} />
        ),
        cell: ({ row }) => (
          <PermissionBadges permissions={row.original.permissions} />
        ),
        size: 256,
      },
      {
        accessorFn: (key) => key.workers.join(", "),
        id: "workers",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.workers")} />
        ),
        cell: ({ row }) => {
          const workers = row.original.workers.join(", ");
          return (
            <code className="block truncate text-xs" title={workers}>
              {workers}
            </code>
          );
        },
        size: 124,
      },
      {
        accessorFn: (key) => hostsLabel(key, t),
        id: "hosts",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.hosts")} />
        ),
        cell: ({ row }) => {
          const hosts = hostsLabel(row.original, t);
          return row.original.hosts?.length ? (
            <code className="block truncate text-xs" title={hosts}>
              {hosts}
            </code>
          ) : (
            <span
              className="block truncate text-xs text-muted-foreground"
              title={hosts}
            >
              {hosts}
            </span>
          );
        },
        size: 124,
      },
      {
        accessorFn: keyStatus,
        id: "status",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.status")} />
        ),
        cell: ({ row }) => {
          const status = keyStatus(row.original);
          const until = row.original.previousValidUntil;
          const previous =
            status === "active" && until && until * 1000 > Date.now()
              ? t("keys.rotate.previous").replace("{date}", () =>
                  formatEpoch(until, locale),
                )
              : null;
          return (
            <div className="space-y-0.5">
              <Badge variant={status === "active" ? "default" : "outline"}>
                {status === "active"
                  ? t("keys.active")
                  : status === "revoked"
                    ? t("keys.revoked")
                    : t("keys.expired")}
              </Badge>
              {previous && (
                <span
                  className="block truncate text-xs text-muted-foreground"
                  title={previous}
                >
                  {previous}
                </span>
              )}
            </div>
          );
        },
        size: 96,
      },
      {
        accessorFn: (key) => key.rateLimit?.perMinute ?? Infinity,
        id: "rateLimit",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.rate.column")} />
        ),
        cell: ({ row }) => {
          const limit = row.original.rateLimit;
          const value = limit
            ? t("keys.rate.value")
                .replace("{perMinute}", String(limit.perMinute))
                .replace("{burst}", String(limit.burst))
            : t("keys.rate.none");
          return (
            <span className="block truncate text-xs text-muted-foreground" title={value}>
              {value}
            </span>
          );
        },
        size: 150,
      },
      {
        accessorKey: "lastUsedAt",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.lastUsed")} />
        ),
        cell: ({ row }) => {
          const value = formatEpoch(row.original.lastUsedAt, locale);
          return (
            <span className="block truncate text-xs text-muted-foreground" title={value}>
              {value}
            </span>
          );
        },
        size: 154,
      },
      {
        accessorKey: "expiresAt",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("keys.expires")} />
        ),
        cell: ({ row }) => {
          const value = formatEpoch(row.original.expiresAt, locale);
          return (
            <span className="block truncate text-xs text-muted-foreground" title={value}>
              {value}
            </span>
          );
        },
        size: 154,
      },
      {
        id: "actions",
        enableSorting: false,
        header: () => (
          <span className="block text-right">{t("keys.actions")}</span>
        ),
        cell: ({ row }) => {
          const key = row.original;
          const status = keyStatus(key);
          return (
            <div className="flex min-w-20 justify-end gap-1">
              {status === "revoked" ? (
                <ReasonedButton
                  aria-label={t("keys.editKey").replace("{name}", key.name)}
                  reason={t("keys.reasonRevoked")}
                  size="icon"
                  variant="ghost"
                >
                  <PencilIcon />
                </ReasonedButton>
              ) : (
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        aria-label={t("keys.editKey").replace(
                          "{name}",
                          key.name,
                        )}
                        onClick={(event) => openEdit(key, event.currentTarget)}
                        size="icon"
                        variant="ghost"
                      />
                    }
                  >
                    <PencilIcon />
                  </TooltipTrigger>
                  <TooltipContent>{t("keys.edit.title")}</TooltipContent>
                </Tooltip>
              )}
              {status === "active" ? (
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        aria-label={t("keys.rotate.accessible").replace(
                          "{name}",
                          () => key.name,
                        )}
                        onClick={() => setRotatingKey(key)}
                        size="icon"
                        variant="ghost"
                      />
                    }
                  >
                    <RefreshCwIcon />
                  </TooltipTrigger>
                  <TooltipContent>{t("keys.rotate.title")}</TooltipContent>
                </Tooltip>
              ) : (
                <ReasonedButton
                  aria-label={t("keys.rotate.accessible").replace(
                    "{name}",
                    () => key.name,
                  )}
                  reason={
                    status === "expired"
                      ? t("keys.reasonExpired")
                      : t("keys.reasonRevoked")
                  }
                  size="icon"
                  variant="ghost"
                >
                  <RefreshCwIcon />
                </ReasonedButton>
              )}
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      aria-label={t("keys.deleteAccessible").replace(
                        "{name}",
                        key.name,
                      )}
                      onClick={() => setConfirmDelete(key)}
                      size="icon"
                      variant="ghost"
                    />
                  }
                >
                  <Trash2Icon />
                </TooltipTrigger>
                <TooltipContent>{t("keys.deleteTooltip")}</TooltipContent>
              </Tooltip>
            </div>
          );
        },
        size: 112,
      },
    ],
    [locale, t],
  );

  const { columnVisibility, onColumnVisibilityChange } = useColumnVisibility({
    columnIds: HIDEABLE_KEY_COLUMNS,
    defaultVisibility: DEFAULT_KEY_COLUMN_VISIBILITY,
    storageKey: columnVisibilityStorageKey("keys"),
  });
  const visibilityColumns = React.useMemo(
    () => [
      { id: "name", label: t("keys.name") },
      { id: "keyPrefix", label: t("keys.key") },
      { id: "permissions", label: t("keys.permissions") },
      { id: "workers", label: t("keys.workers") },
      { id: "hosts", label: t("keys.hosts") },
      { id: "status", label: t("keys.status") },
      { id: "lastUsedAt", label: t("keys.lastUsed") },
      { id: "expiresAt", label: t("keys.expires") },
    ],
    [t],
  );

  // Local, case-insensitive filter over the visible key fields (name, key
  // prefix, namespaces, workers, hosts); the secret itself is never searched or
  // displayed. An empty term (or only whitespace) shows every key.
  const filteredKeys = React.useMemo(() => {
    const term = search.trim().toLowerCase();
    const keys = keysQuery.data ?? [];
    if (!term) return keys;
    return keys.filter((key) =>
      [
        key.name,
        key.keyPrefix,
        key.namespaces.join(", "),
        key.workers.join(", "),
        (key.hosts ?? []).join(", "),
      ].some((field) => field.toLowerCase().includes(term)),
    );
  }, [keysQuery.data, search]);

  const { table } = useDataTable<ApiKey>({
    columns,
    data: filteredKeys,
    initialState: { pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE } },
    onColumnVisibilityChange,
    state: { columnVisibility },
  });

  const pageActions = (
    <>
      <ColumnVisibilityMenu columns={visibilityColumns} table={table} />
      <Button onClick={() => setCreateOpen(true)}>
        <PlusIcon /> {t("keys.new")}
      </Button>
    </>
  );

  if (!manageable) return <MissingPermission permission="keys:manage" />;

  return (
    <div className="space-y-4">
      {renderPageAction?.(pageActions)}
      <div className="flex flex-wrap items-center gap-2">
        <Input
          aria-label={t("keys.search")}
          className="max-w-xs"
          onChange={(event) => {
            setSearch(event.target.value);
            table.setPageIndex(0);
          }}
          placeholder={t("keys.search")}
          value={search}
        />
        {!renderPageAction && (
          <div className="ml-auto flex flex-wrap items-center gap-2">
            {onRefresh && (
              <Button onClick={() => void onRefresh()} variant="outline">
                <RefreshCwIcon />
                {t("overview.refresh")}
              </Button>
            )}
            {pageActions}
          </div>
        )}
      </div>

      <FailedRead message={() => t("keys.loadError")} query={keysQuery} />
      {!keysQuery.error && (
        <DataGrid
          elasticColumnIds={["name", "keyPrefix"]}
          emptyText={
            keysQuery.loading
              ? t("keys.loading")
              : search.trim()
                ? t("keys.noResults")
                : t("keys.empty")
          }
          fixedLayout
          table={table}
        />
      )}

      <CreateKeyDialog
        apiKey={apiKey}
        onClose={() => setCreateOpen(false)}
        onCreated={(created) => {
          setCreateOpen(false);
          setRevealed(created);
          void invalidate();
        }}
        open={createOpen}
        principal={principal}
      />

      <RevealDialog created={revealed} onClose={() => setRevealed(null)} />

      {rotatingKey && (
        <RotateKeyDialog
          apiKey={apiKey}
          keyInfo={rotatingKey}
          onClose={() => setRotatingKey(null)}
          onRotated={(rotated) => {
            setRotatingKey(null);
            setRevealed(rotated);
            void invalidate();
          }}
        />
      )}

      {editingKey && (
        <EditKeyDialog
          apiKey={apiKey}
          keyInfo={editingKey}
          onClose={closeEdit}
          onSaved={() => void invalidate()}
          principal={principal}
        />
      )}

      {confirmDelete && (
        <ConfirmDialog
          action={() => remove(confirmDelete)}
          cancelLabel={t("keys.cancel")}
          confirmLabel={t("keys.delete.confirm")}
          description={t("keys.delete.description").replace(
            "{name}",
            confirmDelete.name,
          )}
          key={confirmDelete.id}
          onClose={() => setConfirmDelete(null)}
          onDone={() => void invalidate()}
          pendingLabel={t("keys.delete.pending")}
          title={t("keys.delete.title")}
        />
      )}
    </div>
  );
}

function CreateKeyDialog({
  apiKey,
  open,
  onClose,
  onCreated,
  principal,
}: {
  apiKey: string;
  open: boolean;
  onClose: () => void;
  onCreated: (created: CreatedKey) => void;
  principal: Principal;
}) {
  const { t } = useI18n();
  const [name, setName] = React.useState("");
  const [permissions, setPermissions] = React.useState<string[]>([
    "workers:read",
  ]);
  const [namespaces, setNamespaces] = React.useState("*");
  const [workers, setWorkers] = React.useState("*");
  const [hosts, setHosts] = React.useState("");
  const [expiryDays, setExpiryDays] = React.useState(0);
  const [rate, setRate] = React.useState(NO_RATE_LIMIT);
  const rateLimit = readRateLimit(rate);

  const create = useMutation({
    // The answer has a secret: the cache of the mutations drops it at once
    // when the dialog closes, and not after its five minutes.
    gcTime: 0,
    mutationFn: (request: CreateKeyRequest) =>
      apiJson<CreatedKey>(apiKey, "/api/admin/keys", {
        body: JSON.stringify(request),
        headers: { "content-type": "application/json" },
        method: "POST",
      }),
    onSuccess: (created) => {
      setName("");
      setPermissions(["workers:read"]);
      setNamespaces("*");
      setWorkers("*");
      setHosts("");
      setExpiryDays(0);
      setRate(NO_RATE_LIMIT);
      onCreated(created);
    },
  });

  useForgetRefusal(create, [name, permissions, namespaces, workers, hosts, expiryDays, rate]);
  const { reset: forgetError } = create;
  React.useEffect(() => {
    if (!open) {
      // Close always clears the form: no value outlives the dialog, whether
      // it succeeded, was cancelled, or was dismissed with Escape.
      setName("");
      setPermissions(["workers:read"]);
      setNamespaces("*");
      setWorkers("*");
      setHosts("");
      setExpiryDays(0);
      setRate(NO_RATE_LIMIT);
      forgetError();
    }
  }, [forgetError, open]);

  const creatorPermissions = principal.isRoot
    ? null
    : (principal.permissions ?? []);
  // What the creator may not grant is refused by the server.
  const namespacesProblem = scopeProblem("namespaces", namespaces, null);
  const workersProblem = scopeProblem("workers", workers, null);

  return (
    <Dialog
      onOpenChange={(next) => !next && !create.isPending && onClose()}
      open={open}
    >
      {/* O default do DialogContent é `sm:max-w-sm`, e nele o rótulo do campo
          de workers quebra em duas linhas: o input desce e desalinha do par ao
          lado. Este formulário tem duas colunas de verdade — onze permissions
          e os dois escopos —, então pede a largura maior. */}
      <DialogContent className="sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>{t("keys.create.title")}</DialogTitle>
          <DialogDescription>{t("keys.create.description")}</DialogDescription>
        </DialogHeader>
        <div className="space-y-4">
          <div className="space-y-1.5">
            <Label htmlFor="key-name">{t("keys.create.name")}</Label>
            <Input
              id="key-name"
              onChange={(event) => setName(event.target.value)}
              placeholder="studio-labdev"
              value={name}
            />
          </div>
          <fieldset className="space-y-1.5">
            <legend className="text-sm font-medium">
              {t("keys.create.permissions")}
            </legend>
            <div className="grid grid-cols-2 gap-1.5">
              {PERMISSION_CATALOG.map((permission) => {
                const grantable =
                  !creatorPermissions ||
                  creatorPermissions.includes("*") ||
                  creatorPermissions.includes(permission);
                const checked = permissions.includes(permission);
                return (
                  <label
                    className={`flex items-center gap-2 text-sm ${grantable ? "" : "opacity-40"}`}
                    key={permission}
                  >
                    <input
                      checked={checked}
                      disabled={!grantable}
                      onChange={(event) =>
                        setPermissions((current) =>
                          event.target.checked
                            ? [...current, permission]
                            : current.filter((entry) => entry !== permission),
                        )
                      }
                      type="checkbox"
                    />
                    <span>{permission}</span>
                  </label>
                );
              })}
            </div>
          </fieldset>
          {/* `items-end` mantém os dois inputs na mesma linha de base mesmo se
              um rótulo quebrar — em tela estreita a largura acima não salva. */}
          <div className="grid grid-cols-2 items-end gap-3">
            <div className="space-y-1.5">
              <Label htmlFor="key-namespaces">
                {t("keys.create.namespaces")}
              </Label>
              <Input
                aria-describedby={namespacesProblem ? "key-namespaces-error" : undefined}
                aria-invalid={namespacesProblem ? true : undefined}
                id="key-namespaces"
                onChange={(event) => setNamespaces(event.target.value)}
                placeholder="*"
                value={namespaces}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="key-workers">{t("keys.create.workers")}</Label>
              <Input
                aria-describedby={workersProblem ? "key-workers-error" : undefined}
                aria-invalid={workersProblem ? true : undefined}
                id="key-workers"
                onChange={(event) => setWorkers(event.target.value)}
                placeholder={t("keys.create.workersPlaceholder")}
                value={workers}
              />
            </div>
          </div>
          <ScopeError id="key-namespaces-error" kind="namespaces" problem={namespacesProblem} />
          <ScopeError id="key-workers-error" kind="workers" problem={workersProblem} />
          <div className="space-y-1.5">
            <Label htmlFor="key-hosts">{t("keys.create.hosts")}</Label>
            <Input
              aria-describedby="key-hosts-help"
              id="key-hosts"
              onChange={(event) => setHosts(event.target.value)}
              placeholder="app.example.com, *.example.com"
              value={hosts}
            />
            <p className="text-xs text-muted-foreground" id="key-hosts-help">
              {t("keys.create.hostsHelp")}
            </p>
          </div>
          <div className="space-y-1.5">
            <Label>{t("keys.create.expiry")}</Label>
            <div className="flex gap-1.5">
              {EXPIRY_CHOICES.map((choice) => (
                <Button
                  key={choice.days}
                  onClick={() => setExpiryDays(choice.days)}
                  size="sm"
                  type="button"
                  variant={expiryDays === choice.days ? "default" : "outline"}
                >
                  {t(choice.key)}
                </Button>
              ))}
            </div>
          </div>
          <RateLimitFields disabled={create.isPending} onChange={setRate} value={rate} />
          <ActionError error={create.error}>
            {t("keys.create.error")}
          </ActionError>
        </div>
        <DialogFooter>
          <Button
            disabled={create.isPending}
            onClick={onClose}
            variant="outline"
          >
            {t("keys.cancel")}
          </Button>
          <Button
            disabled={
              create.isPending ||
              !name.trim() ||
              permissions.length === 0 ||
              namespacesProblem !== null ||
              workersProblem !== null ||
              rateLimit === undefined
            }
            onClick={() =>
              create.mutate({
                name: name.trim(),
                permissions,
                namespaces: csv(namespaces),
                workers: csv(workers),
                ...(rateLimit ? { rateLimit } : {}),
                ...(csv(hosts).length > 0 && { hosts: csv(hosts) }),
                ...(expiryDays > 0 && {
                  expiresAt:
                    Math.floor(Date.now() / 1000) + expiryDays * 86_400,
                }),
              })
            }
          >
            {t("keys.create.submit")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function RevealDialog({
  created,
  onClose,
}: {
  created: CreatedKey | null;
  onClose: () => void;
}) {
  const { t } = useI18n();
  const [copied, setCopied] = React.useState(false);
  const [copyError, setCopyError] = React.useState<unknown>(null);
  React.useEffect(() => {
    if (!created) return;
    setCopied(false);
    setCopyError(null);
  }, [created]);
  async function copy(secret: string) {
    setCopyError(null);
    try {
      // The browser has no clipboard on an address without HTTPS.
      await navigator.clipboard.writeText(secret);
      setCopied(true);
    } catch (reason) {
      setCopyError(reason);
    }
  }
  return (
    <Dialog onOpenChange={(open) => !open && onClose()} open={Boolean(created)}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{t("keys.reveal.title")}</DialogTitle>
          <DialogDescription>{t("keys.reveal.description")}</DialogDescription>
        </DialogHeader>
        <div className="flex items-center gap-2">
          <code className="min-w-0 flex-1 break-all rounded bg-muted px-2 py-1.5 text-xs">
            {created?.rawKey}
          </code>
          <Button
            aria-label={t("keys.reveal.copy")}
            onClick={() => {
              if (created) void copy(created.rawKey);
            }}
            size="icon"
            variant="outline"
          >
            {copied ? <CheckIcon /> : <CopyIcon />}
          </Button>
        </div>
        <ActionError error={copyError}>{t("keys.reveal.copyError")}</ActionError>
        <DialogFooter>
          <Button onClick={onClose}>{t("keys.reveal.done")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
