/** The server refused the credential: asking again gives the same answer. */
class CredentialRefused extends Error {}

/**
 * The address that the operator gave to the apps without a domain of their own
 * (EDGER_APPS_URL), or null when they share the one of the console.
 */
export async function loadAppsUrl(signal?: AbortSignal): Promise<string | null> {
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
    throw new CredentialRefused("Sign in to the console again.");
  if (!response.ok) throw new Error(`Session failed (${response.status})`);
  const { appsUrl } = (await response.json()) as { appsUrl?: unknown };
  return typeof appsUrl === "string" && appsUrl ? appsUrl : null;
}

/** It does not change while EdgeR runs, so only a failed read is repeated. */
export const appsUrlQuery = {
  queryKey: ["webide", "apps-url"],
  queryFn: ({ signal }: { signal: AbortSignal }) => loadAppsUrl(signal),
  retry: (failures: number, reason: Error) =>
    failures < 2 && !(reason instanceof CredentialRefused),
  staleTime: Number.POSITIVE_INFINITY,
};

/** Where a deployed version opens. A project keeps only the path. */
export function previewAddress(path: string, appsUrl: string | null | undefined) {
  return path && appsUrl ? appsUrl + path : path;
}
