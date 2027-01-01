import { Button } from "@edger/ui/components/ui/button";
import { CircleAlertIcon } from "@edger/ui/icons/lucide";
import { cn } from "@edger/ui/lib/utils";
import * as React from "react";

import type { RuntimeWorker } from "../lib/api";
import { useI18n } from "../lib/i18n";
import { missingPermission } from "../lib/permissions";
import type { LiveQuery } from "../lib/live-query";

/** The health dot of one running version, as the list and the Deployments
 * card show it. */
export function Health({ health }: { health?: RuntimeWorker["health"] }) {
  const { t } = useI18n();
  const status = health?.status ?? "unobserved";
  const color =
    status === "healthy"
      ? "bg-emerald-500"
      : status === "failing"
        ? "bg-destructive"
        : status === "degraded"
          ? "bg-amber-500"
          : "bg-muted-foreground/40";
  return (
    <span className="inline-flex items-center gap-2 text-sm">
      <span className={`size-2 rounded-full ${color}`} />
      <span className="inline-block first-letter:uppercase">
        {status === "healthy"
          ? t("workers.health.healthy")
          : status === "failing"
            ? t("workers.health.failing")
            : status === "degraded"
              ? t("workers.health.degraded")
              : t("workers.health.unobserved")}
      </span>
    </span>
  );
}

// The text only changes with the time of the last good read, so a screen
// reader announces it once and not at every failed attempt.
export function StaleNotice({ since }: { since: number | undefined }) {
  const { locale, t } = useI18n();
  if (since === undefined) return null;
  return (
    <p className="flex items-center gap-2 text-sm" role="alert">
      <CircleAlertIcon className="size-4 shrink-0 text-amber-600" />
      {t("live.stale").replace(
        "{time}",
        new Date(since).toLocaleString(locale),
      )}
    </p>
  );
}

/**
 * Forgets the refusal of a form when one of its `values` changes: it spoke of what was
 * sent. The caller always gives the same number of values.
 */
export function useForgetRefusal(
  mutation: { isError: boolean; reset(): void },
  values: readonly unknown[],
): void {
  const latest = React.useRef(mutation);
  latest.current = mutation;
  React.useEffect(() => {
    if (latest.current.isError) latest.current.reset();
  }, values);
}

/**
 * Why an action failed. The focus goes to it, except from where the person is
 * writing or from a dialog that is open over it.
 */
export function ActionError({
  children,
  className,
  error,
}: {
  children: React.ReactNode;
  className?: string;
  /** Nothing is shown without it. Another failure is another object. */
  error: unknown;
}) {
  const message = React.useRef<HTMLDivElement>(null);
  React.useEffect(() => {
    if (!error || !message.current) return;
    const active = document.activeElement;
    if (active?.matches("input, select, textarea")) return;
    const dialog = document.querySelector('[role="dialog"]');
    if (dialog && !dialog.contains(message.current)) return;
    message.current.focus();
  }, [error]);
  if (!error) return null;
  return (
    <div
      className={cn(
        "rounded-sm text-sm break-words text-destructive outline-none focus-visible:ring-2 focus-visible:ring-ring",
        className,
      )}
      ref={message}
      role="alert"
      tabIndex={-1}
    >
      {children}
    </div>
  );
}

/** What went wrong with the read of a screen that nothing repeats, with a button that does. */
export function FailedRead({
  message,
  query,
}: {
  /** Says why there is nothing to show. With data, the notice of outdated data takes its place. */
  message(error: Error): string;
  query: LiveQuery<unknown>;
}) {
  const { t } = useI18n();
  if (!query.error && query.staleSince === undefined) return null;
  return (
    <div className="flex flex-wrap items-center justify-between gap-3">
      <LoadError messages={[query.error && message(query.error)]} />
      <StaleNotice since={query.staleSince} />
      <Button onClick={() => void query.refetch()} size="sm" variant="outline">
        {t("live.retry")}
      </Button>
    </div>
  );
}

/** The whole screen of a credential that lacks its permission. */
export function MissingPermission({ permission }: { permission: string }) {
  const { locale, t } = useI18n();
  return (
    <p className="text-sm text-muted-foreground">
      {missingPermission(locale, t, permission)}
    </p>
  );
}

/** Why there is nothing to show yet; equal messages appear once. */
export function LoadError({
  messages,
}: {
  messages: Array<string | undefined>;
}) {
  const known = [...new Set(messages.filter(Boolean))];
  if (known.length === 0) return null;
  return (
    <p className="text-sm text-destructive" role="alert">
      {known.join(" · ")}
    </p>
  );
}
