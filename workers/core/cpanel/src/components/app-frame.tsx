import { Tabs, TabsList, TabsTrigger } from "@edger/ui/components/ui/tabs";
import * as React from "react";

import { can, type Principal } from "../lib/api";
import { fill, useI18n } from "../lib/i18n";

// The frame of the screens of one app (EDG-221): the breadcrumb that replaces
// the title in the header, and the tabs. One component for all of them, so the
// frame is the same and the rule of each tab is in one place.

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
 * says and the title that the pointer shows. The Data tab opens with either
 * of the two reads its cards need. The Settings tab exists only while the
 * installation has one of the two routing features on: with both off there
 * is nothing to configure, so the tab is not drawn at all.
 */
export function AppTabs({
  onOpen,
  principal,
  routingEnabled,
  view,
}: {
  onOpen(view: "data" | "deployments" | "metrics" | "settings"): void;
  principal: Principal;
  /** Whether the installation has tenant or weighted routing on. */
  routingEnabled: boolean;
  view: "data" | "deployments" | "metrics" | "settings";
}) {
  const { t } = useI18n();
  const id = React.useId();
  const missing = (permission: string) =>
    can(principal, permission)
      ? undefined
      : fill(t("access.missing"), { permission });
  const tabs: {
    label: string;
    /** Why this account cannot open it. */
    reason?: string;
    view: "data" | "deployments" | "metrics" | "settings";
  }[] = [
    {
      label: t("nav.metrics"),
      reason: missing("observability:read"),
      view: "metrics",
    },
    {
      label: t("deployments.tab"),
      reason: missing("workers:read"),
      view: "deployments",
    },
    {
      label: t("data.tab"),
      // The screen asks each card's permission itself: the tab is on when
      // either of the two reads is open, and the card that lacks its own
      // says so.
      reason:
        can(principal, "files:read") || can(principal, "secrets:read")
          ? undefined
          : t("data.tab.reason"),
      view: "data",
    },
    ...(routingEnabled
      ? [
          {
            label: t("nav.settings"),
            reason: missing("workers:read"),
            view: "settings" as const,
          },
        ]
      : []),
  ];
  return (
    <>
      <Tabs
        className="max-w-full overflow-x-auto"
        value={view}
        onValueChange={(value) =>
          onOpen(value as "data" | "deployments" | "metrics" | "settings")
        }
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
