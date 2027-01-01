import { Tabs, TabsList, TabsTrigger } from "@edger/ui/components/ui/tabs";
import * as React from "react";

import { can, type Principal } from "../lib/api";
import { fill, useI18n } from "../lib/i18n";

// The frame of the two screens of one app (EDG-221): the breadcrumb that
// replaces the title in the header and the segmented tabs Metrics and
// Deployments. One component for both screens, so the frame is the same in
// each and the permission rule for Metrics lives in one place.

export function AppBreadcrumb({
  appName,
  href,
  onOpenWorkers,
}: {
  appName: string;
  /** The address of the list, for a new tab. */
  href: string;
  /** Goes back to the list of apps. */
  onOpenWorkers(): void;
}) {
  const { t } = useI18n();
  return (
    <nav aria-label={t("deployments.breadcrumb")} className="min-w-0">
      <ol className="flex min-w-0 items-center gap-2 text-sm">
        <li className="shrink-0">
          <a
            className="text-muted-foreground hover:text-foreground"
            href={href}
            onClick={(event) => {
              if (event.metaKey || event.ctrlKey) return;
              event.preventDefault();
              onOpenWorkers();
            }}
          >
            {t("nav.workers")}
          </a>
        </li>
        <li aria-hidden className="text-muted-foreground">
          /
        </li>
        <li className="min-w-0">
          <h1 className="truncate font-medium">
            {appName}
          </h1>
        </li>
      </ol>
    </nav>
  );
}

/**
 * The tabs of the page of an app. One that the credential may not open is
 * there, disabled, and its reason is the description that a screen reader
 * says and the title that the pointer shows.
 */
export function AppTabs({
  onOpen,
  principal,
  view,
}: {
  onOpen(view: "deployments" | "metrics"): void;
  principal: Principal;
  view: "deployments" | "metrics";
}) {
  const { t } = useI18n();
  const id = React.useId();
  const tabs = [
    {
      label: t("nav.metrics"),
      permission: "observability:read",
      view: "metrics",
    },
    {
      label: t("deployments.tab"),
      permission: "workers:read",
      view: "deployments",
    },
  ].map((tab) => ({
    ...tab,
    reason: can(principal, tab.permission)
      ? undefined
      : fill(t("access.missing"), { permission: tab.permission }),
  }));
  return (
    <>
      <Tabs
        className="max-w-full overflow-x-auto"
        value={view}
        onValueChange={(value) => onOpen(value as "deployments" | "metrics")}
      >
        <TabsList variant="segmented">
          {tabs.map((tab) => (
            <TabsTrigger
              aria-describedby={tab.reason && `${id}-${tab.view}`}
              // The pointer has to reach it to show the title.
              className="disabled:pointer-events-auto aria-disabled:pointer-events-auto"
              disabled={tab.reason !== undefined}
              key={tab.view}
              title={tab.reason}
              value={tab.view}
            >
              {tab.label}
            </TabsTrigger>
          ))}
        </TabsList>
      </Tabs>
      {tabs.map(
        (tab) =>
          tab.reason && (
            <span className="sr-only" id={`${id}-${tab.view}`} key={tab.view}>
              {tab.reason}
            </span>
          ),
      )}
    </>
  );
}
