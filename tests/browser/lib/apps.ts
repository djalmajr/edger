import type { Runtime } from "./journey.ts";
import { zip } from "./zip.ts";

/** An app that answers with its name and version, and throws on `/fail`. */
/** `hosts`: the app answers there, and no more at its name. */
export function appPackage(name: string, version: string, hosts: string[] = []): Buffer {
  return zip({
    "index.ts": [
      "export default function handler(request) {",
      '  if (new URL(request.url).pathname.endsWith("/fail")) throw new Error("planned failure");',
      `  return Response.json({ app: ${JSON.stringify(name)}, version: ${JSON.stringify(version)} });`,
      "}",
    ].join("\n"),
    "manifest.yaml": [
      `name: ${name}`,
      `version: "${version}"`,
      "entrypoint: index.ts",
      "kind: fetch",
      "ttl: 60s",
      ...(hosts.length > 0 ? ["hosts:", ...hosts.map((host) => `  - ${host}`)] : []),
      "",
    ].join("\n"),
  });
}

/** Puts an app in place through the Admin API, for a test about something else. */
export async function install(
  edger: Runtime,
  name: string,
  version: string,
  hosts: string[] = [],
): Promise<void> {
  const { body, status } = await edger.call("/api/admin/workers/install", {
    key: edger.rootKey,
    method: "POST",
    zip: appPackage(name, version, hosts),
  });
  if (status < 200 || status > 299) throw new Error(`install of ${name}@${version}: ${status} ${JSON.stringify(body)}`);
}
