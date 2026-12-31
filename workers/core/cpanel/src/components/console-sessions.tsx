import { useQueryClient } from "@tanstack/react-query";
import { Badge } from "@edger/ui/components/ui/badge";
import { Button } from "@edger/ui/components/ui/button";
import { Input } from "@edger/ui/components/ui/input";
import { RefreshCwIcon } from "@edger/ui/icons/lucide";
import * as React from "react";
import {
  DataGrid,
  DataGridColumnHeader,
  DEFAULT_PAGE_SIZE,
  useDataTable,
  type DataTableColumnDef,
} from "./data-table";
import { apiJson, isUserManager, type Principal } from "../lib/api";
import { useI18n } from "../lib/i18n";
import { useLiveQuery } from "../lib/live-query";
import { ConfirmDialog } from "./confirm-dialog";
import { StaleNotice } from "./live-state";
import { ReasonedButton } from "./reasoned-button";

// The backend contract serves only the connected sessions, epochs in
// seconds, and never a token or hash. The server is the real barrier
// (user managers only, 403 on self, 404 on unknown); the UI hides the
// management surface for any other principal before the panel mounts its
// hooks.
export interface AdminSession {
  createdAt: number;
  current: boolean;
  expiresAt: number;
  id: string;
  isRoot: boolean;
  revocable: boolean;
  role: string;
  userId: number;
  username: string;
}

export function ConsoleSessions({
  apiKey,
  principal,
}: {
  apiKey: string;
  principal: Principal;
}) {
  const { t } = useI18n();
  // The gate runs before the child, so a principal without the management
  // role never mounts the query hooks and never issues a single request.
  if (!isUserManager(principal)) {
    return (
      <p className="text-sm text-muted-foreground">
        {t("sessions.noManagement")}
      </p>
    );
  }
  return <SessionsPanel apiKey={apiKey} />;
}

function formatEpoch(seconds: number, locale: string) {
  return new Date(seconds * 1000).toLocaleString(locale);
}

function SessionsPanel({ apiKey }: { apiKey: string }) {
  const { locale, t } = useI18n();
  const queryClient = useQueryClient();
  const sessionsQuery = useLiveQuery({
    queryFn: () =>
      apiJson<{ sessions?: AdminSession[]; truncated?: boolean }>(
        apiKey,
        "/api/admin/sessions",
      ),
    queryKey: ["cpanel", "sessions"],
    refetchInterval: 30_000,
  });
  const [search, setSearch] = React.useState("");
  const [revoking, setRevoking] = React.useState<AdminSession | null>(null);

  const sessions = sessionsQuery.data?.sessions ?? [];
  const truncated = sessionsQuery.data?.truncated === true;
  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: ["cpanel", "sessions"] });


  const columns = React.useMemo<DataTableColumnDef<AdminSession>[]>(
    () => [
      {
        accessorKey: "username",
        header: ({ column }) => (
          <DataGridColumnHeader
            column={column}
            label={t("sessions.username")}
          />
        ),
        cell: ({ row }) => {
          const session = row.original;
          return (
            <span className="flex min-w-0 items-center gap-2">
              <span className="truncate text-sm" title={session.username}>
                {session.username}
              </span>
              {session.current && (
                <Badge variant="secondary">
                  {t("sessions.current")}
                </Badge>
              )}
            </span>
          );
        },
        size: 180,
      },
      {
        accessorKey: "role",
        header: ({ column }) => (
          <DataGridColumnHeader column={column} label={t("sessions.role")} />
        ),
        cell: ({ row }) => (
          <span className="block truncate text-sm" title={row.original.role}>
            {row.original.role}
          </span>
        ),
        size: 120,
      },
      {
        accessorKey: "createdAt",
        header: ({ column }) => (
          <DataGridColumnHeader
            column={column}
            label={t("sessions.createdAt")}
          />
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
        accessorKey: "expiresAt",
        header: ({ column }) => (
          <DataGridColumnHeader
            column={column}
            label={t("sessions.expiresAt")}
          />
        ),
        cell: ({ row }) => {
          const value = formatEpoch(row.original.expiresAt, locale);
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
        header: () => (
          <span className="block text-right">{t("sessions.actions")}</span>
        ),
        cell: ({ row }) => {
          const session = row.original;
          // EDG-227: the revoke action is on every visible row. The caller's
          // current session keeps its disabled rendering with the logout
          // hint; a session the caller cannot revoke follows the same rule,
          // each with the reason the console really knows (EDG-115 and the
          // server's `revocable` keep the decision).
          if (session.current) {
            return (
              <div className="flex justify-end">
                <ReasonedButton
                  reason={t("sessions.currentHint")}
                  size="sm"
                  variant="outline"
                >
                  {t("sessions.revoke")}
                </ReasonedButton>
              </div>
            );
          }
          if (!session.revocable) {
            const reason = session.isRoot
              ? t("sessions.reasonRoot")
              : session.role === "admin"
                ? t("sessions.reasonAdmin")
                : t("sessions.reasonNotYours");
            return (
              <div className="flex justify-end">
                <ReasonedButton reason={reason} size="sm" variant="outline">
                  {t("sessions.revoke")}
                </ReasonedButton>
              </div>
            );
          }
          return (
            <div className="flex justify-end">
              <Button
                onClick={() => setRevoking(session)}
                size="sm"
                variant="outline"
              >
                {t("sessions.revoke")}
              </Button>
            </div>
          );
        },
        size: 112,
      },
    ],
    [locale, t],
  );

  // Local, case-insensitive filter over username and role; an empty term
  // (or only whitespace) shows every session.
  const filteredSessions = React.useMemo(() => {
    const term = search.trim().toLowerCase();
    if (!term) return sessions;
    return sessions.filter((session) =>
      [session.username, session.role].some((field) =>
        field.toLowerCase().includes(term),
      ),
    );
  }, [search, sessions]);

  const { table } = useDataTable<AdminSession>({
    columns,
    data: filteredSessions,
    initialState: { pagination: { pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE } },
  });

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center gap-2">
        <Input
          aria-label={t("sessions.search")}
          className="max-w-xs"
          onChange={(event) => {
            setSearch(event.target.value);
            table.setPageIndex(0);
          }}
          placeholder={t("sessions.search")}
          value={search}
        />
        <div className="ml-auto">
          <Button
            onClick={() => void sessionsQuery.refetch()}
            variant="outline"
          >
            <RefreshCwIcon />
            {t("overview.refresh")}
          </Button>
        </div>
      </div>

      {sessionsQuery.loading && (
        <p className="text-sm text-foreground" role="status">
          {t("sessions.loading")}
        </p>
      )}
      {sessionsQuery.error && (
        <div className="flex items-center justify-between gap-3">
          <p className="text-sm text-destructive" role="alert">
            {t("sessions.loadError")}
          </p>
          <Button
            onClick={() => void sessionsQuery.refetch()}
            size="sm"
            variant="outline"
          >
            {t("sessions.retry")}
          </Button>
        </div>
      )}
      <StaleNotice since={sessionsQuery.staleSince} />
      {truncated && (
        <p className="text-sm text-muted-foreground">
          {t("sessions.truncated")}
        </p>
      )}
      {sessionsQuery.data && (
        <DataGrid
          elasticColumnId="username"
          emptyText={
            search.trim() ? t("sessions.noResults") : t("sessions.empty")
          }
          fixedLayout
          table={table}
        />
      )}

      {revoking && (
        <ConfirmDialog
          action={() =>
            apiJson(
              apiKey,
              `/api/admin/sessions/${encodeURIComponent(revoking.id)}`,
              { method: "DELETE" },
            )
          }
          cancelLabel={t("sessions.cancel")}
          confirmLabel={t("sessions.revoke")}
          describeError={(reason) => reason.message || t("sessions.revokeError")}
          description={t("sessions.revokeDescription").replace(
            "{username}",
            revoking.username,
          )}
          key={revoking.id}
          onClose={() => setRevoking(null)}
          onDone={() => void invalidate()}
          pendingLabel={t("sessions.revoking")}
          title={t("sessions.revokeTitle")}
        />
      )}
    </div>
  );
}
