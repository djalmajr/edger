import * as React from "react";
import {
  Bar,
  BarChart,
  CartesianGrid,
  Line,
  LineChart,
  XAxis,
  YAxis,
} from "recharts";

import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import {
  ChartContainer,
  ChartTooltip,
  ChartTooltipContent,
  type ChartConfig,
} from "@edger/ui/components/ui/chart";
import { Skeleton } from "@edger/ui/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@edger/ui/components/ui/table";
import {
  ActivityIcon,
  CircleAlertIcon,
  GaugeIcon,
  MonitorIcon,
  NetworkIcon,
} from "@edger/ui/icons/lucide";

import { apiJson } from "../lib/api";
import { fill, useI18n } from "../lib/i18n";
import { useLiveQuery } from "../lib/live-query";
import {
  formatBytes,
  formatCompact,
  formatCount,
} from "../lib/format";
import type { MetricsRange } from "../lib/route";
import { FailedRead } from "./live-state";
import { MetricCard } from "./metric-card";

// The screen of the access statistics (EDG-218): what `GET
// /api/admin/observability/access` answers, as cards, charts and lists. One
// component for both addresses: with `app` it shows that app, without it
// every app the credential reads, added up, with the apps table on top. It
// does not know where it is shown.

type StatusCounts = {
  "2xx": number;
  "3xx": number;
  "4xx": number;
  "5xx": number;
};

type AccessPoint = {
  bytes: number;
  p95: number | null;
  start: string;
  status: StatusCounts;
  visitors: number | null;
};

type AccessApp = {
  bytes: number;
  errors: number;
  name: string;
  namespace: string | null;
  requests: number;
  visitors: number;
};

type TopRow = { key: string; requests: number };

export type AccessStats = {
  apps?: AccessApp[];
  enabled: boolean;
  points: AccessPoint[];
  range: MetricsRange;
  recordedSince: string | null;
  since: string;
  top: {
    countries: TopRow[];
    devices: TopRow[];
    paths: TopRow[];
    referrers: TopRow[];
  };
  totals: {
    bytes: number;
    durationMs: { p50: number | null; p95: number | null; p99: number | null };
    requests: number;
    status: StatusCounts;
    visitors: number;
  };
  until: string;
};

const RANGES: MetricsRange[] = ["24h", "7d", "30d"];

const CARD_ICONS = {
  bandwidth: NetworkIcon,
  errors: CircleAlertIcon,
  p50: GaugeIcon,
  p95: GaugeIcon,
  requests: ActivityIcon,
  visitors: MonitorIcon,
} as const;

const DEVICE_KEYS: Record<string, "metrics.device.bot" | "metrics.device.desktop" | "metrics.device.mobile" | "metrics.device.other" | "metrics.device.tablet"> = {
  bot: "metrics.device.bot",
  desktop: "metrics.device.desktop",
  mobile: "metrics.device.mobile",
  other: "metrics.device.other",
  tablet: "metrics.device.tablet",
};

function formatPercent(locale: string, value: number) {
  return new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }).format(
    value,
  );
}

/** The share bar of a top list: the width says the share, nothing else. */
function ShareBar({ percent }: { percent: number }) {
  return (
    <div aria-hidden className="h-1 w-full overflow-hidden rounded-full bg-muted">
      <div
        className="h-full bg-primary"
        style={{ width: `${Math.max(percent, 2)}%` }}
      />
    </div>
  );
}

function TopList({
  emptyText,
  mono,
  renderKey,
  rows,
  title,
  total,
}: {
  emptyText: string;
  /** Keys of a list are paths or hosts: they keep their spelling. */
  mono?: boolean;
  renderKey(key: string): string;
  rows: TopRow[];
  title: string;
  /** What the shares divide: the visits of the period. */
  total: number;
}) {
  const { locale, t } = useI18n();
  return (
    <Card>
      <CardHeader>
        <CardTitle>{title}</CardTitle>
      </CardHeader>
      <CardContent>
        {rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">{emptyText}</p>
        ) : (
          <ul className="grid gap-3">
            {rows.map((row) => {
              const percent =
                total > 0 ? (row.requests * 100) / total : 0;
              return (
                <li className="grid gap-1" key={row.key}>
                  <div className="flex items-baseline justify-between gap-3 text-sm">
                    <span className={mono ? "min-w-0 truncate font-mono text-xs" : "min-w-0 truncate"}>
                      {renderKey(row.key)}
                    </span>
                    <span className="text-muted-foreground tabular-nums">
                      {fill(t("metrics.list.count"), {
                        count: formatCount(locale, row.requests),
                        percent: formatPercent(locale, percent),
                      })}
                    </span>
                  </div>
                  <ShareBar percent={percent} />
                </li>
              );
            })}
          </ul>
        )}
      </CardContent>
    </Card>
  );
}

/** A point of the line with a value and none right before or after it. */
export function isAlone(
  points: readonly { p95: number | null }[],
  index: number,
): boolean {
  const has = (at: number) => typeof points[at]?.p95 === "number";
  return has(index) && !has(index - 1) && !has(index + 1);
}

export function AccessMetrics({
  apiKey,
  app,
  basePath,
  onOpenApp,
  onRange,
  range,
}: {
  apiKey: string;
  /** The app to read; absent is every app the credential reads. */
  app?: string;
  /** Where the console is mounted: the links to one app live here. */
  basePath: string;
  onOpenApp(name: string): void;
  onRange(range: MetricsRange): void;
  /** The period the address keeps. */
  range: MetricsRange;
}) {
  const { locale, t } = useI18n();
  const stats$ = useLiveQuery({
    queryKey: ["cpanel", "access", apiKey, app ?? null, range],
    queryFn: () =>
      apiJson<AccessStats>(
        apiKey,
        `/api/admin/observability/access?${new URLSearchParams({
          range,
          ...(app ? { worker: app } : {}),
        })}`,
      ),
    // Read again on its own while the tab is visible; hidden, it waits.
    refetchInterval: 30000,
  });
  const data = stats$.data;
  const emptyText = t("metrics.list.empty");

  const rangeControls = (
    <div
      aria-label={t("metrics.range.label")}
      className="flex flex-wrap items-center gap-1"
      role="group"
    >
      {RANGES.map((value) => (
        <Button
          aria-pressed={value === range}
          key={value}
          onClick={() => value !== range && onRange(value)}
          size="sm"
          variant={value === range ? "secondary" : "ghost"}
        >
          {t(`metrics.range.${value}`)}
        </Button>
      ))}
    </div>
  );

  // Off is the whole screen: the option is the message, nothing else.
  if (data && !data.enabled) {
    return (
      <p className="text-sm text-muted-foreground" role="status">
        {t("metrics.off")}
      </p>
    );
  }

  return (
    <div className="grid gap-4">
      {rangeControls}
      <FailedRead message={(error) => error.message} query={stats$} />
      {stats$.loading && (
        <>
          <p className="sr-only" role="status">
            {t("metrics.loading")}
          </p>
          <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
            {(
              ["requests", "visitors", "bandwidth", "errors", "p50", "p95"] as const
            ).map((card) => (
              <MetricCard
                icon={CARD_ICONS[card]}
                key={card}
                label={t(`metrics.card.${card}`)}
              />
            ))}
          </div>
          <Skeleton className="h-72 w-full" />
          <Skeleton className="h-72 w-full" />
          <div className="grid gap-4 lg:grid-cols-2">
            <Skeleton className="h-40 w-full" />
            <Skeleton className="h-40 w-full" />
            <Skeleton className="h-40 w-full" />
            <Skeleton className="h-40 w-full" />
          </div>
        </>
      )}
      {data && data.enabled && (
        <Stats
          app={app}
          basePath={basePath}
          data={data}
          emptyText={emptyText}
          locale={locale}
          onOpenApp={onOpenApp}
        />
      )}
    </div>
  );
}

function Stats({
  app,
  basePath,
  data,
  emptyText,
  locale,
  onOpenApp,
}: {
  app?: string;
  basePath: string;
  data: AccessStats;
  emptyText: string;
  locale: string;
  onOpenApp(name: string): void;
}) {
  const { t } = useI18n();
  const totals = data.totals;
  const errors = totals.status["5xx"];
  const share = (part: number) =>
    totals.requests > 0 ? (part * 100) / totals.requests : 0;
  const milliseconds = (value: number | null) =>
    value === null ? t("observability.noData") : `${formatCount(locale, value)} ms`;

  // A point of 30 days is a whole day in UTC (`start` = 00:00Z, see the
  // contract): the tooltip and the screen-reader table say that calendar
  // day, never the local day it lands on, and the axis has no room for
  // more. Hourly points (24h, 7d) keep the local time; the axis there only
  // has room for the short one.
  const shortOf = new Map<string, string>();
  const chartData = data.points.map((point) => {
    const date = new Date(point.start);
    const at =
      data.range === "30d"
        ? date.toLocaleDateString(locale, {
            day: "2-digit",
            month: "2-digit",
            timeZone: "UTC",
          })
        : date.toLocaleString(locale);
    if (data.range === "7d") {
      shortOf.set(
        at,
        `${date.toLocaleDateString(locale, { weekday: "short" })} ${date.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" })}`,
      );
    } else if (data.range === "24h") {
      shortOf.set(
        at,
        date.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" }),
      );
    }
    // 30 days: the axis says the same UTC date as the tooltip.
    return {
      at,
      p95: point.p95,
      s2xx: point.status["2xx"],
      s3xx: point.status["3xx"],
      s4xx: point.status["4xx"],
      s5xx: point.status["5xx"],
    };
  });
  const statusConfig = {
    s2xx: { color: "var(--chart-2)", label: "2xx" },
    s3xx: { color: "var(--chart-1)", label: "3xx" },
    s4xx: { color: "var(--chart-3)", label: "4xx" },
    s5xx: { color: "var(--chart-5)", label: "5xx" },
  } satisfies ChartConfig;
  const p95Config = {
    p95: { color: "var(--chart-4)", label: t("metrics.card.p95") },
  } satisfies ChartConfig;
  const short = (at: string) => shortOf.get(at) ?? at;

  // A country shown by its name in the screen's language, with the code
  // that identifies it; no flag emoji.
  const countryNames = React.useMemo(() => {
    try {
      return new Intl.DisplayNames([locale], { type: "region" });
    } catch {
      return null;
    }
  }, [locale]);
  const countryLabel = (code: string) => {
    let name: string | undefined;
    try {
      name = countryNames?.of(code);
    } catch {
      name = undefined;
    }
    return name && name !== code ? `${name} (${code})` : code;
  };
  const deviceLabel = (key: string) =>
    key in DEVICE_KEYS ? t(DEVICE_KEYS[key]) : key;

  // Nothing says the screen started empty and filled up: say when the
  // recording started when that is after the start of the period.
  const startedNote =
    data.recordedSince &&
    new Date(data.recordedSince).getTime() > new Date(data.since).getTime()
      ? fill(t("metrics.startedSince"), {
          time: new Date(data.recordedSince).toLocaleString(locale),
        })
      : null;

  return (
    <>
      {!app && data.apps && (
        <Card>
          <CardHeader>
            <CardTitle>{t("metrics.apps.title")}</CardTitle>
          </CardHeader>
          <CardContent>
            {data.apps.length === 0 ? (
              <p className="text-sm text-muted-foreground">{emptyText}</p>
            ) : (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>{t("metrics.apps.name")}</TableHead>
                    <TableHead>{t("metrics.card.requests")}</TableHead>
                    <TableHead>{t("metrics.card.bandwidth")}</TableHead>
                    <TableHead>{t("metrics.card.errors")}</TableHead>
                    <TableHead>{t("metrics.card.visitors")}</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {data.apps.map((row) => (
                    <TableRow
                      key={`${row.namespace ?? ""}/${row.name}`}
                    >
                      <TableCell>
                        <a
                          aria-label={fill(t("metrics.appDescription"), {
                            app: row.name,
                          })}
                          className="font-medium"
                          href={`${basePath}/workers/${encodeURIComponent(row.name)}/metrics${
                            data.range === "24h" ? "" : `?range=${data.range}`
                          }`}
                          onClick={(event) => {
                            if (event.metaKey || event.ctrlKey) return;
                            event.preventDefault();
                            onOpenApp(row.name);
                          }}
                        >
                          {row.name}
                        </a>
                        {row.namespace && (
                          <span className="text-muted-foreground">
                            {" "}
                            · {row.namespace}
                          </span>
                        )}
                      </TableCell>
                      <TableCell className="tabular-nums">
                        {formatCompact(locale, row.requests)}
                      </TableCell>
                      <TableCell className="tabular-nums">
                        {formatBytes(row.bytes, locale)}
                      </TableCell>
                      <TableCell className="tabular-nums">
                        {formatCount(locale, row.errors)}
                      </TableCell>
                      <TableCell className="tabular-nums">
                        {formatCompact(locale, row.visitors)}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </CardContent>
        </Card>
      )}
      <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
        <MetricCard
          icon={CARD_ICONS.requests}
          label={t("metrics.card.requests")}
          value={formatCompact(locale, totals.requests)}
          valueTitle={formatCount(locale, totals.requests)}
        />
        <MetricCard
          description={t("metrics.visitors.note")}
          icon={CARD_ICONS.visitors}
          label={t("metrics.card.visitors")}
          value={formatCompact(locale, totals.visitors)}
          valueTitle={formatCount(locale, totals.visitors)}
        />
        <MetricCard
          icon={CARD_ICONS.bandwidth}
          label={t("metrics.card.bandwidth")}
          value={formatBytes(totals.bytes, locale)}
          valueTitle={fill(t("metrics.bytesExact"), {
            bytes: formatCount(locale, totals.bytes),
          })}
        />
        <MetricCard
          description={fill(t("metrics.errors.share"), {
            errors: formatCount(locale, errors),
            percent: formatPercent(locale, share(errors)),
            requests: formatCount(locale, totals.requests),
          })}
          icon={CARD_ICONS.errors}
          label={t("metrics.card.errors")}
          value={formatCompact(locale, errors)}
          valueTitle={formatCount(locale, errors)}
        />
        <MetricCard
          icon={CARD_ICONS.p50}
          label={t("metrics.card.p50")}
          value={milliseconds(totals.durationMs.p50)}
        />
        <MetricCard
          icon={CARD_ICONS.p95}
          label={t("metrics.card.p95")}
          value={milliseconds(totals.durationMs.p95)}
        />
      </div>
      <Card>
        <CardHeader>
          <CardTitle>{t("metrics.chart.requests.title")}</CardTitle>
          <CardDescription>{t("metrics.chart.requests.description")}</CardDescription>
        </CardHeader>
        <CardContent>
          <ChartContainer className="h-72 w-full" config={statusConfig}>
            <BarChart data={chartData}>
              <CartesianGrid vertical={false} />
              <XAxis
                axisLine={false}
                dataKey="at"
                minTickGap={24}
                tickFormatter={short}
                tickLine={false}
              />
              <YAxis
                axisLine={false}
                tickFormatter={(value: number) => formatCompact(locale, value)}
                tickLine={false}
                width={44}
              />
              <ChartTooltip content={<ChartTooltipContent />} />
              <Bar dataKey="s2xx" fill="var(--color-s2xx)" stackId="status" />
              <Bar dataKey="s3xx" fill="var(--color-s3xx)" stackId="status" />
              <Bar dataKey="s4xx" fill="var(--color-s4xx)" stackId="status" />
              <Bar dataKey="s5xx" fill="var(--color-s5xx)" stackId="status" />
            </BarChart>
          </ChartContainer>
          {/* The same series as a table, for a screen reader. */}
          <div className="sr-only">
            <Table>
              <caption>{t("metrics.sr.requests")}</caption>
              <TableHeader>
                <TableRow>
                  <TableHead>{t("metrics.sr.time")}</TableHead>
                  <TableHead>2xx</TableHead>
                  <TableHead>3xx</TableHead>
                  <TableHead>4xx</TableHead>
                  <TableHead>5xx</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {chartData.map((row) => (
                  <TableRow key={row.at}>
                    <TableCell>{row.at}</TableCell>
                    <TableCell>{row.s2xx}</TableCell>
                    <TableCell>{row.s3xx}</TableCell>
                    <TableCell>{row.s4xx}</TableCell>
                    <TableCell>{row.s5xx}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>{t("metrics.chart.p95.title")}</CardTitle>
          <CardDescription>{t("metrics.chart.p95.description")}</CardDescription>
        </CardHeader>
        <CardContent>
          <ChartContainer className="h-72 w-full" config={p95Config}>
            <LineChart data={chartData}>
              <CartesianGrid vertical={false} />
              <XAxis
                axisLine={false}
                dataKey="at"
                minTickGap={24}
                tickFormatter={short}
                tickLine={false}
              />
              <YAxis
                axisLine={false}
                tickFormatter={(value: number) => formatCompact(locale, value)}
                tickLine={false}
                width={44}
              />
              <ChartTooltip content={<ChartTooltipContent />} />
              <Line
                dataKey="p95"
                // A line needs two points: one with nothing next to it, as in
                // the first hour of an app, would not be on the screen.
                dot={({ cx, cy, index }) => (
                  <circle
                    cx={cx}
                    cy={cy}
                    data-alone={isAlone(chartData, index) || undefined}
                    fill="var(--color-p95)"
                    key={index}
                    r={isAlone(chartData, index) ? 3 : 0}
                  />
                )}
                isAnimationActive={false}
                stroke="var(--color-p95)"
                strokeWidth={2}
              />
            </LineChart>
          </ChartContainer>
          <div className="sr-only">
            <Table>
              <caption>{t("metrics.sr.p95")}</caption>
              <TableHeader>
                <TableRow>
                  <TableHead>{t("metrics.sr.time")}</TableHead>
                  <TableHead>{t("metrics.card.p95")}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {chartData.map((row) => (
                  <TableRow key={row.at}>
                    <TableCell>{row.at}</TableCell>
                    <TableCell>
                      {row.p95 === null ? t("observability.noData") : `${row.p95} ms`}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        </CardContent>
      </Card>
      <div className="grid gap-4 lg:grid-cols-2">
        <TopList
          emptyText={emptyText}
          mono
          renderKey={(key) => key}
          rows={data.top.paths}
          title={t("metrics.list.pages")}
          total={totals.requests}
        />
        <TopList
          emptyText={emptyText}
          renderKey={countryLabel}
          rows={data.top.countries}
          title={t("metrics.list.countries")}
          total={totals.requests}
        />
        <TopList
          emptyText={emptyText}
          mono
          renderKey={(key) => key}
          rows={data.top.referrers}
          title={t("metrics.list.referrers")}
          total={totals.requests}
        />
        <TopList
          emptyText={emptyText}
          renderKey={deviceLabel}
          rows={data.top.devices}
          title={t("metrics.list.devices")}
          total={totals.requests}
        />
      </div>
      <div className="grid gap-1 text-xs text-muted-foreground">
        {startedNote && <p>{startedNote}</p>}
        <p>{t("metrics.cacheNote")}</p>
      </div>
    </>
  );
}
