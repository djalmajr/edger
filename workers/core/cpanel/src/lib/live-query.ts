import {
  type Query,
  type QueryClient,
  type QueryKey,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import * as React from "react";

import { isCredentialRefused } from "./api";

export type LiveQuery<TData> = {
  data: TData | undefined;
  /** Why there is no data yet. It stays while the next attempts run. */
  error: Error | undefined;
  /** No answer at all so far, good or bad. */
  loading: boolean;
  refetch(): Promise<unknown>;
  /** When the data shown was read, set only while it is not up to date. */
  staleSince: number | undefined;
};

type ReadState = {
  data: unknown;
  isError: boolean;
  isPaused: boolean;
};

/**
 * When the data on the screen was read, if the newer reads failed or the
 * browser is offline and holds them back.
 */
export function dataStaleSince(
  queryClient: QueryClient,
  queryKey: QueryKey,
  query: ReadState,
): number | undefined {
  // The time comes from the cache: read from the result of useQuery, it would
  // make the component render again at every good answer from then on.
  return query.data !== undefined && (query.isError || query.isPaused)
    ? queryClient.getQueryState(queryKey)?.dataUpdatedAt
    : undefined;
}

export function oldest(
  ...times: Array<number | undefined>
): number | undefined {
  const known = times.filter((time) => time !== undefined);
  return known.length > 0 ? Math.min(...known) : undefined;
}

// Without data, React Query goes back to "pending" and drops the error at the
// start of every refetch. The last error is kept here per cache entry, so it
// goes away with the entry (another target, another credential).
const lastErrors = new WeakMap<Query, Error>();

function findEntry(queryClient: QueryClient, queryKey: QueryKey) {
  return queryClient.getQueryCache().find({ exact: true, queryKey });
}

/** Forgets the data of an entry that the credential may no longer read. */
function discardData(entry: Query | undefined) {
  if (entry?.state.data === undefined) return;
  entry.setState({ data: undefined, dataUpdatedAt: 0, status: "pending" });
}

/** A query with the states a screen shows. With an interval, it is read again by itself. */
export function useLiveQuery<TData>(options: {
  /** `false` when the credential may not read it: no read, and no old data. */
  enabled?: boolean;
  queryFn(): Promise<TData>;
  queryKey: QueryKey;
  refetchInterval?: number;
}): LiveQuery<TData> {
  const queryClient = useQueryClient();
  const { enabled = true, queryKey } = options;
  const result = useQuery<TData>({
    ...options,
    queryFn: async () => {
      // Taken before the read: by the time of a late answer, the key may be
      // the one of another session.
      const asked = findEntry(queryClient, queryKey);
      try {
        return await options.queryFn();
      } catch (reason) {
        // Any other failure keeps the last good answer.
        if (isCredentialRefused(reason)) {
          discardData(asked);
          if (asked) lastErrors.set(asked, reason as Error);
        }
        throw reason;
      }
    },
  });
  const entry = findEntry(queryClient, queryKey);
  const { data, error: lastError } = result;
  // Also after a read that was still running when the permission went away.
  React.useEffect(() => {
    if (enabled || !entry) return;
    discardData(entry);
    lastErrors.delete(entry);
    if (entry.state.error) entry.setState({ error: null, status: "pending" });
  }, [data, enabled, entry, lastError]);
  if (enabled && entry) {
    // The entry still has the error when a screen opens again and its first
    // read is only about to start.
    const failure = lastError ?? entry.state.error;
    if (data !== undefined) lastErrors.delete(entry);
    else if (failure) lastErrors.set(entry, failure);
  }
  const error =
    enabled && data === undefined
      ? (lastError ?? (entry && lastErrors.get(entry)) ?? undefined)
      : undefined;
  return {
    data,
    error,
    loading: enabled && data === undefined && !error,
    refetch: result.refetch,
    staleSince: dataStaleSince(queryClient, queryKey, result),
  };
}
