import { withDeadline } from "./deadline";
import { removeServiceWorkers } from "./service-workers";

/** How long the read may take, as the reads of the console. */
const READ_TIMEOUT_MS = 30_000;

/** Asking again at once gives the same: a refused credential, or one more whole timeout. */
class FinalError extends Error {}

/**
 * The address that the operator gave to the apps without a domain of their own
 * (EDGER_APPS_URL), or null when they share the one of the console.
 */
export function loadAppsUrl(signal?: AbortSignal): Promise<string | null> {
  return withDeadline(readAppsUrl, {
    limitMs: READ_TIMEOUT_MS,
    reason: new FinalError(
      `No answer from EdgeR after ${READ_TIMEOUT_MS / 1000} seconds.`,
    ),
    signal,
  });
}

async function readAppsUrl(signal: AbortSignal): Promise<string | null> {
  const response = await fetch(
    new URL("api/admin/session", new URL("..", document.baseURI)),
    {
      headers: {
        "x-api-key": sessionStorage.getItem("edger.cpanel.apiKey") ?? "",
      },
      signal,
    },
  );
  if (response.status === 401 || response.status === 403)
    throw new FinalError("Sign in to the console again.");
  if (!response.ok) throw new Error(`Session failed (${response.status})`);
  // A proxy or a sign-in page can answer 200 in the place of EdgeR. Taken as
  // "no address apart", it would open the app at the console.
  const session = (await response.json().catch(() => null)) as {
    appsUrl?: unknown;
    principal?: unknown;
  } | null;
  if (typeof session?.principal !== "object" || session.principal === null)
    throw new Error("The answer did not come from EdgeR.");
  const { appsUrl } = session;
  if (typeof appsUrl !== "string" || !appsUrl) return null;
  void removeServiceWorkers();
  return appsUrl;
}

/**
 * It changes only when EdgeR starts again, so no timer repeats a good read:
 * "Refresh preview" and the end of a deploy do.
 */
export const appsUrlQuery = {
  queryKey: ["webide", "apps-url"],
  queryFn: ({ signal }: { signal: AbortSignal }) => loadAppsUrl(signal),
  // An offline browser gives an error to show, not a wait without an end.
  networkMode: "always" as const,
  // "always" turns this off. Only a failed read is asked again: a good one is never stale.
  refetchOnReconnect: true,
  retry: (failures: number, reason: Error) =>
    failures < 2 && !(reason instanceof FinalError),
  staleTime: Number.POSITIVE_INFINITY,
};

/** Where a deployed version opens. A project keeps only the path. */
export function previewAddress(path: string, appsUrl: string | null | undefined) {
  return path && appsUrl ? appsUrl + path : path;
}
