import { useInfiniteQuery } from "@tanstack/react-query";
import * as React from "react";

import { Badge } from "@edger/ui/components/ui/badge";
import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupInput,
} from "@edger/ui/components/ui/input-group";
import { Skeleton } from "@edger/ui/components/ui/skeleton";
import { SearchIcon } from "@edger/ui/icons/lucide";

import { apiJson } from "../lib/api";
import { fill, useI18n } from "../lib/i18n";
import type { Target } from "../lib/route";
import { LoadError } from "./live-state";

type SavedLine = {
  atMs: number;
  droppedCount?: number;
  level: string;
  message: string;
  processId?: string;
  truncated?: boolean;
  version: string;
};

type SavedPage = {
  enabled: boolean;
  keepDays?: number;
  lines: SavedLine[];
  maxBytes?: number;
  nextCursor: string | null;
};

/** The search reads the volume: not one for each key that is pressed. */
const SEARCH_DELAY_MS = 400;

/** What a version wrote on its console, read from the volume, the newest first. */
export function SavedOutput({
  apiKey,
  target,
}: {
  apiKey: string;
  target: Target;
}) {
  const { locale, t } = useI18n();
  const [typed, setTyped] = React.useState("");
  const [search, setSearch] = React.useState("");
  React.useEffect(() => {
    const timer = setTimeout(() => setSearch(typed.trim()), SEARCH_DELAY_MS);
    return () => clearTimeout(timer);
  }, [typed]);
  const pages = useInfiniteQuery({
    getNextPageParam: (page: SavedPage) => page.nextCursor ?? undefined,
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) => {
      const params = new URLSearchParams({
        version: target.version,
        worker: target.name,
      });
      if (search) params.set("search", search);
      if (pageParam) params.set("before", pageParam);
      return apiJson<SavedPage>(
        apiKey,
        `/api/admin/observability/output?${params}`,
        { signal },
      );
    },
    queryKey: ["cpanel", "saved-output", apiKey, target, search],
  });
  const first = pages.data?.pages[0];
  const lines = pages.data?.pages.flatMap((page) => page.lines) ?? [];
  return (
    <Card className="gap-3 rounded-none bg-transparent py-0 ring-0">
      <CardHeader className="px-0">
        <CardTitle>
          {fill(t("saved.title"), { name: `${target.name}@${target.version}` })}
        </CardTitle>
        {first?.keepDays !== undefined && first.maxBytes !== undefined && (
          <CardDescription>
            {fill(t("saved.description"), {
              days: first.keepDays.toLocaleString(locale),
              mb: (first.maxBytes / (1024 * 1024)).toLocaleString(locale),
            })}
          </CardDescription>
        )}
        <InputGroup className="max-w-sm">
          <InputGroupAddon>
            <SearchIcon />
          </InputGroupAddon>
          <InputGroupInput
            aria-label={t("saved.search")}
            onChange={(event) => setTyped(event.currentTarget.value)}
            placeholder={t("saved.search")}
            value={typed}
          />
        </InputGroup>
      </CardHeader>
      <CardContent className="grid gap-3 px-0">
        {pages.error && <LoadError messages={[pages.error.message]} />}
        {pages.isPending ? (
          <div className="grid gap-2">
            <p className="text-sm" role="status">
              {t("saved.loading")}
            </p>
            <Skeleton className="h-24 w-full" />
          </div>
        ) : (
          first &&
          (lines.length === 0 ? (
            <p className="text-sm text-muted-foreground">{t("saved.empty")}</p>
          ) : (
            <ol
              aria-label={t("saved.tab")}
              className="divide-y rounded-md border"
            >
              {lines.map((line, index) => (
                <li
                  className="grid gap-1 px-3 py-2 sm:grid-cols-[12rem_5rem_1fr]"
                  // Two lines may be equal, and the list only grows at its end.
                  key={index}
                >
                  <time
                    className="text-muted-foreground text-xs"
                    dateTime={new Date(line.atMs).toISOString()}
                  >
                    {new Date(line.atMs).toLocaleString(locale)}
                  </time>
                  <Badge variant={line.level === "error" ? "destructive" : "outline"}>
                    {line.level === "error"
                      ? t("logs.level.error")
                      : t("logs.level.info")}
                  </Badge>
                  <div className="min-w-0">
                    <p className="whitespace-pre-wrap break-words font-mono text-xs">
                      {line.message}
                    </p>
                    {line.droppedCount ? (
                      <p className="text-muted-foreground text-xs">
                        {fill(t("saved.dropped"), {
                          count: line.droppedCount.toLocaleString(locale),
                        })}
                      </p>
                    ) : null}
                  </div>
                </li>
              ))}
            </ol>
          ))
        )}
        {pages.hasNextPage && (
          <Button
            className="justify-self-start"
            disabled={pages.isFetchingNextPage}
            onClick={() => void pages.fetchNextPage()}
            variant="outline"
          >
            {t("saved.older")}
          </Button>
        )}
      </CardContent>
    </Card>
  );
}
