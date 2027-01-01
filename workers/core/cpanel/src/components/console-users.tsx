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
import { CheckIcon, CopyIcon, PlusIcon, RefreshCwIcon } from "@edger/ui/icons/lucide";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@edger/ui/components/ui/tooltip";
import * as React from "react";

// Row actions are compact icon buttons (the global TooltipProvider is
// mounted by main.tsx). Icons come from the virtual unplugin-icons modules
// — not the @edger/ui barrel — because the barrel's frozen export surface
// would not carry the new icon names under the bun test runner.
import KeyRound from "~icons/lucide/key-round";
import Pencil from "~icons/lucide/pencil";
import Trash2 from "~icons/lucide/trash-2";
import UserCheck from "~icons/lucide/user-check";
import UserX from "~icons/lucide/user-x";

import {
  ApiError,
  changeMyPassword,
  createUser,
  deleteUser,
  isValidUsername,
  isUserManager,
  listUsers,
  passwordPolicyIssues,
  PERMISSION_CATALOG,
  resetUserPassword,
  updateUser,
  type AdminUser,
  type CreateUserRequest,
  type IssuedUser,
  type Principal,
} from "../lib/api";
import { fill, useI18n } from "../lib/i18n";
import { useLiveQuery } from "../lib/live-query";
import { captureFocus, restoreFocus, type FocusTarget } from "../lib/return-focus";
import { csv, scopeProblem } from "../lib/scope";
import {
  ColumnVisibilityMenu,
  columnVisibilityStorageKey,
  useColumnVisibility,
} from "./column-visibility";
import { ConfirmDialog } from "./confirm-dialog";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  useDataTable,
  type DataTableColumnDef,
} from "./data-table";
import { ActionError, FailedRead, useForgetRefusal } from "./live-state";
import { PermissionBadges } from "./permission-badges";
import { ReasonedButton } from "./reasoned-button";
import { ScopeError } from "./scope-error";

// Story 26.04: additional password users over the `/api/admin/users`
// backend. Root-only on the server; the UI hides what the principal cannot
// do and never substitutes the server-side validation. Passwords ride the
// request body only — never URLs, errors, or logs.

function formatEpoch(seconds?: number | null, locale = "en-US") {
  if (!seconds) return "—";
  return new Date(seconds * 1000).toLocaleString(locale);
}

function describeError(reason: unknown): string {
  return reason instanceof Error ? reason.message : String(reason);
}

// Columns the user can hide from the view menu; the actions column is always
// present. The ids mirror the column definitions below.
const HIDEABLE_USER_COLUMNS = [
  "username",
  "permissions",
  "namespaces",
  "workers",
  "status",
  "createdAt",
] as const;
const DEFAULT_USER_COLUMN_VISIBILITY: ColumnVisibilityState = {
  permissions: false,
};

// What the caller may grant in a scope dimension, or null for any entry.
// The server re-checks everything with the real actor.
function grantable(principal: Principal, dimension?: string[]): string[] | null {
  return principal.isRoot === true ? null : (dimension ?? []);
}

// The create-form default for a scope dimension: "*" for root or a caller
// holding "*" in that dimension, otherwise the caller's own grantable
// entries — the form must never open on a value the caller cannot grant
// (the server would reject it, and it would block every submission).
function scopeDefault(principal: Principal, dimension: string[]): string {
  if (principal.isRoot === true || dimension.includes("*")) return "*";
  return dimension.join(", ");
}

// The permission options a caller may grant: the full catalog for root or
// a caller holding "*", otherwise only the caller's own permissions.
function permissionOptionsFor(principal: Principal): string[] {
  const permissions = principal.permissions ?? [];
  if (principal.isRoot === true || permissions.includes("*"))
    return [...PERMISSION_CATALOG];
  return PERMISSION_CATALOG.filter((permission) => permissions.includes(permission));
}

function PermissionsField({
  errorId,
  fieldsetRef,
  name,
  options,
  value,
  onChange,
}: {
  errorId?: string;
  fieldsetRef?: React.RefObject<HTMLFieldSetElement | null>;
  name: string;
  onChange(value: string[]): void;
  options: readonly string[];
  value: string[];
}) {
  return (
    <fieldset
      aria-describedby={errorId}
      className="space-y-1.5"
      ref={fieldsetRef}
    >
      <legend className="text-sm font-medium">{name}</legend>
      <div className="grid grid-cols-2 gap-1.5">
        {options.map((permission) => {
          const checked = value.includes(permission);
          return (
            <label
              className="flex items-center gap-2 text-sm"
              key={permission}
            >
              <input
                checked={checked}
                onChange={(event) =>
                  onChange(
                    event.target.checked
                      ? [...value, permission]
                      : value.filter((entry) => entry !== permission),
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
  );
}

export function ConsoleUsers({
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
  const { t } = useI18n();
  // The server is the real barrier: a principal without the management
  // role sees only the notice, and the routes answer 403 for it. The page
  // action slot is only passed down once that manager gate has passed.
  if (!isUserManager(principal)) {
    return (
      <p className="text-sm text-muted-foreground">{t("users.noManagement")}</p>
    );
  }
  return (
    <UsersPanel
      apiKey={apiKey}
      onRefresh={onRefresh}
      principal={principal}
      renderPageAction={renderPageAction}
    />
  );
}

function UsersPanel({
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
  const usersQuery = useLiveQuery({
    queryFn: () => listUsers(apiKey),
    queryKey: ["cpanel", "users"],
  });
  const [createOpen, setCreateOpen] = React.useState(false);
  const [editTarget, setEditTarget] = React.useState<AdminUser | null>(null);
  const [resetTarget, setResetTarget] = React.useState<AdminUser | null>(null);
  const [deleteTarget, setDeleteTarget] = React.useState<AdminUser | null>(null);
  const [disableTarget, setDisableTarget] = React.useState<AdminUser | null>(
    null,
  );
  const [search, setSearch] = React.useState("");
  const [notice, setNotice] = React.useState<string | null>(null);
  // EDG-221: the generated password lives ONLY here, while the reveal dialog
  // is open; closing it drops the value (no state, cache or URL keeps it).
  const [revealed, setRevealed] = React.useState<{
    password: string;
    username: string;
  } | null>(null);
  const returnFocusRef = React.useRef<FocusTarget | null>(null);
  const openEdit = (user: AdminUser, trigger: HTMLElement) => {
    returnFocusRef.current = captureFocus(trigger);
    setNotice(null);
    setEditTarget(user);
  };
  const closeEdit = () => {
    setEditTarget(null);
    restoreFocus(returnFocusRef.current);
    returnFocusRef.current = null;
  };
  const openReset = (user: AdminUser, trigger: HTMLElement) => {
    returnFocusRef.current = captureFocus(trigger);
    setNotice(null);
    setResetTarget(user);
  };
  const closeReset = () => {
    setResetTarget(null);
    restoreFocus(returnFocusRef.current);
    returnFocusRef.current = null;
  };
  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: ["cpanel", "users"] });
  const enableMutation = useMutation({
    mutationFn: (user: AdminUser) => updateUser(apiKey, user.id, { disabled: false }),
    onSuccess: () => void invalidate(),
  });

  // Shared DataGrid, the same shape as the API keys screen: 15 rows per page
  // (15/30/60 options), bounded fixed-layout columns, long values truncated
  // with the full value in the title, and compact permission badges.
  const columns = React.useMemo<DataTableColumnDef<AdminUser>[]>(
    () => [
      {
        accessorKey: "username",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("users.username")} />
        ),
        cell: ({ row }) => {
          const user = row.original;
          return (
            <span className="flex min-w-0 items-center gap-2">
              <span className="truncate text-sm" title={user.username}>
                {user.username}
              </span>
              {user.isRoot && <Badge variant="secondary">root</Badge>}
              {user.role === "admin" && !user.isRoot && (
                <Badge variant="secondary">admin</Badge>
              )}
              {user.mustChangePassword && (
                <Badge variant="secondary">
                  {t("users.temporaryPassword")}
                </Badge>
              )}
            </span>
          );
        },
        size: 180,
      },
      {
        accessorFn: (user) => user.permissions.join(", "),
        id: "permissions",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("users.permissions")} />
        ),
        cell: ({ row }) => (
          <PermissionBadges permissions={row.original.permissions} />
        ),
        size: 240,
      },
      {
        accessorFn: (user) => user.namespaces.join(", "),
        id: "namespaces",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("account.namespaces")} />
        ),
        cell: ({ row }) => {
          const namespaces = row.original.namespaces.join(", ");
          return (
            <code className="block truncate text-xs" title={namespaces}>
              {namespaces}
            </code>
          );
        },
        size: 136,
      },
      {
        accessorFn: (user) => user.workers.join(", "),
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
        size: 120,
      },
      {
        accessorFn: (user) => (user.disabled ? "disabled" : "active"),
        id: "status",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("users.status")} />
        ),
        cell: ({ row }) => (
          <Badge variant={row.original.disabled ? "outline" : "default"}>
            {row.original.disabled ? t("users.disabled") : t("users.active")}
          </Badge>
        ),
        size: 100,
      },
      {
        accessorKey: "createdAt",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("users.created")} />
        ),
        cell: ({ row }) => {
          const value = formatEpoch(row.original.createdAt, locale);
          return (
            <span
              className="block truncate text-sm text-muted-foreground"
              title={value}
            >
              {value}
            </span>
          );
        },
        size: 154,
      },
      {
        id: "actions",
        enableSorting: false,
        header: () => <span className="block text-right">{t("keys.actions")}</span>,
        cell: ({ row }) => {
          const user = row.original;
          if (!user.manageable) {
            // EDG-227: the same icons stay in the same places, disabled,
            // each with the reason the console really knows (the server's
            // `manageable` keeps the decision): the root account, an admin
            // account — only root manages those — or the generic text for
            // a coverage the console cannot name.
            const reason = user.isRoot
              ? t("users.reasonRoot")
              : user.role === "admin"
                ? t("users.reasonAdmin")
                : t("users.notManageable");
            return (
              <div className="flex justify-end gap-1">
                <ReasonedButton
                  aria-label={t("users.edit")}
                  reason={reason}
                  size="icon-sm"
                  variant="ghost"
                >
                  <Pencil aria-hidden />
                </ReasonedButton>
                <ReasonedButton
                  aria-label={user.disabled ? t("users.enable") : t("users.disable")}
                  reason={reason}
                  size="icon-sm"
                  variant="ghost"
                >
                  {user.disabled ? (
                    <UserCheck aria-hidden />
                  ) : (
                    <UserX aria-hidden />
                  )}
                </ReasonedButton>
                <ReasonedButton
                  aria-label={t("users.resetPassword")}
                  reason={reason}
                  size="icon-sm"
                  variant="ghost"
                >
                  <KeyRound aria-hidden />
                </ReasonedButton>
                <ReasonedButton
                  aria-label={t("users.delete")}
                  reason={reason}
                  size="icon-sm"
                  variant="ghost"
                >
                  <Trash2 aria-hidden />
                </ReasonedButton>
              </div>
            );
          }
          // Compact icon actions on one row: the accessible name stays the
          // existing translated label, the tooltip explains each action, and
          // the icons are decorative (aria-hidden).
          return (
            <div className="flex justify-end gap-1">
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      aria-label={t("users.edit")}
                      onClick={(event) => openEdit(user, event.currentTarget)}
                      size="icon-sm"
                      variant="ghost"
                    />
                  }
                >
                  <Pencil aria-hidden />
                </TooltipTrigger>
                <TooltipContent>{t("users.edit.title")}</TooltipContent>
              </Tooltip>
              {user.disabled ? (
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        aria-label={t("users.enable")}
                        disabled={enableMutation.isPending}
                        onClick={() => {
                          setNotice(null);
                          enableMutation.mutate(user);
                        }}
                        size="icon-sm"
                        variant="ghost"
                      />
                    }
                  >
                    <UserCheck aria-hidden />
                  </TooltipTrigger>
                  <TooltipContent>{t("users.enable")}</TooltipContent>
                </Tooltip>
              ) : (
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        aria-label={t("users.disable")}
                        onClick={() => {
                          setNotice(null);
                          setDisableTarget(user);
                        }}
                        size="icon-sm"
                        variant="ghost"
                      />
                    }
                  >
                    <UserX aria-hidden />
                  </TooltipTrigger>
                  <TooltipContent>{t("users.disable.title")}</TooltipContent>
                </Tooltip>
              )}
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      aria-label={t("users.resetPassword")}
                      onClick={(event) => openReset(user, event.currentTarget)}
                      size="icon-sm"
                      variant="ghost"
                    />
                  }
                >
                  <KeyRound aria-hidden />
                </TooltipTrigger>
                {/* The dialog title carries the name ({user}); the row
                    tooltip keeps the static label of the button. */}
                <TooltipContent>{t("users.resetPassword")}</TooltipContent>
              </Tooltip>
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      aria-label={t("users.delete")}
                      onClick={() => {
                        setNotice(null);
                        setDeleteTarget(user);
                      }}
                      size="icon-sm"
                      variant="ghost"
                    />
                  }
                >
                  <Trash2 aria-hidden />
                </TooltipTrigger>
                <TooltipContent>{t("users.delete.title")}</TooltipContent>
              </Tooltip>
            </div>
          );
        },
        size: 160,
      },
    ],
    [enableMutation, locale, t],
  );

  const { columnVisibility, onColumnVisibilityChange } = useColumnVisibility({
    columnIds: HIDEABLE_USER_COLUMNS,
    defaultVisibility: DEFAULT_USER_COLUMN_VISIBILITY,
    storageKey: columnVisibilityStorageKey("users"),
  });
  const visibilityColumns = React.useMemo(
    () => [
      { id: "username", label: t("users.username") },
      { id: "permissions", label: t("users.permissions") },
      { id: "namespaces", label: t("account.namespaces") },
      { id: "workers", label: t("keys.workers") },
      { id: "status", label: t("users.status") },
      { id: "createdAt", label: t("users.created") },
    ],
    [t],
  );

  // Local, case-insensitive filter over username, namespaces and workers.
  // An empty term (or only whitespace) shows every user.
  const filteredUsers = React.useMemo(() => {
    const term = search.trim().toLowerCase();
    const users = usersQuery.data ?? [];
    if (!term) return users;
    return users.filter((user) =>
      [
        user.username,
        user.namespaces.join(", "),
        user.workers.join(", "),
      ].some((field) => field.toLowerCase().includes(term)),
    );
  }, [usersQuery.data, search]);

  const { table } = useDataTable<AdminUser>({
    columns,
    data: filteredUsers,
    initialState: { pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE } },
    onColumnVisibilityChange,
    state: { columnVisibility },
  });

  const pageActions = (
    <>
      <ColumnVisibilityMenu columns={visibilityColumns} table={table} />
      <Button
        onClick={() => {
          setNotice(null);
          setCreateOpen(true);
        }}
      >
        <PlusIcon aria-hidden /> {t("users.new")}
      </Button>
    </>
  );

  return (
    <div className="space-y-4">
      {renderPageAction?.(pageActions)}
      <div className="flex flex-wrap items-center gap-2">
        <Input
          aria-label={t("users.search")}
          className="max-w-xs"
          onChange={(event) => {
            setSearch(event.target.value);
            table.setPageIndex(0);
          }}
          placeholder={t("users.search")}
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
      {usersQuery.loading && (
        <p className="text-sm text-foreground" role="status">
          {t("users.loading")}
        </p>
      )}
      <FailedRead message={describeError} query={usersQuery} />
      <ActionError error={enableMutation.error}>
        {describeError(enableMutation.error)}
      </ActionError>
      {notice && (
        <p role="status" className="text-sm text-emerald-700 dark:text-emerald-400">
          {notice}
        </p>
      )}
      {usersQuery.data && (
        <DataGrid
          elasticColumnId="username"
          emptyText={search.trim() ? t("users.noResults") : t("users.empty")}
          fixedLayout
          table={table}
        />
      )}
      <CreateUserDialog
        apiKey={apiKey}
        onClose={() => setCreateOpen(false)}
        onCreated={(issued) => {
          void invalidate();
          if (issued.temporaryPassword)
            setRevealed({
              password: issued.temporaryPassword,
              username: issued.user.username,
            });
        }}
        open={createOpen}
        principal={principal}
      />
      {editTarget && (
        <EditUserDialog
          apiKey={apiKey}
          onSaved={invalidate}
          principal={principal}
          user={editTarget}
          onClose={closeEdit}
        />
      )}
      {resetTarget && (
        <ResetPasswordDialog
          apiKey={apiKey}
          onClose={closeReset}
          onReset={(issued) => {
            setNotice(t("users.reset.success"));
            void invalidate();
            if (issued.temporaryPassword)
              setRevealed({
                password: issued.temporaryPassword,
                username: issued.user.username,
              });
          }}
          user={resetTarget}
        />
      )}
      {revealed && (
        <TemporaryPasswordDialog
          issued={revealed}
          onClose={() => setRevealed(null)}
        />
      )}
      {deleteTarget && (
        <ConfirmDialog
          action={() => deleteUser(apiKey, deleteTarget.id)}
          cancelLabel={t("users.cancel")}
          confirmLabel={t("users.confirm")}
          description={t("users.delete.description")}
          key={deleteTarget.id}
          onClose={() => setDeleteTarget(null)}
          onDone={() => void invalidate()}
          pendingLabel={t("users.deleting")}
          title={t("users.delete.title")}
        />
      )}
      {disableTarget && (
        <ConfirmDialog
          action={() =>
            updateUser(apiKey, disableTarget.id, { disabled: true })
          }
          cancelLabel={t("users.cancel")}
          confirmLabel={t("users.confirm")}
          description={t("users.disable.description")}
          key={disableTarget.id}
          onClose={() => setDisableTarget(null)}
          onDone={() => void invalidate()}
          title={t("users.disable.title")}
        />
      )}
    </div>
  );
}

function CreateUserDialog({
  apiKey,
  open,
  onClose,
  onCreated,
  principal,
}: {
  apiKey: string;
  onClose(): void;
  onCreated(issued: IssuedUser): void;
  open: boolean;
  principal: Principal;
}) {
  const { t } = useI18n();
  const permissionOptions = permissionOptionsFor(principal);
  const [username, setUsername] = React.useState("");
  const [permissions, setPermissions] = React.useState<string[]>(() =>
    permissionOptions.includes("workers:read") ? ["workers:read"] : [],
  );
  const [namespaces, setNamespaces] = React.useState(() =>
    scopeDefault(principal, principal.namespaces ?? []),
  );
  const [workers, setWorkers] = React.useState(() =>
    scopeDefault(principal, principal.workers ?? []),
  );
  const [role, setRole] = React.useState<"admin" | "operator">("operator");
  const create = useMutation({
    // The answer has a secret: the cache of the mutations drops it at once
    // when the dialog closes, and not after its five minutes.
    gcTime: 0,
    mutationFn: (request: CreateUserRequest) =>
      createUser(apiKey, request),
    onSuccess: (issued) => {
      setUsername("");
      setPermissions(
        permissionOptions.includes("workers:read") ? ["workers:read"] : [],
      );
      setNamespaces(scopeDefault(principal, principal.namespaces ?? []));
      setWorkers(scopeDefault(principal, principal.workers ?? []));
      setRole("operator");
      onClose();
      // EDG-221: the generated password travels straight to the reveal
      // dialog; the form never holds it.
      onCreated(issued);
    },
  });
  useForgetRefusal(create, [username, permissions, namespaces, workers, role]);
  const { reset: forgetError } = create;
  const [attempted, setAttempted] = React.useState(false);
  const usernameRef = React.useRef<HTMLInputElement>(null);
  const namespacesRef = React.useRef<HTMLInputElement>(null);
  const workersRef = React.useRef<HTMLInputElement>(null);
  const permissionsRef = React.useRef<HTMLFieldSetElement>(null);
  React.useEffect(() => {
    if (!open) {
      // Close always clears the form.
      setUsername("");
      setAttempted(false);
      forgetError();
    }
  }, [forgetError, open]);
  const usernameOk = isValidUsername(username);
  const usernameError = !usernameOk && (username !== "" || attempted);
  const permissionsError = attempted && permissions.length === 0;
  const namespacesProblem = scopeProblem(
    "namespaces",
    namespaces,
    grantable(principal, principal.namespaces),
  );
  const workersProblem = scopeProblem(
    "workers",
    workers,
    grantable(principal, principal.workers),
  );
  const onEnter = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Enter") {
      event.preventDefault();
      submit();
    }
  };
  const submit = () => {
    // Enter reaches here while the button is disabled.
    if (create.isPending) return;
    setAttempted(true);
    if (!usernameOk) {
      usernameRef.current?.focus();
      return;
    }
    if (!permissions.length) {
      permissionsRef.current
        ?.querySelector<HTMLInputElement>('input[type="checkbox"]')
        ?.focus();
      return;
    }
    if (namespacesProblem) {
      namespacesRef.current?.focus();
      return;
    }
    if (workersProblem) {
      workersRef.current?.focus();
      return;
    }
    // No `password` (EDG-221): EdgeR generates the temporary one.
    create.mutate({
      namespaces: csv(namespaces),
      permissions,
      // Only root may assign a role; an admin's create body omits it and the
      // server defaults to operator.
      ...(principal.isRoot === true ? { role } : {}),
      username,
      workers: csv(workers),
    });
  };
  return (
    <Dialog
      onOpenChange={(next) => !next && !create.isPending && onClose()}
      open={open}
    >
      <DialogContent className="sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>{t("users.new")}</DialogTitle>
          <DialogDescription>{t("users.lead")}</DialogDescription>
        </DialogHeader>
        <div className="space-y-4">
          <div className="space-y-1.5">
            <Label htmlFor="user-username">{t("users.username")}</Label>
            <Input
              aria-describedby={usernameError ? "user-username-error" : undefined}
              aria-invalid={usernameError || undefined}
              autoComplete="off"
              id="user-username"
              onChange={(event) => setUsername(event.target.value)}
              onKeyDown={onEnter}
              placeholder="analyst-01"
              ref={usernameRef}
              spellCheck={false}
              value={username}
            />
            <p className="text-xs text-muted-foreground">{t("users.usernameHint")}</p>
            {usernameError && (
              <p className="text-sm text-destructive" id="user-username-error" role="alert">
                {t("users.invalidUsername")}
              </p>
            )}
          </div>
          {/* EDG-221: no password field — the server generates the
              temporary one and reveals it once after the create. */}
          <p className="text-sm text-muted-foreground">
            {t("users.generatedHint")}
          </p>
          {principal.isRoot === true && (
            <div className="space-y-1.5">
              <Label htmlFor="user-role">{t("users.role")}</Label>
              <select
                className="h-8 w-full min-w-0 rounded-lg border border-input bg-transparent px-2.5 py-1 text-base transition-colors outline-none md:text-sm"
                id="user-role"
                value={role}
                onChange={(event) =>
                  setRole(event.target.value === "admin" ? "admin" : "operator")
                }
              >
                <option value="admin">admin</option>
                <option value="operator">operator</option>
              </select>
            </div>
          )}
          <PermissionsField
            errorId={permissionsError ? "user-permissions-error" : undefined}
            fieldsetRef={permissionsRef}
            name={t("users.permissions")}
            options={permissionOptions}
            value={permissions}
            onChange={setPermissions}
          />
          {permissionsError && (
            <p className="text-sm text-destructive" id="user-permissions-error" role="alert">
              {t("users.permissionsRequired")}
            </p>
          )}
          <div className="grid grid-cols-2 items-end gap-3">
            <div className="space-y-1.5">
              <Label htmlFor="user-namespaces">{t("users.namespaces")}</Label>
              <Input
                aria-describedby={namespacesProblem ? "user-namespaces-error" : undefined}
                aria-invalid={namespacesProblem ? true : undefined}
                id="user-namespaces"
                onChange={(event) => setNamespaces(event.target.value)}
                onKeyDown={onEnter}
                placeholder="*"
                ref={namespacesRef}
                value={namespaces}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="user-workers">{t("users.workers")}</Label>
              <Input
                aria-describedby={workersProblem ? "user-workers-error" : undefined}
                aria-invalid={workersProblem ? true : undefined}
                id="user-workers"
                onChange={(event) => setWorkers(event.target.value)}
                onKeyDown={onEnter}
                placeholder="* or p-abc*"
                ref={workersRef}
                value={workers}
              />
            </div>
          </div>
          <ScopeError id="user-namespaces-error" kind="namespaces" problem={namespacesProblem} />
          <ScopeError id="user-workers-error" kind="workers" problem={workersProblem} />
          <ActionError error={create.error}>
            {describeError(create.error)}
          </ActionError>
        </div>
        <DialogFooter>
          <Button
            disabled={create.isPending}
            onClick={onClose}
            variant="outline"
          >
            {t("users.cancel")}
          </Button>
          <Button disabled={create.isPending} onClick={submit}>
            {create.isPending ? t("users.saving") : t("users.new")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function EditUserDialog({
  apiKey,
  user,
  onClose,
  onSaved,
  principal,
}: {
  apiKey: string;
  onClose(): void;
  onSaved(): void;
  principal: Principal;
  user: AdminUser;
}) {
  const { t } = useI18n();
  const permissionOptions = permissionOptionsFor(principal);
  const [permissions, setPermissions] = React.useState<string[]>(user.permissions);
  const [namespaces, setNamespaces] = React.useState(user.namespaces.join(", "));
  const [workers, setWorkers] = React.useState(user.workers.join(", "));
  const [role, setRole] = React.useState<"admin" | "operator">(
    user.role === "admin" ? "admin" : "operator",
  );
  const save = useMutation({
    mutationFn: () =>
      updateUser(apiKey, user.id, {
        namespaces: csv(namespaces),
        permissions,
        // Only root may send a role on PATCH (even with the same value the
        // server answers 403 to a console admin), so an admin's body omits
        // it entirely.
        ...(principal.isRoot === true ? { role } : {}),
        workers: csv(workers),
      }),
    onSuccess: () => {
      onClose();
      onSaved();
    },
  });
  useForgetRefusal(save, [permissions, namespaces, workers, role]);
  const namespacesProblem = scopeProblem(
    "namespaces",
    namespaces,
    grantable(principal, principal.namespaces),
    user.namespaces,
  );
  const workersProblem = scopeProblem(
    "workers",
    workers,
    grantable(principal, principal.workers),
    user.workers,
  );
  return (
    <Dialog
      onOpenChange={(open) => !open && !save.isPending && onClose()}
      open
    >
      <DialogContent className="sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>{t("users.edit.title")}</DialogTitle>
          <DialogDescription>{t("users.edit.description")}</DialogDescription>
        </DialogHeader>
        <div className="space-y-4">
          <div className="space-y-1.5">
            <Label>{t("users.username")}</Label>
            <span className="text-sm">{user.username}</span>
          </div>
          {principal.isRoot === true && (
            <div className="space-y-1.5">
              <Label htmlFor="edit-role">{t("users.role")}</Label>
              <select
                className="h-8 w-full min-w-0 rounded-lg border border-input bg-transparent px-2.5 py-1 text-base transition-colors outline-none md:text-sm"
                id="edit-role"
                value={role}
                onChange={(event) =>
                  setRole(event.target.value === "admin" ? "admin" : "operator")
                }
              >
                <option value="admin">admin</option>
                <option value="operator">operator</option>
              </select>
            </div>
          )}
          <PermissionsField
            name={t("users.permissions")}
            options={permissionOptions}
            value={permissions}
            onChange={setPermissions}
          />
          <div className="grid grid-cols-2 items-end gap-3">
            <div className="space-y-1.5">
              <Label htmlFor="edit-namespaces">{t("users.namespaces")}</Label>
              <Input
                aria-describedby={namespacesProblem ? "edit-namespaces-error" : undefined}
                aria-invalid={namespacesProblem ? true : undefined}
                id="edit-namespaces"
                onChange={(event) => setNamespaces(event.target.value)}
                value={namespaces}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="edit-workers">{t("users.workers")}</Label>
              <Input
                aria-describedby={workersProblem ? "edit-workers-error" : undefined}
                aria-invalid={workersProblem ? true : undefined}
                id="edit-workers"
                onChange={(event) => setWorkers(event.target.value)}
                value={workers}
              />
            </div>
          </div>
          <ScopeError id="edit-namespaces-error" kind="namespaces" problem={namespacesProblem} />
          <ScopeError id="edit-workers-error" kind="workers" problem={workersProblem} />
          <ActionError error={save.error}>
            {describeError(save.error)}
          </ActionError>
        </div>
        <DialogFooter>
          <Button
            disabled={save.isPending}
            onClick={onClose}
            variant="outline"
          >
            {t("users.cancel")}
          </Button>
          <Button
            disabled={
              save.isPending ||
              permissions.length === 0 ||
              namespacesProblem !== null ||
              workersProblem !== null
            }
            onClick={() => save.mutate()}
          >
            {save.isPending ? t("users.saving") : t("users.save")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// EDG-221: reset is now a plain confirmation — the console never types a
// password here; EdgeR generates the new one and reveals it once after.
function ResetPasswordDialog({
  apiKey,
  user,
  onClose,
  onReset,
}: {
  apiKey: string;
  onClose(): void;
  onReset(issued: IssuedUser): void;
  user: AdminUser;
}) {
  const { t } = useI18n();
  const reset = useMutation({
    // The answer has a secret: the cache of the mutations drops it at once
    // when the dialog closes, and not after its five minutes.
    gcTime: 0,
    mutationFn: () => resetUserPassword(apiKey, user.id),
    onSuccess: (issued) => {
      onClose();
      onReset(issued);
    },
  });
  useForgetRefusal(reset, [user.id]);
  return (
    <Dialog
      onOpenChange={(open) => !open && !reset.isPending && onClose()}
      open
    >
      <DialogContent>
        <DialogHeader>
          <DialogTitle>
            {fill(t("users.reset.title"), { user: user.username })}
          </DialogTitle>
          <DialogDescription>{t("users.reset.description")}</DialogDescription>
        </DialogHeader>
        <ActionError error={reset.error}>
          {describeError(reset.error)}
        </ActionError>
        <DialogFooter>
          <Button
            disabled={reset.isPending}
            onClick={onClose}
            variant="outline"
          >
            {t("users.cancel")}
          </Button>
          <Button disabled={reset.isPending} onClick={() => reset.mutate()}>
            {reset.isPending ? t("users.resetting") : t("users.reset.submit")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// EDG-221: the one-time reveal of a generated temporary password, after a
// create or a reset. Modeled on the API-key reveal dialog (same copy
// affordance, its error surface and the announcement): a monospace value
// selectable with the keyboard, a Copy button, Done. The value lives in the
// parent's single `revealed` state — closing this dialog (button, Escape or
// an outside click, exactly like the key's dialog) drops it, and nothing on
// the page repeats it.
function TemporaryPasswordDialog({
  issued,
  onClose,
}: {
  issued: { password: string; username: string };
  onClose(): void;
}) {
  const { t } = useI18n();
  const [copied, setCopied] = React.useState(false);
  const [copyError, setCopyError] = React.useState<unknown>(null);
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
    <Dialog onOpenChange={(open) => !open && onClose()} open>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>
            {fill(t("users.temporary.title"), { user: issued.username })}
          </DialogTitle>
          <DialogDescription>
            {t("users.temporary.description")}
          </DialogDescription>
        </DialogHeader>
        <div className="flex items-center gap-2">
          <code className="min-w-0 flex-1 break-all rounded bg-muted px-2 py-1.5 text-xs">
            {issued.password}
          </code>
          <Button
            aria-label={t("users.temporary.copy")}
            onClick={() => {
              void copy(issued.password);
            }}
            size="icon"
            variant="outline"
          >
            {copied ? <CheckIcon /> : <CopyIcon />}
          </Button>
        </div>
        <ActionError error={copyError}>
          {t("users.temporary.copyError")}
        </ActionError>
        <DialogFooter>
          <Button onClick={onClose}>{t("users.temporary.done")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// Own-password change for the account menu: only `ses-` session credentials
// can reach it (the server refuses anything else). The request never keeps a
// password-shaped value in the error surface, and the form clears both on
// success and on close.
export function ChangePasswordDialog({
  apiKey,
  open,
  onNewSession,
  onOpenChange,
  onRequireLogin,
}: {
  apiKey: string;
  onNewSession(token: string): void;
  onOpenChange(open: boolean): void;
  onRequireLogin(): void;
  open: boolean;
}) {
  const { t } = useI18n();
  const [current, setCurrent] = React.useState("");
  const [next, setNext] = React.useState("");
  const change = useMutation({
    mutationFn: () => changeMyPassword(apiKey, current, next),
    onSuccess: (token) => {
      setCurrent("");
      setNext("");
      onOpenChange(false);
      if (token) onNewSession(token);
      else onRequireLogin();
    },
  });
  useForgetRefusal(change, [current, next]);
  const { reset: forgetError } = change;
  React.useEffect(() => {
    if (!open) {
      setCurrent("");
      setNext("");
      forgetError();
    }
  }, [forgetError, open]);
  const nextOk = next === "" || passwordPolicyIssues(next).length === 0;
  function describeChangeError(reason: unknown): string {
    if (reason instanceof ApiError) {
      if (reason.status === 401) return t("account.changePassword.invalidCurrent");
      if (reason.status === 429) return t("auth.rateLimited");
    }
    return t("users.networkError");
  }
  return (
    <Dialog
      onOpenChange={(next) => !next && !change.isPending && onOpenChange(false)}
      open={open}
    >
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{t("account.changePassword.title")}</DialogTitle>
          <DialogDescription>
            {t("account.changePassword.description")}
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-4">
          <div className="space-y-1.5">
            <Label htmlFor="current-password">
              {t("account.changePassword.current")}
            </Label>
            <Input
              autoComplete="current-password"
              id="current-password"
              onChange={(event) => setCurrent(event.target.value)}
              type="password"
              value={current}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="new-password">
              {t("account.changePassword.new")}
            </Label>
            <Input
              autoComplete="new-password"
              id="new-password"
              onChange={(event) => setNext(event.target.value)}
              type="password"
              value={next}
            />
            <p className="text-xs text-muted-foreground">{t("users.passwordHint")}</p>
            {!nextOk && (
              <p className="text-sm text-destructive" role="alert">
                {t("users.invalidPassword")}
              </p>
            )}
          </div>
          <ActionError error={change.error}>
            {describeChangeError(change.error)}
          </ActionError>
        </div>
        <DialogFooter>
          <Button
            disabled={change.isPending}
            onClick={() => onOpenChange(false)}
            variant="outline"
          >
            {t("users.cancel")}
          </Button>
          <Button
            disabled={change.isPending || !current || !nextOk}
            onClick={() => {
              if (nextOk) change.mutate();
            }}
          >
            {change.isPending
              ? t("account.changePassword.changing")
              : t("account.changePassword.submit")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
