import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@edger/ui/components/ui/dropdown-menu";
import {
  ExternalLinkIcon,
  FolderOpenIcon,
  HeartPulseIcon,
  KeyRoundIcon,
  MoreVerticalIcon,
  PowerOffIcon,
  RotateCcwIcon,
  ScrollTextIcon,
  ShieldCheckIcon,
  Trash2Icon,
} from "@edger/ui/icons/lucide";
import * as React from "react";

import {
  apiJson,
  can,
  canChangeApp,
  type Principal,
  type RuntimeData,
  workerUrl,
  type Worker,
} from "../lib/api";
import { fill, useI18n } from "../lib/i18n";
import { versionActions } from "../lib/versions";
import { ConfirmDialog } from "./confirm-dialog";
import { RetiredVersions } from "./deploy-result";
import { ActionError } from "./live-state";
import { ReasonedButton } from "./reasoned-button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@edger/ui/components/ui/tooltip";

// The actions one version of an app offers, mounted by the Deployments
// screen (EDG-221): the mutations, the dialogs that confirm what cannot be
// undone, and the row controls. The list of applications has no version
// action of its own; everything that changes a version runs here, on the
// page of the app.

export type PromotedWorker = {
  name: string;
  retired?: string[];
  retireError?: string;
  version: string;
};

/** A dialog's target: the version and the versions of its app, which the
 * confirmation text needs to say what answers after the change. */
type DialogTarget = { versions: Worker[]; worker: Worker };

export type VersionActionsApi = ReturnType<typeof useVersionActions>;

// The screen that is mounted with the version actions registers the way to
// forget its notice here, so an action taken outside the screen — the
// publish dialog in the header of the app page — can clear what the last
// change of default said (EDG-221).
let clearShownNotices: (() => void) | null = null;

/** Makes the mounted screen forget the notice of its last action. */
export function clearVersionActionNotices() {
  clearShownNotices?.();
}

/**
 * The state of the version actions of one credential: the error, the notice
 * of a promotion, and the requests. `onChanged` runs after every change so
 * the caller reads the runtime and the screen's own data again.
 */
export function useVersionActions({
  apiKey,
  onChanged,
}: {
  apiKey: string;
  onChanged(): Promise<void>;
}) {
  const queryClient = useQueryClient();
  const [actionError, setActionError] = React.useState<Error | null>(null);
  const [promoted, setPromoted] = React.useState<PromotedWorker | null>(null);
  const [deleteTarget, setDeleteTarget] =
    React.useState<DialogTarget | null>(null);
  const [disableTarget, setDisableTarget] =
    React.useState<DialogTarget | null>(null);
  // The dialogs run their own mutation; this keeps the screen's busy state
  // true while one runs, so every version button stays off.
  const [dialogBusy, setDialogBusy] = React.useState(false);
  function clearNotices() {
    setActionError(null);
    setPromoted(null);
  }
  // The publish dialog is in the header, outside this screen: this lets it
  // make the screen forget its notice when a publish changes what answers
  // (EDG-221). Only one screen with actions is mounted at a time.
  React.useEffect(() => {
    clearShownNotices = clearNotices;
    return () => {
      if (clearShownNotices === clearNotices) clearShownNotices = null;
    };
  }, []);
  async function refresh() {
    await onChanged();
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
    onSuccess: refresh,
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
      await refresh();
    },
    onError: setActionError,
  });
  return {
    actionError,
    /** An action runs: the screens turn every version button off (EDG-221). */
    busy:
      dialogBusy ||
      promoteMutation.isPending ||
      toggleMutation.isPending,
    clearNotices,
    /** The promotion notice of the last success, shown by the screen. */
    promoted,
    /** The promotion of the go-back dialog: the same request, awaited so the
     * dialog can show the answer. */
    promoteRequest: (worker: Worker) => promoteMutation.mutateAsync(worker),
    refresh,
    requestDelete: (worker: Worker, versions: Worker[]) =>
      setDeleteTarget({ versions, worker }),
    requestDisable: (worker: Worker, versions: Worker[]) =>
      setDisableTarget({ versions, worker }),
    toggle: (worker: Worker, enable: boolean) =>
      toggleMutation.mutate({ enable, worker }),
    _dialogs: {
      deleteTarget,
      disableTarget,
      setDeleteTargetNull: () => setDeleteTarget(null),
      setDisableTargetNull: () => setDisableTarget(null),
      setDialogBusy,
    },
  };
}

/** The error and the promotion notice of the actions, above the screen's
 * list, as the Workers list has always shown them. */
export function VersionActionNotices({ api }: { api: VersionActionsApi }) {
  const { t } = useI18n();
  return (
    <>
      <ActionError className="rounded-lg border border-destructive/30 bg-destructive/10 p-3 text-red-700 dark:text-destructive" error={api.actionError}>
        {api.actionError?.message}
      </ActionError>
      {api.promoted && (
        <div className="rounded-lg border p-3 text-sm" role="status">
          <p>
            {fill(t("workers.promoted"), {
              name: api.promoted.name,
              version: api.promoted.version,
            })}
          </p>
          <RetiredVersions
            retired={api.promoted.retired}
            retireError={api.promoted.retireError}
          />
        </div>
      )}
    </>
  );
}

/** The two dialogs the row menu opens: the delete and the disable that stops
 * answering. Every screen that mounts the menu mounts these too. */
export function VersionActionDialogs({
  apiKey,
  api,
}: {
  apiKey: string;
  api: VersionActionsApi;
}) {
  const { t } = useI18n();
  const { deleteTarget, disableTarget } = api._dialogs;
  const deleteActions = deleteTarget
    ? versionActions(deleteTarget.worker, deleteTarget.versions)
    : undefined;
  const deleteDescription = (() => {
    if (!deleteTarget) return "";
    const text = fill(t("workers.delete.description"), {
      name: deleteTarget.worker.name,
      version: deleteTarget.worker.version,
    });
    if (deleteActions?.isOnlyVersion)
      return `${text} ${t("workers.delete.onlyVersion")}`;
    if (deleteActions?.isDefault)
      return deleteActions.nextDefault
        ? `${text} ${fill(t("workers.delete.isDefaultNext"), {
            name: deleteTarget.worker.name,
            nextDefault: deleteActions.nextDefault,
          })}`
        : `${text} ${fill(t("workers.delete.isDefaultNone"), {
            name: deleteTarget.worker.name,
          })}`;
    return text;
  })();
  const run = <T,>(action: () => Promise<T>): (() => Promise<T>) => async () => {
    api._dialogs.setDialogBusy(true);
    try {
      return await action();
    } finally {
      api._dialogs.setDialogBusy(false);
    }
  };
  return (
    <>
      {deleteTarget && (
        <ConfirmDialog
          action={run(() =>
            apiJson(
              apiKey,
              `/api/admin/workers/${encodeURIComponent(deleteTarget.worker.name)}?version=${encodeURIComponent(deleteTarget.worker.version)}`,
              { method: "DELETE" },
            ),
          )}
          cancelLabel={t("workers.confirm.cancel")}
          confirmLabel={t("workers.confirm.delete")}
          description={deleteDescription}
          key={`${deleteTarget.worker.name}@${deleteTarget.worker.version}`}
          onClose={api._dialogs.setDeleteTargetNull}
          onDone={() => {
            api.clearNotices();
            void api.refresh();
          }}
          title={t("workers.delete.title")}
        />
      )}
      {disableTarget && (
        <ConfirmDialog
          action={run(() =>
            apiJson(
              apiKey,
              `/api/admin/workers/${encodeURIComponent(disableTarget.worker.name)}/disable?version=${encodeURIComponent(disableTarget.worker.version)}`,
              { method: "POST" },
            ),
          )}
          cancelLabel={t("workers.confirm.cancel")}
          confirmLabel={t("workers.confirm.disable")}
          description={fill(t("workers.disable.description"), {
            name: disableTarget.worker.name,
            version: disableTarget.worker.version,
          })}
          key={`${disableTarget.worker.name}@${disableTarget.worker.version}`}
          onClose={api._dialogs.setDisableTargetNull}
          onDone={() => {
            api.clearNotices();
            void api.refresh();
          }}
          title={t("workers.disable.title")}
        />
      )}
    </>
  );
}

/** An icon button with a tooltip label, or off with its reason. */
export function ActionButton({
  busy = false,
  children,
  label,
  reason,
  ...props
}: React.ComponentProps<typeof Button> & {
  busy?: boolean;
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
            disabled={busy}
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

/** A menu item the version rules refuse stays there, disabled, saying why in
 * its accessible description (EDG-221, the pattern of EDG-227). */
function ReasonedMenuItem({
  destructive = false,
  icon,
  label,
  onClick,
  reason,
}: {
  destructive?: boolean;
  icon: React.ReactNode;
  label: string;
  onClick(): void;
  /** Absent means the item is possible. */
  reason?: string;
}) {
  const id = React.useId();
  if (!reason)
    return (
      <DropdownMenuItem
        variant={destructive ? "destructive" : undefined}
        onClick={onClick}
      >
        {icon}
        {label}
      </DropdownMenuItem>
    );
  return (
    <DropdownMenuItem
      aria-describedby={id}
      disabled
      variant={destructive ? "destructive" : undefined}
    >
      {icon}
      {label}
      <span
        aria-hidden
        className="ml-auto text-xs text-muted-foreground"
        id={id}
      >
        {reason}
      </span>
    </DropdownMenuItem>
  );
}

/**
 * The controls of one version: the "..." menu, with the rules the list has
 * always applied. A refusal of the version rules is there, disabled, with
 * the reason; a permission the credential lacks still takes the item out,
 * as it always did. The page of the app sets the default with its own
 * button, so "Set as default" is not in this menu.
 */
export function VersionRowActions({
  api,
  busy = false,
  data,
  onOpen,
  testId,
  versions,
  worker,
}: {
  api: VersionActionsApi;
  /** Turns every control off while another action runs. */
  busy?: boolean;
  data: RuntimeData;
  /** Opens the screen of one version. */
  onOpen(
    worker: { name: string; version: string },
    view: "files" | "logs" | "observability" | "secrets",
  ): void;
  /** Marks the card area of this version, where the screen has no row. */
  testId?: string;
  versions: Worker[];
  worker: Worker;
}) {
  const { t } = useI18n();
  const principal: Principal = data.principal;
  const canBrowseFiles = can(principal, "files:read");
  const canReadSecrets = can(principal, "secrets:read");
  const canObserve = can(principal, "observability:read");
  const canDeletePermission = can(principal, "workers:delete");
  const actions = versionActions(worker, versions);
  const showObservability = canObserve;
  const showToggle = canChangeApp(principal, "workers:toggle", worker.name);
  const showDelete = canDeletePermission;
  const url = workerUrl(worker, data.appsUrl);
  const noUrl =
    worker.name === "cpanel"
      ? t("workers.action.openUrl.console")
      : worker.status === "disabled"
        ? t("workers.action.openUrl.disabled")
        : url === null
          ? t("workers.action.openUrl.none")
          : undefined;
  const openUrl = () => {
    if (url) window.open(url, "_blank", "noopener,noreferrer");
  };
  const isCore = worker.origin !== "user";
  const coreReason = isCore ? t("workers.menu.reason.core") : undefined;
  return (
    <div className="flex justify-end" data-testid={testId}>
      {/* The menu always answers: "Open this version" belongs to every
          credential, even one that may do nothing else. */}
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <Button
              aria-label={t("workers.actions.aria")}
              disabled={busy}
              size="icon-sm"
              variant="ghost"
            />
          }
        >
          <MoreVerticalIcon />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-44 whitespace-nowrap">
          <ReasonedMenuItem
            icon={<ExternalLinkIcon />}
            label={t("deployments.menu.open")}
            reason={noUrl}
            onClick={openUrl}
          />
          {canBrowseFiles && (
            <DropdownMenuItem onClick={() => onOpen(worker, "files")}>
              <FolderOpenIcon />
              {t("deployments.menu.files")}
            </DropdownMenuItem>
          )}
          {showObservability && (
            <>
              <DropdownMenuItem onClick={() => onOpen(worker, "observability")}>
                <HeartPulseIcon />
                {t("workers.menu.observability")}
              </DropdownMenuItem>
              <DropdownMenuItem onClick={() => onOpen(worker, "logs")}>
                <ScrollTextIcon />
                {t("workers.menu.viewLogs")}
              </DropdownMenuItem>
            </>
          )}
          {canReadSecrets && (
            <DropdownMenuItem onClick={() => onOpen(worker, "secrets")}>
              <KeyRoundIcon />
              {t("secrets.tab")}
            </DropdownMenuItem>
          )}
          {(showToggle || showDelete) && <DropdownMenuSeparator />}
          {showToggle &&
            (worker.status === "disabled" ? (
              <DropdownMenuItem onClick={() => api.toggle(worker, true)}>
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
                    ? api.requestDisable(worker, versions)
                    : api.toggle(worker, false)
                }
              >
                <PowerOffIcon />
                {t("workers.menu.disableVersion")}
              </DropdownMenuItem>
            ))}
          {showToggle && showDelete && <DropdownMenuSeparator />}
          {showDelete && (
            <ReasonedMenuItem
              destructive
              icon={<Trash2Icon />}
              label={t("workers.menu.deleteVersion")}
              reason={coreReason}
              onClick={() => api.requestDelete(worker, versions)}
            />
          )}
        </DropdownMenuContent>
      </DropdownMenu>
    </div>
  );
}
