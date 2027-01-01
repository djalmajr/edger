# manifest.yaml reference

`manifest.yaml` (or `manifest.yml`) at the root of the worker directory or zip.
Keep only one of them: a package or a files upload that leaves both at the root
is refused with `DEPLOY_INVALID_PACKAGE`. When no manifest file exists, the loader falls back to `package.json`, then to
the conventional entrypoints `index.html`, `index.ts`, `index.js`,
`index.mjs`, `index.wasm`, `index.wat`.

## Deploy-relevant fields

| Field | Default | Effect |
|---|---|---|
| `name` | fallback chain below | Worker identity; simple (`my-spa`) or namespaced (`@scope/my-spa`). Must be non-empty after resolution; `cpanel` and `webide` are reserved. |
| `version` | `latest` | Must be SemVer (or `latest`): unversioned route resolution parses every candidate version, so a non-SemVer version fails `/<name>/` with `PARSE_ERROR` instead of falling back to another. `name@version` is the deploy slot. Public versions are immutable; reinstalling the same slot answers 409 `COLLISION`. |
| `kind` | inferred | `static`/`spa` → StaticSpa; `fetch`/`serverless` → FetchHandler; `routes`/`backend` → RoutesTable; `wasm` → WasmModule; `ssr`/`fullstack` → Fullstack. Inferred when absent: `entrypoint` ending in `.html` → StaticSpa, `.wasm`/`.wat` → WasmModule, otherwise FetchHandler. An install refuses any other value with `DEPLOY_INVALID_PACKAGE` (`static-spa` is still taken when the `entrypoint` is an `.html` file; write `static`), and also a duration or size that EdgeR cannot read, such as `timeout: 1d`. |
| `entrypoint` | first existing of `index.html`, `index.ts`, `index.js`, `index.mjs`, `index.wasm`, `index.wat` | Executable file; `index.html` for static SPAs. An install fails with `DEPLOY_INVALID_PACKAGE` when no entrypoint is declared or inferable (explicit `entrypoint` / `ssrEntrypoint`, or a conventional `index.{html,ts,js,mjs,wasm,wat}`), when the package does not have that file, and when the `clientDir` of a JS fullstack app is not a folder of it. A package with `release` is not checked for the file and the folder, because the command may create them. A JS fullstack app without `entrypoint` starts with `ssrEntrypoint`. |
| `visibility` | `public` | `public`: routable on the open data plane at `/<name>/`. `internal`: reachable only through authenticated control-plane dispatch; the data plane answers 404. |
| `keepVersions` | the installation (5) | How many of the newest versions of the app stay when this one starts to answer, this one included. Older disabled versions are deleted, files only; `0` keeps them all. |
| `logPath` | `full` | What the dispatch telemetry of this version records as the request path: `full` keeps the path without its query string; `redacted` records `[redacted]` instead, for apps whose links carry a token. Status, error code, duration and the app console are unchanged. The access log of the proxy in front of EdgeR is configured separately, and the cron log lines keep the job path declared in `cron[]`: put no secret there. Any other value refuses the manifest. |
| `enabled` | `true` | `enabled: false` is rejected on install (`DEPLOY_INVALID_PACKAGE`); the installer enables the version it installs. |
| `release` | none | Command run once per deployed version before the worker serves (migrations, etc.). **Root only (EDG-24):** a non-root install of a package with a non-empty `release` (Admin API, MCP `edger.install_worker`, draft channel) and a non-root files upload writing the version-root `manifest.yaml`/`manifest.yml` with a non-empty `release` are refused with `403 RELEASE_REQUIRES_ROOT` before any write (the root is decided by the canonical destination — `path=.` and any other alias of the root are covered — and the refusal is monotonic over every root manifest entry, both names, any order). Upload manifest inspection has an aggregate 1 MiB budget across ALL root manifests — the sum of the declared sizes is checked before reading any entry, and the sum of the bytes actually read is enforced too — and an over-budget upload is refused with `413 PAYLOAD_TOO_LARGE`. Reserved and manifest names are compared by Unicode case folding (double fold, upper then lower): `MANIFEST.YAML`/`Manifest.yml` count as the version-root manifest and `.EDGER-RELEASE` — as well as Unicode aliases such as `manife\u{17F}t.yaml` (long s) and `.edger-relea\u{17F}e` — as the reserved names, on any filesystem; a non-root upload never writes a Unicode alias of the manifest name at the version root, even without `release`. The intended production target is Linux (case-sensitive filesystem), where the rule is conservative. It runs OUTSIDE the Deno sandbox as a subprocess of the EdgeR process with a clean environment (only `PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL` plus the manifest `env`) — it never sees `ROOT_API_KEY` or other workers' secrets. The `.edger-release` marker is reserved EdgeR state: the files delete answers the batch with a per-path error `code: FORBIDDEN`, message `"reserved file"` (HTTP 200) and uploads skip a zip-root entry named like it (including via root path aliases). A `.edger-release` shipped inside a deployed package — including under the single wrapper folder that the installer unwraps — is purged before the version routes, so `release: completed` only reports a command that really ran. While the command is pending (declared, in the manifest on disk or in the one EdgeR loaded, and not finished yet), only root changes the files of that version: any other files upload or delete, for any path, answers `403 RELEASE_REQUIRES_ROOT` and changes nothing. It opens again when the command finishes. |
| `injectBase` | `true` | Rewrites `<base href>` in the served `index.html` (static SPAs); see [spa-contract.md](spa-contract.md). |
| `env` | none | Environment for the worker process (JS/TS); never sent to the browser. |
| `publicEnv` | none | Keys from `env` injected into the HTML as `window.__env__`; keys that look like secrets are dropped. |
| `hosts` | none | Exact `Host` aliases (vhost mapping). The aliases belong to the worker's **name**, not to one version: the host is answered by the version the name serves at the moment (the promoted default, or the highest enabled non-staged version when there is none) as long as that version's manifest declares the host; versions of the same name may repeat the host. A different name declaring an already-claimed host is refused with `409 COLLISION`. A host reserved by the operator (`EDGER_RESERVED_HOSTS`) is refused with `403 HOST_RESERVED`. A host the app does not own yet needs a key that may claim it (`403 HOST_NOT_ALLOWED`, see deploy-channels.md). A worker that declares `hosts` is served **only on those hosts**: on a host without an owner (such as the control-plane host) the name route `/<name>/…`, the homepage fallback and the plugin `base` route answer `404 NOT_FOUND` unless the version that receives the dispatch opts in with `nameRoute: true`. |
| `nameRoute` | `false` | Opt-in to keep the public owner-less routes (the name route `/<name>/…` including `@version` pins, the homepage fallback and the plugin `base` route) open for a version that declares `hosts`. Without it, on a host without an owner those routes answer `404 NOT_FOUND` in the same shape as an unknown worker, so the app's existence is not leaked and the protections the app puts on its own domain's ingress cannot be bypassed. The rule is decided by the version that will actually receive the dispatch: a weighted-routing selection of a protected version is refused even when the default opted in, and a protected default does not hide a chosen version that opted in. No effect when `hosts` is empty; internal requests (authenticated control-plane invoke, cron with root Bearer) keep resolving the worker. |
| `basePath` | `auto` | Base path for fullstack/SSR builds (`auto` or a fixed path such as `/base`). Fullstack only. TanStack Start note: the basepath is fixed at build time (Vite `base` + `router.basepath`, burned into the bundle), so one build serves one base — with `auto`, a host route answers at `/` and a name route at `/<name>`; serving the same build at both bases requires the app to supply a runtime base, because the EdgeR does not rewrite SSR HTML. |
| `assetPrefixes` | per-adapter list | Fullstack static-asset prefixes served from `clientDir`. Defaults: tanstack — `/assets/`, `/favicon.ico`, `/logo192.png`, `/logo512.png`, `/manifest.json`, `/robots.txt`; astro — `/_astro/`, `/favicon.ico`, `/robots.txt`; nuxt — `/_nuxt/`, `/favicon.ico`, `/robots.txt`; solidstart — `/_build/`, `/favicon.ico`, `/robots.txt`; remix — `/assets/`, `/favicon.ico`, `/robots.txt`; hono — `/assets/`, `/favicon.ico`, `/manifest.json`, `/robots.txt`; lume — `/`. Declaring it replaces the adapter default (an explicitly empty list falls back to the default), and a list that resolves to empty disables static serving entirely, including the rule below. On `tanstack`, a path matching no prefix is still served from `clientDir` when the file exists inside the root; it falls back to the SSR when a path component starts with `.` (a leading `.well-known` is the exception), on the TanStack server routes `/api` and `/_serverFn` (checked after percent-decoding too), or when no file exists. |
| `ssrEntrypoint` / `adapter` | none | SSR/fullstack: the SSR module and the framework adapter (`astro`, `fresh`, `hono`, `lume`, `nextjs`, `nuxt`, `remix`, `solidstart`, `sveltekit`, `tanstack`). Details: `docs/developers/02-modelo-de-dominio-e-manifests.adoc`. |
| `allowNet` | none | Egress allowlist for workers on Deno (`--allow-net=host1,host2`). An empty list denies network; when absent, the runtime falls back to `EDGER_DENO_ALLOW_NET`, and with that also absent the app reaches no address (up to EdgeR 0.3.2 it reached any). |
| `maxBodySize` | `4mb` | Cap on request bodies forwarded to the worker; size strings like `10mb` are parsed to bytes. |

Other fields exist (lifecycle `ttl` / `timeout` / `maxRequests`, resources,
`healthCheck`, `cron`, `base` for micro-frontend plugins); they are not needed
for a deploy and are documented in
`docs/developers/02-modelo-de-dominio-e-manifests.adoc`.

## Name rules

- **Reserved names.** `cpanel` and `webide` are core apps: a user worker with
  those names, or with a `base:` at or below `/cpanel` or `/webide`, is
  rejected with `CORE_NAME_RESERVED`. A package with one of those names is a
  version of the core app, and only root installs it (`CORE_REQUIRES_ROOT`).
- **Reserved paths.** `/health` and `/ready` (exact), `/api` and `/api/*`, and
  `/.well-known*` are runtime routes on hosts without an owner. A worker named
  `api` or `health` is installed but unreachable at those paths on such hosts.
  On a host declared in `hosts:`, the app receives every path, including these.
- **Name fallback order.** `name` in the manifest, then `name` in
  `package.json`, then the `x-edger-package-name` header, then the
  top-level folder of the zip. If none yields a name, install fails with
  `DEPLOY_INVALID_PACKAGE`. Declare `name` in one of the two files: the header
  and the folder only name the install, and the next start uses the name of the
  directory on disk. When the two differ, the install is refused with
  `MANIFEST_IDENTITY_CHANGED`. That happens from the second version on (its
  directory is `<name>@<version>`) and when the folder name has characters that
  the disk name replaces (`My App` becomes `My-App`).
- **Version fallback.** `version` in the manifest, then `version` in
  `package.json`, then the literal `latest`.
- **Disk sanitization.** The on-disk name keeps only `[A-Za-z0-9._-]`
  (leading `@` stripped, other characters become `-`); a name that sanitizes
  to empty fails with `DEPLOY_INVALID_PACKAGE`.

## Minimal static-SPA manifest

```yaml
name: my-spa
version: "1.0.0"
kind: static
entrypoint: index.html
injectBase: true
env:
  APP_GREETING: "Hello from the manifest"
publicEnv:
  - APP_GREETING
```

## JS/TS worker entrypoints

JS/TS workers run in a persistent, sandboxed Deno process (read limited to
the worker directory; write and run denied; network per `allowNet` /
`EDGER_DENO_ALLOW_NET`). The entrypoint must be compatible with one of:

- `Deno.serve(handlerOrOptions)`
- `export default { fetch(req) {} }`
- `export default fetchFn`
- `export default { routes }` — Bun.serve-style route table: exact match >
  `:param` > `*` wildcard, per-method maps, `fetch` fallback

### When EdgeR bundles the server

EdgeR runs `deno bundle` before the first process of a version when **either**
is true:

- the entrypoint has a relative import (`./x.ts`, `../x.js`), static or dynamic;
- the root of the package has another source file (`.js`, `.mjs`, `.cjs`,
  `.jsx`, `.ts`, `.mts`, `.cts`, `.tsx`) besides the entrypoint.

It does **not** bundle a single-file server, whose only imports are `npm:`,
`jsr:`, `node:` or `https:`, nor fullstack apps with the `fresh` or `sveltekit`
adapter, nor static SPAs and WASM.

Bundling is limited: one app at a time in the whole EdgeR, 120 s and 2 GB of
memory (or half of the container memory, when that is less) by default. An app
with about 20 MB of output already needs about 1.3 GB. **For a large server,
bundle it in your own build** and deploy the single file:

```bash
deno bundle --platform deno --packages bundle --output dist/index.js src/main.ts
```

Put `index.js` and `manifest.yaml` at the root of the zip, with no other source
file next to them (assets in a subdirectory are fine), and leave no relative
import in the file. EdgeR then starts it directly.
