# Changelog

All notable changes to EdgeR will be documented here.

## [Unreleased]

## [0.10.1] - 2027-01-02

Only for an installation with `EDGER_JS_RUNTIME=workerd`. For the others nothing changes. There is nothing to do before the update.

- `EDGER_WORKERD_BACKUP_KEEP` (chart `workerdBackup.keep`) says how many of the copies that EdgeR makes by itself stay for each app, from 1 to 1000. Without it, 3, as before (EDG-236).

## [0.10.0] - 2027-01-02

Only for an installation with `EDGER_JS_RUNTIME=workerd`. For the others nothing changes. There is nothing to do before the update, and the data of the apps stay as they are.

- With `updateStrategy: RollingUpdate`, an app that keeps data on workerd goes on answering during an update. The new pod gives its visits to the old one while that one still has the data, and a visit waits about a second when they change hands. Before, it waited up to 6 seconds, and part of the visits failed under load (EDG-234).
- A visit that the old pod may have run and did not answer is a `502` with the new code `WORKERD_LEADER_LOST`. It is never sent again.
- `/metrics` has `edger_workerd_forwarded_total{outcome}`.

Both versions need this, so the update from 0.9.1 to 0.10.0 still waits as before. A WebSocket closes when the old pod ends, and the client connects again.

## [0.9.1] - 2027-01-01

Only for an installation with `EDGER_JS_RUNTIME=workerd`. For the others nothing changes. There is nothing to do before the update, and the data of the apps stay as they are.

- `request.url` of an app on workerd begins with `https://` also in the container image, where the root is read-only. There 0.9.0 could not make the configuration that says the scheme, and started the apps as 0.8.0 did, with a `warn` and `http://` (EDG-230).

## [0.9.0] - 2027-01-01

For an installation with `EDGER_JS_RUNTIME=workerd`. For the others only one thing changes: EdgeR asks an idle TCP connection after 60 s whether its client is still there, and closes the one that does not answer.

There is nothing to do before you update from 0.8.0, and the data of the apps stay as they are. To go back to 0.8.0: an app that needs a WebSocket, or `https://` in `request.url`, does not work there.

What changed since `v0.8.0`:

- An app on workerd accepts WebSockets, in its module or in a Durable Object, which may sleep while they are open. An open WebSocket takes no slot of `maxProcesses` and has no time limit. At most 1024 are open at once, and 256 for one app (chart `websocket.maxConnections` and `websocket.maxConnectionsPerApp`). They end when the version is recycled or disabled and when EdgeR ends, so a client has to connect again (EDG-216).
- `request.url` of an app on workerd begins with `https://` when the visitor came by HTTPS to a host of the app, as on Deno and on Cloudflare. It was always `http://`, so an app that compares the origin of a page with its own refused its visitors (EDG-230).

## [0.8.0] - 2027-01-01

Only for an installation with `EDGER_JS_RUNTIME=workerd`. For the others nothing changes.

Before you update from 0.7.0:

- **An app on workerd reaches only the addresses that it declares.** 0.7.0 refuses `allowNet` there, so first set `EDGER_WORKERD_ALLOW_NET` (chart `runtime.workerdAllowNet`) to `true`, which keeps the apps that declare nothing as they are. Then publish each app with its `allowNet` and remove the variable. Without it, an app that declares nothing reaches no address.
- An app with a limit needs Linux 6.7 or newer, and does not start on an older one. `connect()` and `node:net` do not work in it.

To go back to 0.7.0: first make a version without `allowNet` the live one of each app that declares it, because 0.7.0 leaves a version with that field out.

What changed since `v0.7.0`:

- `allowNet` of the manifest works on workerd, as on Deno: host names, `*.name` and IP addresses, with or without a port. Each process has a proxy of EdgeR of its own, which refuses what is not in the list and every private address, and the kernel (Landlock) closes the other ways out. The console of the app says which call was refused and why (EDG-231).

## [0.7.0] - 2027-01-01

Before you update from 0.6.0:

- **Old versions are deleted.** When another version of an app starts to answer, the disabled ones that are not among its 5 newest leave the volume, files only: the data and the secrets stay. To look first, install with `keepVersions: 0` (`EDGER_KEEP_VERSIONS=0`), run `edger admin workers cleanup --keep 5`, which deletes nothing, and then choose the number.
- The access statistics are on. They stay on the volume of EdgeR and use no outside service; `accessStats.enabled: false` turns them off.
- The new console needs the new server to create a user or reset a password.

To go back to 0.6.0: nothing to undo. That release ignores the history of the deployments, the access statistics and `keepVersions`, and what changes while it runs is not in the history later. A version that was deleted does not come back: keep its package.

What changed since `v0.6.0`:

- Old versions of an app leave the disk by themselves, in the background, after another one starts to answer. The version that answers, the one before it, the enabled ones, the ones with weight, the staged ones, the internal drafts, the ones with a `release` still to run and the core apps never leave. `EDGER_KEEP_VERSIONS`, chart `keepVersions`, 5 by default and `0` for all; `keepVersions` in the manifest decides for its app. `POST /api/admin/workers/cleanup` and `edger admin workers cleanup` list what would leave, and delete with `apply=true` or `--yes` (EDG-222).
- EdgeR keeps who published each version of an app, how and when: `GET /api/admin/workers/{name}/deployments`, `GET /api/admin/deployments` and `edger admin deployments`. An install takes an optional `note` of one line (EDG-221).
- The console has a new page for each app, with the tabs Metrics, Deployments, Data and secrets, and Settings. The list has one line for each app, going back to another version is one button, and publishing checks the package first: what it replaces, where it answers, the secrets that are missing and the changes of the databases. Permissions have names instead of codes, and an action that cannot be done is disabled with the reason instead of hidden (EDG-221, EDG-225, EDG-227).
- An app leaves the air in one step with `disable?all=true`, and `DELETE /api/admin/workers/{name}?purge=true` deletes it with its data on workerd and its secrets. The list of workers says the memory and the time of each version, in `limits` (EDG-221).
- EdgeR generates the temporary password of a new user, or of a reset, and shows it once (EDG-221).
- Access statistics of each app, with history, in the console and in `GET /api/admin/observability/access`: requests, bytes, status, time to the first byte, unique visitors, and the most seen pages, countries, referrers and devices. The address, the browser text and the cookies are never kept. `EDGER_ACCESS_STATS`, `EDGER_ACCESS_STATS_DAYS`, chart `accessStats` (EDG-218).
- The data of an app on workerd can be restored by command, `edger admin data restore`, and copied by themselves, `EDGER_WORKERD_BACKUP_EVERY`, chart `workerdBackup.every`, off by default. The copies stay on the same volume (EDG-211, EDG-212).
- The bindings `ai` and `send_email` of Cloudflare are still refused on workerd, and the message says how the app reaches these services instead (EDG-166).
- An app with `base: /` gets its own files. Before, only the exact path `/` reached it (EDG-220).
- The libraries of the console and of the WebIDE were updated, and the ones that nothing used left (EDG-224).

## [0.6.0] - 2026-12-30

To go back to 0.5.0: write in EdgeR the value of the secrets that you bound to an external vault, because that release does not read a reference and starts the app without the variable.

What changed since `v0.5.0`:

- The value of an app secret can be in an external vault, OpenBao or HashiCorp Vault (KV v2), and EdgeR keeps only where it is: the key, the field and a fixed version. `PUT /api/admin/workers/{name}/secrets/{secret}/reference` binds, `POST .../rotate` moves to the newest version, and the MCP tools `edger.list_secrets`, `edger.bind_secret` and `edger.rotate_secret` do the same without ever seeing a value. Each app only reaches its own folder. When that vault does not answer, an app does not start without its secret. New permissions `secrets:bind` and `secrets:rotate`, which the existing keys do not have. Off by default: `EDGER_SECRETS_KV_URL`, chart `externalSecrets` (EDG-69).

## [0.5.0] - 2026-12-30

Before you update from 0.4.0:

- A package that declares in `env` or `secrets` a name that the system or Deno itself reads (`LD_*`, `DENO_*` but `DENO_ENV` and four others) is refused, and a version that is already installed loads without that variable. The log names it with a `warn`.
- A `.env` in the root of a new package becomes variables of the app and the file is not kept. An app that opens the file by itself has to read its environment.

To go back to 0.4.0: remove `secretVersions` from the manifests, because that release does not load them, and put in the manifest the variables that you set in the console, because that release does not read them.

What changed since `v0.4.0`:

- `edger --version` (or `-V`) and `edger --help` (or `-h`) write their text and end. An argument that EdgeR does not know ends with code 2 and a message. Before, all of them started a server, which inside the container of a running EdgeR was a second one on the same volume (EDG-206).
- The address of an app that answers only at its own host is that host, in the list of workers and in the result of a deploy of the console. Before, both showed `/<name>`, which answers 404. A version that no address leads to says so, and its Open URL is off. `GET /api/admin/workers` and the answer of an install have the new field `address`: `{"path": "/<name>"}`, `{"host": "<host>"}` or null; the `url` of an install is `//<host>/` for such an app (EDG-204).
- The variables of an app can be changed without a new package: tab Environment of the app in the console, `edger admin env` and `/api/admin/workers/{name}/env`. They belong to one version, come before the `env` of its manifest, which is never rewritten, and a new version starts with them. The value takes effect when the processes start again, at once with `recycle=true`. Whoever has `files:read` sees the values: passwords and keys belong in the vault (EDG-60).
- A `.env` in the root of a package, or of an upload of files, becomes variables of that version. It only fills the names that have no value yet, the answer says what happened to each name, and the file is not kept: an app that opened `.env` by itself now reads its environment (EDG-60).
- The console has a tab Secrets for each app: write, replace, go back to an earlier version and delete, without ever showing a value (EDG-60).
- Security: an app no longer gives its Deno process the variables that the system or Deno itself reads (`LD_*`, `DENO_*` but `DENO_ENV` and four others, and three more), from its manifest or from a secret. An install refuses a package that declares one, and a version that is already installed loads without it, with a `warn` (EDG-208).
- Security: a static site whose page is in the root of the package no longer answers with `.env`, `.env.*`, `manifest.yaml` or the files of EdgeR (`.edger-*`). Before, a visit to that address could read them. If a site of yours had a `.env` there, replace what was in it (EDG-60).
- Each write of an app secret makes a new version, and the last 10 are kept. An app version that declares `secretVersions: { NAME: 3 }` in its manifest always gets that value, also after a rotation, a restart or a rollback; without it, the app follows the value in use, as before. An install that asks for a version that is not in the vault answers 409 `SECRET_VERSION_MISSING`, and a secret that an installed version asks for by number cannot be deleted (409 `SECRET_IN_USE`). The secrets that you have now become version 1 without any step. Before you go back to 0.4.0, remove `secretVersions` from the manifests: that release does not know the field and leaves those versions out (EDG-66).
- `POST /api/admin/workers/{name}/secrets/{secret}/restore?version=N` puts an earlier value in use again, without anybody seeing it. With `recycle=true`, a write or a restore also starts again, one at a time, the enabled versions of the app that follow the secret, and says which. In the terminal: `edger admin secrets set <app> <name> --recycle` and `edger admin secrets restore <app> <name> <version>` (EDG-67).

## [0.4.0] - 2026-12-29

Before you update from 0.3.2:

- An app on Deno that does not declare `allowNet` no longer reaches any address. The log of 0.3.2 names these apps with `open network`. Declare the hosts that each one uses in its manifest, or set `EDGER_DENO_ALLOW_NET` to a list, or to `true` for the network as it was (EDG-68).

What changed since `v0.3.2`:

- The network of an app that does not declare `allowNet` is closed by default, in the persistent process and in the bridge, which now also applies the `allowNet` of the manifest. The log says it once for each version, with `closed network`. Loading modules and packages does not need it (EDG-68).
- An app with a real `node:http` server (Next.js, or `nodeHttpProxy: true` for NestJS, Fastify and Koa) starts also when it declares `allowNet`. Before, the list left out the internal socket of that server and the app failed to start (EDG-68).
- An API key can have a limit of use, `rateLimit` with `perMinute` and `burst`, in the console, `edger admin keys create`, MCP and the API. Above it, the management API, MCP and `/metrics` answer 429 `RATE_LIMITED` with `Retry-After`, and the other keys are not affected. A key without the field has no limit, as before. `PATCH /api/admin/keys/{id}` now takes `permissions`, `rateLimit` or both (EDG-63).
- The secret of an API key can be replaced without a stop: Rotate in the console, `edger admin keys rotate`, the MCP tool `edger.rotate_api_key` or `POST /api/admin/keys/{id}/rotate` give a new secret, shown once, and the previous one still works for the time chosen, from none to seven days (one day by default). The key keeps its id, name, permissions, scopes and expiration (EDG-65).
- With `EDGER_CONSOLE_LOGS_PERSIST=on` (chart `consoleLogs.persistent`, off by default), what the apps write on their console is kept on the volume, so a restart does not lose it. Each app has its own size and number of days, so a noisy one never takes the history of another. The logs of a version have a Saved console tab, with search, and `GET /api/admin/observability/output` reads the same lines (EDG-43).
- An empty Namespaces or Workers field in the forms of users and API keys is refused beside the field. Before, the console sent it as `*`, so clearing the field gave access to every app. To give access to everything, write `*` (EDG-202).
- An entry of `namespaces` or `workers` that no app can match, such as `acme` without `@` or `shop@1.0.0`, is refused with 400 `VALIDATION_ERROR` when a key or a user is created or edited. What is already stored stays, and does not block the other changes of the account (EDG-202).
- The Workers screen of an account that sees no app says so, instead of blaming the filters (EDG-202).
- On a volume that ignores case (macOS), a files upload that was cut in the middle gives the whole old version back also when two of its folders differ only in case (EDG-196).
- The chart has `spare.enabled` (off by default), which sets `EDGER_SPARE=on`: a second process, ready in the same pod, takes over when the active one dies or hangs. Look at the memory limit first: both share it (EDG-176).
- After a deploy, the console shows what the server did: release, health check, activation, processes, default version, address and the versions that it disabled, with links to the logs, the files and the list. A step that is not configured is never shown as done (EDG-73).
- Set as default says which older versions EdgeR disabled. Recent activity opens the event that was clicked, whose details have the method and the path. The list of logs always has the date. The deletion of a file says the version, and that the file is the manifest. A button that is off says why. Refresh is not offered where there is nothing to read again (EDG-200).
- Rust 1.100, Bun 1.4.5 and Deno 2.9.10 in the image. `argon2` 0.6 and `password-hash` 0.6: the passwords that are already stored still work. `serde-saphyr` stays in version 1: since version 2 a list with no value in a manifest, such as `publicEnv:`, is refused (EDG-203).

## [0.3.2] - 2026-12-29

Before you update from a release candidate:

- A credential that does manual health checks needs `workers:invoke` and the app in its scope; the role `admin` alone is no longer enough (EDG-62).
- Look for `open network` in the log after the update. It names the apps that do not declare `allowNet`: a later version will close their network (EDG-68).
- The persistent Deno cache (`denoCache.persistent`) and the console root account (`consoleAuth.rootUsername`) stay as they are until you set them (EDG-92, EDG-58).

What changed since `v0.3.2-rc.41`:

- A package can be checked before it is installed: `POST /api/admin/workers/inspect` runs the same checks as install, with no effect, the console shows the result before Deploy, and `edger admin workers inspect` prints it (EDG-71).
- A list of the console without a search field, such as Rows per page, can be used with the keyboard. A refusal leaves the form when it changes, and the notice of a reset password leaves the list of users with the next action. The Deploy dialog names the chosen file, also in a refusal, and takes the same file again after it is corrected, and a file that is not a zip is refused in plain words (EDG-198).
- An account without `workers:read` can use the console: it opens with the screens that the account may see, and Overview says which permission is missing. Before, the console took the refusal of the list of apps for a refused credential and went back to the sign-in (EDG-201).
- The p95 latency of the last five minutes is the one of every visit in them, the same in Overview and Observability; it was the one of the last 15 seconds with a visit. `GET /api/admin/observability/series` returns it as `durationP95Ms`. An app without visits shows no latency instead of 0 ms, the logs without a duration go last when sorted by it, and the chart shows the hour and the unit (EDG-199).
- An app that does not declare `allowNet` still reaches any address, and now the log says so with one `open network` warning for each version, when its first process starts. Declare the hosts that the app uses, or `[]` for none: a later version will close the network of an app that does not declare it. An operator who sets `EDGER_DENO_ALLOW_NET` to a list or to `false` gets no warning (EDG-68).
- The Workers, Observability, Logs and Files screens of the console, and the Deploy dialog, appear whole in the language chosen in the console (Portuguese, English or Spanish), with dates, times and numbers in that language; the English text is unchanged (EDG-192). Two deliberate exceptions: the Logs level badge shows `Info` instead of the raw `info` value, matching the level filter, and the line under the name of an app names the open view as its tab does (`Files`, not `files`).

- The Deno module cache can stay on the app volume instead of starting empty in `/tmp` on every Pod: chart `denoCache.persistent` (off by default) sets `EDGER_DENO_CACHE_ROOT` to `<workerDirs>/.edger/deno-cache`, so a new Pod reuses what the previous one built; the render fails without `userWorkers.persistence.enabled`. When an instance starts to lead, it removes the cache of versions that left the volume. The volume must be on local disk, because the cache uses SQLite in WAL mode (EDG-92).
- `edger admin` operates the local instance from inside the pod (`kubectl exec deploy/edger -- edger admin workers list`): a client of the Admin API with named commands for workers, secrets, keys, database, workerd data, cron, events, stats and state export, plus `call` for any other route; exit codes 0/1/2 and the root credential never in output, errors or `cmdline` (EDG-102).
- The `sinceMs` and `untilMs` filters of `GET /api/admin/observability/events` and of its stream work; every request with one of them answered 400 (EDG-102).

- A manual health check now requires the `workers:invoke` permission and the caller's worker scope; a key with `role` `admin` no longer passes on role alone, and HTTP MCP `tools/list` lists only the tools the credential's permissions allow (EDG-62).

- The console root account is configurable with `EDGER_ROOT_USERNAME` (default `root`; chart `consoleAuth.rootUsername`). A chosen account must already exist and be active, or the boot fails before writing; the password seed is never used for it. Choosing an account changes only its `is_root` flag. The account `root` keeps existing as a common admin account that can never be deleted (EDG-58).

- A secret value EdgeR handed to an app no longer reaches its own surfaces: the process log, operational events (API, live tail and export), recent worker errors, the error answer and OTLP export replace every occurrence with `[redacted]`, before any length cut. Values under 8 bytes are not searched, multi-line values are searched line by line, and the JSON-escaped form is searched too. At most 4096 values and 4 MiB of searched forms are kept; a cut line also loses a trailing beginning of a known value, and the identity fields of an operational event (`kind`, `worker`, `version`, `namespace`, `process_id`, `outcome`) keep their values in the event store while the finished log line and the OTLP export still redact them (EDG-64).

- An app error of more than 500 bytes, cut in the middle of an accented letter, no longer drops the connection of the visitor: the answer is the error, as for any other (EDG-64).

- The Logs of the console, and the log of the server, show where an app failed: a line with a path of the server was hidden as a whole, which is every line of the stack of an error; now only the folders of the path are hidden. A line that announces a secret stays hidden (EDG-193).

- The Overview of the console speaks of the same versions in the table and in the health numbers: the enabled ones that exist. A deleted version no longer appears, and an enabled one without visits counts as unobserved (EDG-190).

- The console explains more: an error appears beside its field, with the focus on the first one; an address that does not exist says so; a disabled version has no health; to disable the version that answers, when no other one can, asks first, and is not offered for an app of the console itself; a changed password is confirmed; and a refused package does not show folders of the server (EDG-191).

- When EdgeR dies in the middle of a `force` install, of its rollback or of a deletion, the next start finishes it: a version whose replacement or deletion was not done goes back to its place, one that was does not come back, and nothing of them stays on the disk. An install or a deletion that cannot settle this on the disk is undone and answers an error (EDG-187).

- The file that starts an app can no longer be deleted from its files (console, API): the path stays, with the code `MAIN_FILE_REQUIRED`, and so does a folder with that file inside. To change it, upload another one in its place (EDG-140).

- When EdgeR dies in the middle of a files upload, the next start leaves the version whole, old or new: the upload writes a plan before the first file changes, and the start undoes it when the revision has not advanced, or removes only the leftovers when it has. When it cannot tell which one is right, it changes nothing, keeps the copies and logs a `warn` (EDG-195).

- A visit to a WASM app that takes more than 5 seconds gets its answer when the version is recycled, updated or disabled meanwhile. The answer was ready, and the visitor got a 500 (EDG-189).

- A `base` with `..` in it, such as `/x%2fy/../cpanel`, is refused when any of its segments is the name of a core app; some of these were accepted, although a browser reads them as the address of the console (EDG-188).

- WASM isolates share one process Engine and an eight-module SHA-256 LRU cache, so ephemeral (`ttl: 0`) workers reuse resident compilations while import policy, HTTP grants, secrets, env and guest state remain per execution.

- Managed database backups use HTTP/1.0 with a bounded lexical completion check and aggregate SQLD fragments into byte-bounded 1 MiB messages and use `max(256 MiB, 4 × app quota)` from the ledger; size and deadline failures return static `SQLD_BACKUP_TOO_LARGE` (507) and `SQLD_BACKUP_TIMEOUT` (504). Failures before publication preserve prior copies; a deadline observed after successful `finish()` can return timeout after publishing the complete copy and running retention. Existing cancellation, deadlines, atomic publication and retention remain.

- The emergency `EDGER_JS_RUNTIME=bridge` fallback refuses workers declaring `sse:` before guest execution with `SSE_RUNTIME_UNSUPPORTED` (HTTP 500 `WORKER_ERROR`), without subscribing, publishing or changing the broker; workers without `sse:`, persistent Deno and WASM are unchanged.

Release candidates up to `v0.3.2-rc.33`, whose changes are below; the sections of the later ones follow this one: `v0.3.2-rc.33` (dependency security
updates with `wasmtime` 50.0.5, version retention on a default change, on
by default, and per-app request path redaction in the log);
`v0.3.2-rc.32` (disable releases worker
processes and respects live enabled state, bundled SQLite 3.54.1 security
patch); `v0.3.2-rc.31` (Go/WASM HTTP runtime and
WASM fullstack, managed SQLD database per app with fast quota-bound
backups, host-held SSE, bounded HTTP drain, chart `managedDatabase` and
45 s Pod grace, process-wide WASM compilation cache);
`v0.3.2-rc.30` (console admin role and
temporary passwords, the cPanel admin screens, the cPanel login waiting
for login-options, egress header filtering and absolute DNS names, the
Cinzel collab hub in `sqld-ingress`, `wasmtime` 49.0.5);
`v0.3.2-rc.29` (chart `startupProbe`
and pinned Deno image);
`v0.3.2-rc.28` (`ctutils` 0.4.5
and `tokio` 1.54.1);
`v0.3.2-rc.27` (`rustls-webpki`
0.103.16 and `webpki-roots` 1.0.10);
`v0.3.2-rc.26` (files upload all or
nothing and never through a symbolic link, `wasmtime` 49.0.4,
OpenTelemetry 0.33);
`v0.3.2-rc.25` (EdgeR's own path
check on package extraction, malformed zip reads as 400);
`v0.3.2-rc.24` (egress guard for
user-chosen hosts and app secrets vault for BYOK, checked duration
parsing and `cron[]` limits); `v0.3.2-rc.23` (`zip` 9.0.4);
`v0.3.2-rc.22` (cron jobs listed with
their next run, expired API keys no longer authenticate from the cache);
`v0.3.2-rc.21` (the worker's
`request.url` carries the real origin on its own host, resolution errors
no longer reveal a hidden worker); `v0.3.2-rc.20` (console hash slot held
until the calculation ends, tenant gate errors no longer reveal a hidden
worker, fallback bundle never cached nor served broken); `v0.3.2-rc.19` (root-only worker
release command, cron follows the default version, owner-less public
routes hidden for workers with their own hosts, production platform
manifests, RustSec patches); `v0.3.2-rc.18` (root-only console
sessions and settings, grouped cPanel navigation); `v0.3.2-rc.17` (warmup
operational event, safe-Rust YAML parser, deno bundle retry); `v0.3.2-rc.16` (version
enable/disable survives restarts); `v0.3.2-rc.15` (each worker version
bundled once, off the async runtime); `v0.3.2-rc.14` (per-frame stream
timeout cancels and drains instead of recycling, wasmtime 49, Rust 1.99);
`v0.3.2-rc.13` (opt-in warmup of fresh
processes, total stream duration cap, active requests in `/metrics/stats`,
per-version recycle); `v0.3.2-rc.12` (minProcesses prewarmed on
install/promote/enable and refilled when a removal empties the group);
`v0.3.2-rc.11` (abandoned streams cancelled
in the worker, precompressed assets, configurable compression, per-worker
request metrics, minProcesses kept as a floor); `v0.3.2-rc.10` (dispatch
telemetry visible in production logs); `v0.3.2-rc.9` (abandoned streams drained
instead of killing the worker process); `v0.3.2-rc.8` (worker slot released when
a streamed response is fully produced); `v0.3.2-rc.7` (compressed app responses,
static asset revalidation, wasmtime security patch); `v0.3.2-rc.6` (cPanel
language and API key management, routing flag state); `v0.3.2-rc.5` (tenant routing, weighted
rollout, console authentication and user management); `v0.3.2-rc.4` (Rust
1.98 toolchain, rusqlite 0.40); `v0.3.2-rc.3` (tanstack public files,
type-only bundle deps); `v0.3.2-rc.2` (owned domains, metrics key,
core-worker precedence); `v0.3.2-rc.1` (published and validated on labdev:
zero-downtime host switch, 21/21 probes 200 across four promotes).

### Added

- Host-held SSE (EDG-55): a manifest `sse: {subscribe, publish, ttl,
  maxConnections}` lets a worker authorize and publish in short executions
  while the host keeps every browser connection, so no process slot, WASM
  `Store` or task is held per subscriber. A guest authorizes a `GET` on a
  `subscribe` route with `x-edger-sse-subscribe` and publishes with
  `x-edger-sse-publish` directives on a `publish` route; the in-memory
  per-process broker handles queues (64 events / 256 KiB per subscriber),
  heartbeat, TTL with a `retry:` jitter and capacity. Variables
  `EDGER_SSE_MAX_CONNECTIONS`, `EDGER_SSE_MAX_CONNECTIONS_PER_APP` and
  `EDGER_SSE_HEARTBEAT_MS`; metrics `edger_sse_*`; examples `sse-deno` and
  `sse-go-wasm`. Known limits: no history, replay or fan-out across replicas;
  a client that stopped reading holds its capacity slot until its TCP
  connection ends; revocation applies on the next reconnect (open
  subscriptions end at their TTL); SSE error replies do not emit the
  `dispatch` event. See `planning/edger/docs/sse.md`.
- WASM HTTP and Go guests (EDG-52): the `edger_http_v1.fetch` import for WASM
  modules (granted per execution through the egress guard or a private
  service transport), a response capacity derived from `maxBodySize`, an
  optional `_initialize` call for reactor modules, app secrets injected per
  execution, and the stdlib-only `go-wasm-http` example. A `kind: wasm`
  worker without `ttl` is ephemeral and recompiles its module on every
  request (about 9 s per request on the dev profile with a 6.6 MB module; the
  release cost was not measured), so declare `ttl` for Go guests. See
  `planning/edger/docs/wasm-abi.md`.
- Bounded HTTP drain on shutdown: `EDGER_HTTP_DRAIN_MS` (default `10000`, from
  the signal; `0` waits without limit, as before; an invalid value warns and uses
  the default) caps how long the HTTP server drains open connections. After the
  limit the remaining connections die with the process, after a `warn`; cron and
  the pool still shut down normally and the exit is successful. It applies to
  every HTTP connection, not only SSE. The default budgets (drain 10 s, cron
  8 s: 5 grace, 1 abort-wait, 1 margin, 1 post-abort wait; pool up to 15 s,
  33 s in total) form a ceiling when `EDGER_HTTP_DRAIN_MS` is not `0`.
  Release 0.3.2-rc.31 sets Helm `terminationGracePeriodSeconds: 45`
  by default and exposes `httpDrainMs`; increasing shutdown budgets requires
  adjusting the Pod grace too. No cluster deployment is implied.
  After aborting the cron supervisor, shutdown waits at most one more second
  and warns if it still has not stopped.
- On the short SSE execution path, a guest response cut by
  `EDGER_STREAM_MAX_BYTES` counts as an unsuccessful execution: it neither
  subscribes nor publishes, and a body of exactly that size is refused too. The
  ordinary path keeps the clean cut.
- WASM fullstack (EDG-53): `kind: fullstack` with `adapter: wasm`, `clientDir`
  and `wasmBackend: {entrypoint, apiPrefix}` serves a SPA and a WASM API in
  one package (the prefix is stripped before the guest); example
  `go-wasm-fullstack`.
- Managed SQLD database (EDG-54): the EdgeR manages one namespace per app on
  an external `sqld` (it does not start one) through
  `GET|PUT /api/admin/workers/{name}/database` and
  `POST /api/admin/workers/{name}/database/backup`, with an immutable quota, a
  sealed per-app signing key, a 12 h token renewed in the app vault as
  `SQLD_TOKEN`, and a private host-authorized path for Deno and WASM apps.
  Enabled by seven all-or-none variables `EDGER_SQLD_ADMIN_URL`,
  `EDGER_SQLD_ADMIN_KEY_FILE`, `EDGER_SQLD_USER_URL`, `EDGER_SQLD_REGISTRY_DB`,
  `EDGER_SQLD_SIGNER_KEY_FILE`, `EDGER_SQLD_MANAGED_BUDGET_BYTES` and
  `EDGER_SQLD_BACKUP_DIR`; a partial set stops the boot. No restore route, no
  delete route and no signing-key rotation. Token renewal is proven through the
  binary on the next spawn and inside the same live Deno process
  (`own_token_is_renewed_while_the_same_deno_process_keeps_its_old_env`), and
  the two-process race branch "stable 409 then 200" was not
  exercised (both runs returned 200). The Helm chart exposes these variables
  from 0.3.2-rc.31 (`managedDatabase`). See
  `planning/edger/docs/sqld-managed.md`.
- Console admin role (EDG-45, EDG-46, EDG-47): a non-root console user with
  role `admin`, signed in with a console session, manages the operators it
  covers (every permission, namespace and worker literally within its own,
  or it holds `*`): create, edit, disable, delete, reset password and revoke
  sessions. Root and other admins are listed without actions (`manageable`,
  `revocable`); only root assigns or removes `admin`, and a demotion ends the
  target's sessions. API keys with role `admin` and OIDC principals do not
  count. Created and reset users get a temporary password
  (`mustChangePassword`): until they choose a new, different one, every
  admin route answers 403 `PASSWORD_CHANGE_REQUIRED` except
  `GET /api/admin/session`, logout and `POST /api/admin/me/password`. The
  console users table gains `must_change_password` (additive, existing users
  keep 0).
- cPanel forced password change before the Shell (EDG-48): when the cPanel
  signs in with a temporary password, it asks for a new password before
  anything else. The non-dismissable change screen (current, new, confirm
  with the same policy hints as the change-password dialog) replaces the
  Shell for all three entry paths — password login, a pasted `ses-` token
  and a session restored on reload — and only `/api/admin/session`, logout
  and `POST /api/admin/me/password` are used while the flag is set: the root
  app loads the identity first and runs the data load only when
  `mustChangePassword` is false, so a 403 `PASSWORD_CHANGE_REQUIRED` from a
  data route never clears the stored session (the change screen comes back
  on the next identity check). A successful change stores the rotated token
  and loads the Shell; with no token in the answer the local session ends.
  Cached data is isolated per credential: the runtime/series/events/files
  query keys carry the token and every `["cpanel", …]` cache is removed on
  logout and on credential change, so the previous credential's data never
  renders for the next one.
- cPanel delegated user and session management (EDG-49): console admins now
  manage the users and sessions they cover from the cpanel. The Users and
  Sessions navigation entries and panels open for the root principal and for
  a `ses-` session whose user row is admin (an `egk_` key with the admin role
  string and `ses-` operators are refused by the same shared predicate);
  Settings stays root-only. The users list shows every row to the admin, with
  the role and temporary-password badges, and no action controls on rows
  whose server-computed `manageable` is false (root and other admins); only
  root sees the role selector and sends `role` on create and PATCH, while an
  admin's requests omit it and its grant pickers are limited to the
  permissions, namespaces and workers the caller itself holds (`*` keeps a
  dimension open). The sessions list renders the revoke action only for
  `revocable` rows and keeps the current session's disabled rendering with
  the logout hint. The server remains the authority for every rule.
- Egress guard for user-chosen hosts (EDG-38): an app that must call a host
  the user picked (Pinar's BYOK) cannot put that host in `allowNet` without
  also letting the worker leave through it directly, so the EdgeR serves the
  call itself. Manifest: `egress: {enabled, ports (default [443]; HTTPS
  only), connectTimeout (5s), headersTimeout (30s), idleTimeout (30s),
  totalTimeout (5m), maxResponseBytes (100mb), maxConcurrent (8)}`; with
  `enabled: true` the manifest must declare `allowNet` (it may be `[]`).
  Each Deno process of such a version gets its own Unix socket
  `guard.sock` in its workdir, the `--allow-net` of that process gains
  `unix:<guard.sock>` and `edger-egress.invalid:80` (the manifest `allowNet`
  is untouched), and the env gains `EDGER_EGRESS_SOCKET` (the socket path)
  and `EDGER_EGRESS_HOST` (`edger-egress.invalid`, a host that never
  resolves). The variables exist only while the socket is live: with no
  guard service, a failed bind or `EDGER_JS_RUNTIME=bridge` neither the
  socket nor the variables appear, one `warn` per worker and version is
  logged and the worker starts normally (a manifest `env` or a secret named
  like the two variables is dropped, in the persistent process runtime and in
  the bridge alike, so the presence of the socket cannot be faked). The task
  serving a socket ends with its process (recycle, TTL, LRU,
  shutdown) and the socket disappears with the workdir; a staged version gets
  the guard like any other (the spawn does not look at the default pointer).
  Contract: the app calls `fetch("http://" + EDGER_EGRESS_HOST + "/")` through
  `Deno.createHttpClient({ proxy: { transport: "unix", path:
  EDGER_EGRESS_SOCKET } })` with the destination in the `x-edger-egress-url`
  header; method, headers (the user's `Authorization` included) and body
  (up to 8 MiB) go through, the response (status, headers, streaming body,
  SSE included) comes back as the destination sent it. The guard resolves the
  name, classifies EVERY resolved IP (private, loopback, link-local, CGNAT,
  cloud metadata, cluster, node, documentation, reserved; IPv4 and IPv6,
  mapped and odd notations), dials the classified IP only (no second
  resolution), follows up to 5 redirects revalidating each hop and dropping
  `Authorization`/`Cookie` on a cross-origin hop. A refusal carries
  `x-edger-egress-error: <code>` and a JSON `{"error","message"}` body:
  `EGRESS_BAD_TARGET` 400, `EGRESS_PORT_BLOCKED` 403, `EGRESS_HOST_BLOCKED`
  403, `EGRESS_DNS_ERROR` 502, `EGRESS_UPSTREAM_ERROR` 502,
  `EGRESS_TOO_MANY_REDIRECTS` 502, `EGRESS_RESPONSE_TOO_LARGE` 502,
  `EGRESS_TIMEOUT` 504, `EGRESS_LIMIT` 429 (`maxConcurrent` is per worker
  version, shared by its processes, no queue), `EGRESS_REQUEST_TOO_LARGE`
  413. A cut after the response head (body over `maxResponseBytes`,
  `idleTimeout`, `totalTimeout`, the destination dropping) ends the stream
  with an error, never a silent truncation. Each call records one
  `worker.egress` operational event (worker, version, process id, outcome,
  status, duration, code; destination host and port, connected IP, bytes and
  redirect count ride the `message`) and never a header (name or value), a
  body or a query string; the per-worker counters
  `edger_egress_requests_total{worker,outcome}` and
  `edger_egress_response_bytes_total{worker}` appear at `/metrics` once a
  guard is configured (no guard, no line). Operator variables:
  `EDGER_EGRESS_BLOCK_CIDRS`
  (comma list of extra CIDRs to refuse; empty keeps the k3s pod and service
  ranges `10.42.0.0/16`, `10.43.0.0/16`), `EDGER_NODE_IP` (the node IP, also
  refused) and, for local development ONLY, `EDGER_EGRESS_ALLOW_CIDRS` (CIDRs
  the classification would refuse, such as `127.0.0.0/8`; empty by default,
  a `warn` at the first use, never set it in production). The Helm chart sets
  `EDGER_NODE_IP` from the downward API (`status.hostIP`) and has an optional
  `egress.blockCidrs` list that becomes `EDGER_EGRESS_BLOCK_CIDRS`; the dev
  variable is not exposed. The bridge fallback (`EDGER_JS_RUNTIME=bridge`)
  and wasm workers have no guard. Details and the reasoning:
  `planning/edger/docs/egress-byok.md`.

- App secrets vault (EDG-38): apps store secrets (e.g. Pinar's
  `BYOK_MASTER_KEY`) encrypted at rest in a dedicated SQLite store
  (`app_secrets(worker, name, nonce, ciphertext, created_at, updated_at)`),
  ChaCha20-Poly1305 with a random nonce per write and AAD =
  `worker || 0x00 || name` (a ciphertext copied to another worker/name pair
  does not decrypt). Admin routes: `PUT /api/admin/workers/{name}/secrets/{secret}`
  (`{"value"}`; non-empty, at most 16 KiB, name follows the manifest rule,
  the worker does NOT need to be installed), `GET /api/admin/workers/{name}/secrets`
  (names and dates only — there is no route that returns the value) and
  `DELETE /api/admin/workers/{name}/secrets/{secret}`. New catalog
  permissions `secrets:read` (list) and `secrets:write` (write and delete),
  under the existing anti-escalation and the per-worker scope of the API key;
  root covers every worker. Workers declare names in `secrets:` and the
  process backend injects each resolved value into the env of the spawned
  worker process only (never in `WorkerConfig.env` or `publicEnv`); a
  declared-but-absent secret logs one warn per worker and name and the
  worker starts normally; a record that fails to decrypt (wrong or rotated
  master key) fails closed — the secret is not injected and the error log
  never carries the value. Master key: 32 bytes from `EDGER_SECRETS_KEY_FILE`
  (base64 or raw), store in `EDGER_APP_SECRETS_DB` (default
  `<first worker dir>/.edger/app-secrets.db`). Without the key file the
  instance still boots: the vault is unavailable, the routes answer 503
  `SECRETS_UNAVAILABLE`, nothing is injected and a warn is logged at boot.
  A repeated `PUT` takes effect at the next spawn; apply immediately with
  `POST /api/admin/workers/{name}/recycle?version=<v>` (the write never
  recycles on its own). Operational events `secret.written` and
  `secret.deleted` carry worker, secret name and acting API key id — never
  the value. The state export ships a consistent encrypted copy as
  `app-secrets.db` (the master key itself is never exported). The Helm
  chart gains an opt-in `appSecrets` block (`enabled`, `dbPath`,
  `keySecret: {name, key}`) that mounts an existing Secret with the master
  key read-only and sets `EDGER_SECRETS_KEY_FILE`; the bridge fallback
  (`EDGER_JS_RUNTIME=bridge`) does not inject and logs a warn per declared
  secret. Security-model note: anyone who can install a worker version can
  read the secrets injected into that worker through its process env — the
  value is protected by the deploy permission, not by `secrets:read`.

- Production platform manifests and runbooks under `deploy/production/`
  (EDG-25, nothing applied): the `edger` namespace, the chart values
  (`fullnameOverride: edger`, Secret `edger-root`, 1 Gi request and 4 Gi
  limit), a shared `sqld` 0.24.32 with namespaces (admin API on loopback
  behind `LIBSQL_ADMIN_AUTH_KEY`, one Service per database, a
  NetworkPolicy), one backup CronJob per database, a control-plane
  IngressRoute limited to the control-plane paths, the `edger-ensaio`
  rehearsal overlay (DNS-only egress, cron off, throwaway root key) and
  the cutover and rollback runbooks.

- Console sessions and settings API (root only, all `Cache-Control: no-store`):
  `GET /api/admin/sessions` lists up to 1000 non-expired sessions of active
  users ordered by creation then id, with a `truncated` flag, exposing only
  opaque metadata (id, userId, username, role, isRoot, createdAt, expiresAt,
  current) — never a token or hash. `DELETE /api/admin/sessions/{id}` passes
  the origin gate of the other mutating console routes, validates the id as
  32 lowercase hex characters (400 otherwise, 404 unknown) and revokes
  another user's session so its token stops authenticating immediately;
  revoking your own session is a 403 guarded inside the atomic DELETE (logout
  ends your own). `GET /api/admin/settings` is a read-only allowlist of the
  runtime version, the tenant and weighted routing flags, whether password
  login is available, and the existing session, password and login policies —
  no URLs, paths or secrets.
- cPanel console: active-sessions and settings pages (root only, `Sistema`/System
  navigation group; non-root never sees the group and the page queries never
  run). Sessions lists the connected sessions in a fixed-layout grid with a
  case-insensitive search, a 30 s refresh and a confirmation dialog before
  revoking a foreign session — the current session stays blocked and only
  ends through logout. Settings shows the installation's startup values in
  read-only cards (runtime version, routing flags, password and session
  policies) with no write controls. Both pages follow the selected language
  (pt-BR, en-US, es-ES) and keep the proxy/version route prefixes.
  Layout pins: Users and API Keys put the local search on the left and the
  Refresh/Columns/create actions on the right in one wrapping row; the
  Actions column header is visible and right-aligned; Users orders Status
  before Created with an elastic username column, and API Keys keeps the
  elastic Name and Key columns (`elasticColumnIds`, backward compatible with
  `elasticColumnId`). The Columns menu drops its redundant inner label and the
  permission labels inherit the platform's default font size. The navigation
  is grouped into Management, Operations and System.
- Worker manifests may set `streamTimeout` as a duration (including `0` to
  disable it); otherwise `EDGER_STREAM_MAX_DURATION_MS` applies, defaulting to
  five minutes (`0` disables the global default). When a multiprocess streamed
  response reaches its total duration, EdgeR sends the existing cancel frame,
  drains within the configured abandon-drain limits, and reuses the process
  after a clean end or recycles it when draining fails. `/metrics` exposes
  `edger_stream_max_duration_total{outcome=...}`, and the cut emits a
  `stream.max_duration` operational event with the worker, process, request,
  duration and drain outcome. `/metrics/stats` includes each process's
  `activeRequest` (`requestId`, `ageMs`, and `streaming`), including synthetic
  health-check and warmup requests; every process item also exposes its own
  `id` while the worker-group `id` stays compatible. Admins with
  `workers:toggle` can recycle one version's processes through
  `POST /api/admin/workers/{name}/recycle?version=<versão>` without deleting
  the version or changing its activation.
- Opt-in worker `warmup` manifest field (an object with `path` and optional
  `timeout`, default 10 s): right after a process created by the
  `minProcesses` prewarm or the floor replenishment is spawned — before it
  goes `Idle` — the pool sends ONE synthetic `GET` (always GET) to it, so the
  first user request finds the code already executed once. The warmup is not
  counted toward `maxRequests` or the request metrics, a non-2xx/3xx answer
  only warns (the socket is intact), and a warmup dispatch failure only logs:
  the process is terminated and removed without automatic replenishment, and
  it never fails the boot, the rescan or the install.
- Worker warmup operational event: every warmup emits ONE `worker.warmup`
  operational event (level `info` for the `ok` outcome, `warn` for `status`
  — a non-2xx/3xx answer — and `failed` — a dispatch error —) with the
  worker, version, process id, the `warmup-<uuid>` request id, the duration
  and the answered HTTP status when there is one. The warmup success is now
  logged at `info` instead of `debug`, and a failed warmup keeps its
  `warmup_failed` termination (`SpawnFailed` policy) with a single
  `process.terminated` event.
- cPanel column visibility controls for API Keys and Users: permissions are
  hidden by default, choices persist independently per table in the browser,
  and management actions remain visible. API Keys keeps compact trailing
  columns while the name column absorbs extra space.
- cPanel searches API Keys and Users locally, with case-insensitive matching,
  pagination reset and localized empty-search results.
- Log filters support combinations of severity levels, combined with text search.
- The routing policy section stays hidden while both routing feature flags are off.
- Workers alert badges explain their disabled-version and recorded-error
  counts in a localized tooltip anchored to the corner badge, available on hover
  and keyboard focus without affecting the expansion button.
- `EDGER_BIND` environment variable: the listening IP of the HTTP server
  (IPv4 or IPv6), default `0.0.0.0`. An invalid value fails the start with a
  clear message; the port stays in `PORT`.
- `GET /api/admin/state/export` (root only): a consistent, online backup of
  the EdgeR state while the process is up. The response is a zip streamed
  from a temporary file (no 64 MiB download limit) with `user-roots/<i>/`
  (each user worker root, in index order), `core-overlay/` (the core worker
  overlay root, when present), `api-keys.db` (a consistent copy made with
  `VACUUM INTO` on the store's connection, only when a key store is
  configured) and `edger-state.json` (format, EdgeR version, creation date
  and the source paths). Transient deploy files, the raw database file and
  its sidecars, the top-level `.edger/` of the user roots and symlinks are
  excluded. The export waits up to 30 s for in-flight mutations to settle
  and answers `503 STATE_BUSY` when they do not; a mutation attempted while
  an export is running answers `409 STATE_EXPORT_IN_PROGRESS`. Restore is
  offline and documented (stop, extract the zip into the paths recorded in
  `edger-state.json`, start again): `docs/developers/06-operacao-e-testes.adoc`
  and the chart README.
- Tenant routing (opt-in, `EDGER_TENANT_ROUTING_ENABLED`, off by default):
  per-app tenant allowlists keyed by the app's full name, stored under
  `.edger-routing` and changed only by root
  (`PUT`/`DELETE /api/admin/routing-policy?name=<full-name>`). The allowed
  tenant slugs come from Tenancit's `/v1/identify` hostname directory: the
  confirmed slug is domain context, not authentication of the visitor, and
  a restricted app fails closed when the identity is missing, divergent or
  unavailable. With the flag off, no Tenancit URL or token is required and
  the EdgeR never calls it; with the flag on,
  `EDGER_TENANCIT_IDENTIFY_URL` and `EDGER_TENANCIT_TOKEN_FILE` are
  mandatory. The policy file is local to one instance; a multi-replica
  deployment still requires a shared store or control before enabling.
- Weighted version rollout (opt-in, `EDGER_WEIGHTED_ROUTING_ENABLED`, off by
  default): requests without an explicit `@version` are distributed across
  the eligible versions (public, enabled, non-staged) by an opaque session
  cohort cookie, with the selection bucket derived from the cohort and app
  name — the same session keeps the same choice, and weights express the expected distribution
  of sessions, not of every request. An explicit `@version` bypasses the
  split but still passes the tenant gate when it is enabled. With the flag
  off, the cohort cookie is not issued and the current `defaultVersion`
  serves.
- cPanel console sign-in by password or token, driven by the
  `login-options` contract and following the selected language, plus
  administration of console users (root only): create, edit, enable/disable,
  password reset and delete, with the operator's own grants and immediate
  session revocation on disable; the root is seeded when absent. Chart
  configuration can reference an existing Secret for the root password
  (`consoleAuth.rootPasswordSecret`).
- In-place editing of API key permissions (`PATCH /api/admin/keys/{id}`):
  the grants change without replacing the secret. The server validates the
  requested grants against the permission catalog, applies the
  anti-escalation rule, refuses a revoked key, and refreshes authorization
  immediately after an update.
- `ConsoleAuthService` exposes `max_observed_hash_concurrency()`: the peak
  number of concurrent Argon2 password calculations observed since the
  service started (operational diagnostic of the shared hash-slot limit —
  the slot is reserved before the calculation and stays held until it
  finishes, so the peak never exceeds the configured `with_hash_concurrency`
  ceiling).

- Cron scheduler visibility (EDG-34):
  - `GET /api/admin/cron/jobs` (permission `observability:read`) lists the
    tracked jobs ordered by worker, schedule, path and method, each with
    `version` (the version the unversioned route resolves now, `null` when
    it cannot), `state` (`active` or `draining`) and `nextRunAt` (RFC 3339
    UTC). The key's worker scope filters the list with the same predicate as
    `GET /api/admin/workers`, applied to the job's worker name, so a
    draining job of a deleted worker stays visible until it is reaped.
    `enabled` is `true` only while the scheduler runs with the root Bearer
    configured.
  - `nextRunAt` is the deadline the job task actually sleeps until, kept as
    a monotonic instant and converted to UTC when read, so a wall-clock
    step moves the published time but not the tick. It is `null` while the
    job drains, before its first sleep, and when the deadline cannot be
    represented or falls after year 9999. Time arithmetic is checked, so a
    huge valid `@every` interval no longer panics the shared supervisor.
  - `/metrics` gains the count-only gauges
    `edger_cron_jobs{state="active"|"draining"}`.
  - Job-set changes log one `info` line each: `cron job started`,
    `cron job stopped` (drain start) and `cron job drained` (reaped), with
    the resolved version. Every cron log line writes `worker`, `schedule`,
    `path`, `method` and errors Debug-escaped, and the manifest validation
    refuses control characters in `cron[]` `path`, `schedule` and `method`,
    so manifest text can no longer forge log lines.
  - The listing and the change lines resolve each worker's version once per
    request or supervisor pass (`ManifestIndex::resolve_default_version`,
    no `WorkerRef` clone), so many `cron[]` entries cost linear time
    instead of quadratic.

### Changed

- Production platform (EDG-25): the shared `sqld` memory limit is 1 Gi
  (request 128 Mi) and the backup jobs get 1 CPU and an 1800 s
  deadline, sized from the 2026-10-15 rehearsal; the runbook records
  the rehearsal times, the batched restore, warming a staged version by
  pin before promote, and secrets written without a trailing newline.

- Worker manifests (`manifest.yaml`/`manifest.yml`) are parsed with
  `serde-saphyr` (safe Rust) instead of `serde_yaml`: `unsafe-libyaml` leaves
  the dependency graph and the `RUSTSEC-2024-0449` advisory ignore is
  removed. The five duration fields (`ttl`, `streamTimeout`, `shutdownGrace`,
  `cooldown`, `queueTimeout`) now hold an `edger-core` value type instead of
  a YAML crate type, with the same accepted forms: a non-negative integer is
  seconds, a string is a duration, and a float, bool, null, negative number,
  sequence or mapping is accepted at parse time and ignored (the field's
  default applies). Measured behavior differences versus the old parser:
  duplicate struct fields (e.g. `name` twice) keep the last value instead of
  failing; `ttl: 1_000` (an underscored number) was an ignored string and
  now means 1000 s; `ttl: 0052` (a leading-zero number) used to mean 52 s
  (a string the duration parser accepted) and is now read as the float 52.0,
  which is ignored, so the field's default applies; integers beyond 64-bit
  range parse as float instead of failing; non-finite floats (`.nan`, `.inf`,
  `1e999`) are now a parse error instead of an ignored value; and a duration
  mapping with a non-string key is now a parse error instead of an ignored
  value.
- The clippy gate now covers test targets: `cargo clippy --workspace
  --all-targets -- -D warnings` in CI and the documented gates, with the
  test-target lints it surfaced fixed at the root (no `#[allow(...)]`).
- Worker versions that need bundling are now bundled ONCE per version and
  reused by every later process of that version: the multiproc spawn path
  runs `deno bundle` a single time, publishes the result atomically to
  `<worker_dir>/.edger-bundle-cache/<key>/` (inside the worker's own version
  dir, so it stays under that worker's read permission and disappears with
  the version) and every subsequent spawn reuses it. The cache key is the
  sha256 of the worker files' relpath+size+mtime fingerprint plus the
  `deno --version` output (memoized per process), the bundler arguments and
  the canonical absolute worker path, so editing a source file in place (or
  copying the version dir to a different location) invalidates it; concurrent spawns of the
  same version single-flight on one build (the others wait, bounded by the
  worker `timeout`), a failed build is never cached, and a non-writable
  worker dir keeps the legacy per-process tempdir behavior (logged once at
  `warn`). The fingerprint walk and the bundler run in
  `tokio::task::spawn_blocking` — no `std::process` on an async runtime
  thread in the multiproc spawn path. `/metrics` exposes, for the multiproc
  backend, `edger_worker_bundle_total{outcome="hit|miss|error|uncached"}`
  and each miss logs an `info` line with the worker dir name, key prefix and
  `duration_ms`. The cache dir and the legacy `.edger-bundle-*` / `.edger-bridge-*` tempdirs
  are hidden from the worker file listing and the zip download/export (direct
  paths into them answer 404; other dot files, such as `.well-known/`, stay
  visible).
- A per-frame read timeout on a multiprocess streamed body now cancels and
  drains instead of recycling: when a streamed response stalls past the
  worker `timeout` (the per-frame read timeout), EdgeR sends the existing
  cancel frame, drains within the configured abandon-drain limits, and
  reuses the process after a clean end or recycles it when draining fails —
  the same path as the `streamTimeout` total-duration cut. `/metrics`
  exposes `edger_stream_frame_timeout_total{outcome=...}` (a frame-timeout
  cut never moves `edger_stream_abandoned_total` or
  `edger_stream_max_duration_total`), and the cut emits a
  `stream.frame_timeout` operational event with the worker, process,
  request, stream age at the cut, the per-frame timeout (structured field
  `timeoutMs`) and drain outcome. A disabled drain (a `0` abandon-drain
  limit) or a failed cancel write
  recycles with the `socket_poisoned` sub-cause, as before.
- `hosts:` belongs to the worker **name**, not to a version: the host is
  answered by the version the name serves at the moment (the promoted
  default, or the highest enabled non-staged version when there is none), as
  long as that version's manifest declares the host. Versions of the same
  name may repeat the host; a different name declaring an already-claimed
  host is refused with `409 COLLISION`. The new version therefore deploys
  without downtime: install it with `staged=true`, test it at
  `/<name>@<version>/`, then promote it; rollback is promoting the previous
  version. Before, a second version with the same host answered `409`, so
  the deploy required deleting the current one first.
- An owned host is the app's entirely: when a host is claimed through
  `hosts:`, every path on it — `/`, `/health`, `/ready`, `/metrics`,
  `/api/*` and `/.well-known/*` — is answered by the owning worker, and the
  control plane (Admin API, MCP, metrics, health and the `/` redirect) only
  answers on hosts without an owner. An owned host with no version serving
  it answers `404`. The effective authority is the URI authority when
  present (HTTP/2 `:authority` or absolute-form request target, without
  userinfo), otherwise the `Host` header.
- `/metrics` and `/metrics/stats` now require a credential with the
  `observability:read` permission (or the root key): `401` without a
  credential and `403` without the permission. Breaking for scrapers that
  called `/metrics` without a key; with no `ROOT_API_KEY` set (open mode)
  the endpoints stay open.
- Core workers: the cPanel and WebIDE versions now follow the release (the
  publish job checks that the `workers/core/*` manifests match the tag, as
  it already does for `Chart.yaml`); when the bundled and the overlay carry
  the same `name@version`, the bundled version wins and the overlay entry is
  ignored with a log warning; the active cPanel version at boot is the
  persisted default pointer when valid, otherwise the highest semver among
  enabled non-staged versions. The default-version pointer of a core worker
  is written to the writable overlay root.
- cPanel installs through the Admin API follow the active-version rule: a
  cPanel older than the active one answers `activation: "inactive"` and the
  active version keeps serving until a promote; installing with
  `staged=true` does not touch the active version, and the promote is what
  switches it. An explicit enable still activates the requested version.
- TanStack Start (React and Solid): the router basepath is baked into the
  build (Vite `base` and `router.basepath`, burned into the bundle), so one
  build serves exactly one base. With `basePath: auto`, a host route answers
  at `/` and a name route at `/<name>`; serving the same build at both bases
  requires the app to resolve the base at runtime (asset URLs, router
  basepath, server-function base, auth base).
- The MSRV is now 1.98 (`rust-version = "1.98"`): compiling locally
  requires `rustup update stable` (1.98.1).
- The promote and the release-marker write in the rescan now take the
  version's mutation slot: a promote concurrent with another mutation of the
  same `name@version` answers `409 DEPLOY_IN_PROGRESS`, and the rescan
  skips, with a log warning, any version whose slot is already held — its
  pending release runs on the next rescan or boot. Before, the promote
  wrote the default pointer and the staged marker without holding the
  version slot, and the rescan ran the release command the same way.
- Helm chart: with worker persistence enabled, the core worker overlay is
  persisted on the workers PVC under `.edger/core-overlays` (new
  `runtime.persistCoreWorkerOverlay`, default `true`), so a core worker
  installed through the Admin API survives pod restarts and chart upgrades;
  before, it lived in an `emptyDir` and was lost on every restart. On image
  upgrades the highest enabled cPanel semver is active unless a version was
  explicitly promoted; a promoted version remains the default.
  `runtime.persistCoreWorkerOverlay: false` keeps the previous `emptyDir`
  behavior.
- cPanel overview: follows the selected language and shortens long worker
  identifiers in the table while preserving the full value on hover.
- The routing policy editor reflects the effective runtime feature flags
  and stays disabled in lab-dev while tenant and weighted routing are off.
- cPanel API keys: the list uses the shared DataGrid with a bounded
  permissions column, the creation action shares the page action row,
  permission badges are limited to two lines with a count and an accessible
  list of hidden permissions, and the page follows the selected language.

### Fixed

- The console login no longer flashes the password form before login-options answers.
- The files upload is all or nothing (EDG-39): `POST
  /api/admin/workers/{name}/files` used to extract the zip straight into the
  version dir, so an entry refused by path (`DEPLOY_PATH_DENIED`), a read
  error mid-archive (`DEPLOY_INVALID_PACKAGE`), a file/directory type
  conflict or an I/O error left the earlier entries written while the CAS
  revision stayed the same. The upload now extracts and validates
  everything in a `.edger-upload-*` staging dir next to the version, then
  publishes the entries in archive order, each file by one atomic rename
  over its target; an overwritten file is first kept as a hard link (a copy
  where linking fails and the file has no other link) in a backup dir, so
  the old file stays visible until the new one replaces it. Any failure
  restores the published replacements, removes what was created (a new
  `?path=` subfolder included, created level by level) and returns the
  original error. Error codes and messages, permissions (a read-only file
  is still refused), file modes and the success body are unchanged; a
  target that is not a regular file (a FIFO, socket or device) is refused
  without being opened.
  `.edger-upload-*` dirs are never indexed as a version (not even one left
  by a process that died mid-upload) and are skipped by the state export;
  the install's `.edger-install-*` staging dirs are no longer indexed
  either.

- Size values no longer overflow (EDG-38): a size whose byte value does not
  fit `u64` (for example `17179869184gb`, 2^34 GiB) panicked the manifest
  parsing in debug builds and wrapped to a small value in release builds.
  `parse_size_to_bytes` now uses checked multiplication and the value is
  invalid, exactly like any other unparseable size: `maxBodySize` falls
  back to its default (4 MiB) and the new `egress.maxResponseBytes` is
  rejected at manifest validation (`must be a size such as 100mb`). An
  `egress.maxResponseBytes` of `0` is also rejected now (`must be greater
  than 0`).

- Duration values no longer overflow (EDG-36): a duration whose millisecond
  value does not fit `u64` (for example `18446744073709552s` / a bare
  `18446744073709552` seconds, or a `cron` `@every` interval near the same
  magnitude) panicked the cron supervisor in debug builds and wrapped to a
  small value (384 ms) in release builds. The parser now uses checked
  multiplication and the value is invalid, exactly like any other
  unparseable duration (the field's default applies, or the `@every` job is
  skipped with a `warn`). It covers `ttl`, `streamTimeout` and `@every`
  (every duration field going through the checked parser).

- Manifest `cron[]` limits (EDG-36): at most 32 `cron[]` entries per
  manifest (`cron must have at most 32 entries`) and an `@every` interval of
  at least 1 s (`cron @every interval must be at least 1s`), rejected at
  manifest validation — so the install, the boot index load and the rescan
  refuse a manifest that crosses either limit; the scheduler also treats a
  sub-1 s `@every` as an invalid schedule (defense in depth). An `@every`
  the duration parser does not accept is still not rejected at validation;
  the scheduler skips it with a `warn`, as before. Before upgrading, check
  that no version the scanner admits crosses either limit: an invalid
  manifest in an admitted version (an enabled version, a version disabled
  only by the persisted `.edger-enabled` marker, or an admitted rollback
  version) aborts the whole `edger` process at boot (the index is never
  built), and a rescan answers 400 without changing the index. A version
  whose own manifest says `enabled: false` (without a marker saying
  `enabled=true`) is skipped before validation and cannot block the boot.

- Expired API keys no longer authenticate from the cache (EDG-35): a key
  cached while still valid kept authenticating for up to 60 s after its
  `expires_at`. `try_authenticate` now re-checks the cached deadline with
  the store's clock and comparison and drops the expired entry, so the
  next request is rejected. Revocation stays immediate.

- Production control-plane route (EDG-25): the IngressRoute rule is a
  single line, because the cluster's Traefik rejects a rule with line
  breaks (`invalid rule`), which left `edger.djalmajr.dev` without a
  route for 44 s during the 2026-10-15 cutover.

- Console hash slots stay held until the end of the calculation (EDG-28):
  the shared Argon2 limit's permit is moved inside the `spawn_blocking`
  closure and released only when the calculation completes, alongside the
  in-flight counter guard, so a client that disconnects mid-login no longer
  frees the slot while the calculation keeps running — abandoned
  connections can no longer push concurrent password calculations past the
  configured limit (the acquisition timeout, the `CONSOLE_BUSY` 503 and the
  login statuses are unchanged).

- The minimal relative-module fallback bundle is never published to the
  per-version bundle cache (EDG-30): when `deno bundle` fails on a registry
  error, the fallback output (a single file) is validated with the same
  mechanism the bundler already uses before `deno bundle` — a `deno info
  --json` dependency graph of the output file, run from the directory it
  will be executed in, with the same Deno executable that produced the
  original error. The real Deno parser catches a relative import left in
  the output in any form (minified `import{a}from"./x"`, re-export, comment
  `import(/* c */"./x")`, template `` import(`./x`) ``, escape
  `import("\x2e/x")` or dynamic `import("./x")`) without flagging method
  calls (`o.import("./a")`) or template text that merely looks like an
  import. A correct fallback embeds every relative module, so a `file:`
  code dependency left in a module REACHABLE from the graph roots BY CODE
  EDGES that points at a `file:` module different from the output file
  itself (the graph root) — whether or not it exists or resolves — or a
  broken output file fails the fallback with `DENO_BUNDLE_FAILED` (the
  original registry cause plus the first surviving `file:` specifier), so a
  broken bundle can no longer be cached and fail every request of the
  version; the rule no longer depends on the directory the graph is
  inspected in (the staging dir is one level deeper than the per-process
  dir the bundle is finally materialized in); a fully-resolved fallback
  serves only the current spawn (per-process, counted `uncached`) and the
  next spawn retries the real `deno bundle`. Type-only edges never count —
  a subgraph reachable only by type edges never executes, so its code edges
  are exempt from the rule — and remote / `npm:` / `jsr:` targets keep the
  previous behavior.
- The manifest `cron[]` jobs now follow the default version and track the
  index (EDG-26): instead of a fixed registration list built once at boot,
  the cron scheduler reconciles the desired job set from the `ManifestIndex`
  every 5 s (the interval is injectable in `CronSchedulerConfig`), so
  install, promote, enable, disable and delete take effect within one
  reconcile interval. Only the version the unversioned route `/<name>/`
  resolves to — the promoted default pointer, or the highest enabled,
  non-staged semver when there is no pointer, through the same resolver
  the pipeline uses — contributes its `cron` entries; enabled rollback
  versions and staged versions never dispatch. A job is identified by
  (worker, schedule, path, method) WITHOUT the version, so a promote with
  the same `cron` entries keeps the running task, and each tick dispatches
  the unversioned route resolved at tick time. Every dispatch logs one
  stable info line `cron dispatched` with `worker`, `version` (the plain
  value of the version the unversioned route resolved at that moment, or
  `unresolved` when it cannot be resolved), `path`, `method`, the
  `cron-<uuid>` `request_id` and the response `status` plus `duration_ms`
  (the dispatch duration in milliseconds); the
  missing-`ROOT_API_KEY` warning now fires once, when the desired set
  leaves empty. An unparseable schedule no longer fails the boot: the job
  is skipped and counted once in `edger_cron_failures_total` until the
  manifest changes. Each job runs its dispatches sequentially: a job
  (worker, schedule, path, method) never has more than one dispatch in
  flight — a dispatch slower than the `@every` interval delays the next
  tick instead of overlapping it. A removed job (disable, delete, promote)
  is drained, never aborted: its generation is signaled and stops
  scheduling, an in-flight dispatch finishes normally, and the generation
  stays tracked (visible as `draining_job_count`) until it is reaped —
  reconciliation never waits on a removed task (a slow dispatch cannot
  block the other workers' cron). All job-task state is owned by the
  scheduler's supervisor task alone (no shared maps, no handle
  transfers): every job task is born in the supervisor's `JoinSet` (if
  the supervisor is dropped or aborted, the `JoinSet` drop aborts the
  children, so nothing is detached), and each job key keeps a LIST of its
  live generations — repeated removals only append, the reaping removes
  the finished ones, and a new generation waits for all still-live
  generations of its key before its first dispatch (no overlap across
  repeated removals/re-adds). `active_job_count`/`draining_job_count`
  read values published by the supervisor. Only the global shutdown may
  force-stop a task: the supervisor stops admitting jobs, signals every
  generation (an in-flight dispatch is never aborted mid-flight), lets
  the in-flight dispatches finish until the grace deadline
  (`with_shutdown_grace` on `CronSchedulerConfig`, default 5 s), then
  aborts the stragglers and waits for their end — confirmed through the
  supervisor's own `JoinSet` — until the abort-wait deadline
  (`with_shutdown_abort_wait`, default 1 s). The counters change only
  through the actual reaping (never `store(0)`): after `shutdown` returns,
  `active_job_count() + draining_job_count()` is the number of tasks
  still in the `JoinSet`, and a task that does not yield by the deadlines
  is reported (`cron shutdown incomplete` warn with `remaining=<n>`, the
  counters keep the count) instead of being declared stopped; if the
  supervisor itself stalls past the external limit (grace + abort-wait +
  1 s margin) it is aborted (`cron supervisor did not stop` warn) and its
  `JoinSet` drop repeats the abort request. `EDGER_CRON_ENABLED=false`
  still disables everything.
- Worker bundling retries `deno bundle` once (300 ms) after a transient
  esbuild fetch failure before using the minimal relative-module fallback
  (EDG-14), so a cold cache under load keeps producing the real bundle
  instead of the fallback; the deno bundler test now detects the fallback
  bundle and only asserts the D29 graph property on the real `deno bundle`
  path. The legacy bridge isolate (`EDGER_JS_RUNTIME=bridge`) now runs the
  synchronous CLI runner on a blocking thread, so a bundling retry or a slow
  `deno run` no longer blocks the async runtime thread and the request
  wall-clock limit can fire.
- Per-version enable/disable now persists across restart, rescan and
  state export/import (EDG-21): the operator's choice is stored in a
  `.edger-enabled` marker inside the version dir and re-applied when the
  index loads, where it beats `manifest.yaml` `enabled` in both directions
  (a persisted `enabled=true` keeps a `enabled: false` manifest version up)
  and is applied before the `minProcesses` prewarm, so a disabled version
  stays disabled and its floor is never spawned. The toggle persist claims
  the mutation slot of every indexed version of the worker before planning
  and rolls every marker (and a cleared persisted default pointer) back on
  any later failure, so memory and disk never disagree; a toggle that turns
  off the version the persisted default pointer names clears that pointer.
  The marker is operator state, not package or user content: an install
  discards a shipped marker, the files delete API refuses to delete it
  (reserved), and a files upload skips a zip-root marker entry. The marker
  travels with the version dir through export/import.
- HTTP/2 and `Host: x.:443` no longer escape to the control plane on an
  owned host: the routing authority now comes from the URI when present
  (HTTP/2 `:authority` or absolute-form request target, without userinfo),
  falling back to the `Host` header, and the port is removed before the DNS
  trailing dot, so `x.example.:443` matches the registered `x.example`
  owner.
- Promoting a core version that only exists in the bundled root no longer
  fails with `DEPLOY_IO`: the default-version pointer is written to the
  writable overlay root (the bundled root is read-only in the image).
- Boot no longer fails when the bundled and the overlay carry the same core
  worker `name@version`: the bundled version wins and the overlay entry is
  ignored with a warning.
- Installing a newer cPanel with `staged=true` no longer disables the active
  version, which left the cPanel out of the air until the promote.
- The `tanstack` fullstack adapter now serves any existing public file from
  `clientDir` even when the path matches no `assetPrefixes`. Not served
  through that path: path components starting with `.` (a leading
  `.well-known` is the exception), the TanStack server routes `/api` and
  `/_serverFn` (also when percent-encoded), and paths with no file, which
  fall back to the SSR.
- Type-only imports pointing outside the worker (JSDoc `@type {import(...)}`
  or `import type`) no longer fail the deploy with
  `DENO_BUNDLE_GRAPH_DENIED`: the bundle graph validator now ignores modules
  reachable only through type edges of `deno info --json` (redirects
  included). Code imports to files outside the worker directory are still
  refused.
- The two console sign-in modes (password and token) no longer share the
  button progress state: each button shows progress only for its own
  request.
- The per-worker Deno cache no longer accumulates unboundedly in
  `${TMPDIR}/edger-deno-cache` (EDG-32): the per-worker cache root can now be
  set explicitly on the process isolate (`DenoProcessIsolate::with_per_worker_deno_cache_root`),
  taking precedence over `EDGER_DENO_CACHE_ROOT` (without it the previous
  rule — env var, then the shared temp dir — is unchanged), and every test
  that spawns real Deno processes in per-worker mode keeps its cache inside
  its own tempdir instead of the shared one.

- The worker's `request.url` carries the real origin on a vhost dispatch
  (EDG-33): when a request reaches the worker through its own host (the
  `Host`/authority matched one of the version's `hosts`), the orchestrator
  sends the ABSOLUTE URI `<scheme>://<routed host><path and query>` on the
  isolate wire — the routed host is exactly the matched authority (with the
  port when the client sent one) and the scheme comes from `X-Forwarded-Proto`
  (`https` when the first value of the list is `https`, case-insensitive;
  `http` in every other case, including absent or invalid). Only the
  process-backend kinds receive the absolute form, decided by the FINAL
  worker's kind: fetch, routes and fullstack — the persistent process
  harness and the legacy CLI bridge pass a scheme-bearing URI through to
  the worker's `new Request`, and the fullstack glue inserts the base AFTER
  the authority (`https://app.example` + `/app` + `/x?q=1`, for the
  uri-rewriting adapters; hono/lume read the worker-relative `x-base` as
  today) while asset and
  base matching still see only the path — so a worker that compares
  `Origin` with the origin of `request.url` (a common CSRF protection) no
  longer sees `http://edger.local` and refuses every browser POST, and
  absolute links are emitted with the real origin. Static SPA and WASM keep
  the worker-relative URI (their resolvers read the path relative to the
  worker dir), and every other path keeps the relative URI and the
  `http://edger.local` placeholder: the name route, the `@version` pin,
  the homepage fallback, the plugin base on an owner-less host, the
  authenticated control-plane invoke, cron, health check and warmup.
- EDG-42: a slow boot is no longer killed by the liveness probe. The chart
  adds a `startupProbe` on `/livez` (`probes.startup.enabled`, default
  `true`; `periodSeconds` 5, `timeoutSeconds` 1, `failureThreshold` 60, so
  5 minutes), and liveness and readiness only start after it succeeds. The
  bundle cache key includes `deno --version`, so an image with a new Deno
  rebuilds the bundle of every admitted version before the server listens
  (~53 s for 12 versions in production on 2026-10-22, when the liveness
  probe killed the first container and the apps answered 503 for about
  70 s). The image now pins Deno (`denoland/deno:debian-2.9.8` in
  `Dockerfile` and `Dockerfile.cross`), so a Deno upgrade is an explicit
  pull request.

### Security

- `wasmtime`/`wasmtime-wasi` 49.0.3 -> 49.0.4 (floor raised to 49.0.4),
  with the matching `cranelift` 0.136.4, `pulley` and `wiggle` patch
  releases: RUSTSEC-2026-0378 (panic lowering a host-created component
  model stream into a guest that expects a different payload type) and
  RUSTSEC-2026-0379 (the Cranelift aarch64 backend can jump to the wrong
  target on a large Wasm `br_table`). Both apply to the wasm worker
  backend.
- Package extraction could write outside its staging directory in
  0.3.2-rc.22 and earlier: `zip` 8.6.0 turned an entry name with a Windows
  verbatim prefix into a relative path with `..`, which escaped the
  destination on Unix. A key with `workers:install` or `files:write`, even
  one scoped to a single worker, could write anywhere the EdgeR process can
  write: other workers, the API key database and the core worker overlays.
  Fixed in 0.3.2-rc.23 by `zip` 9.0.4, which refuses those names as
  `DEPLOY_PATH_DENIED`. Upgrade, and review the keys that hold those
  permissions.

- Public owner-less routes hidden for workers with their own hosts (EDG-27):
  on a host without an owner — including the control-plane host — every
  public route that does not arrive on the worker's own hosts (the name
  route `/<name>/…`, with or without an `@version` pin, including staged
  and rollback versions; the homepage fallback; and the plugin `base`
  route) answers `404 NOT_FOUND` in the same shape as an unknown worker when
  the version that will actually receive the dispatch declares `hosts`,
  unless it opts in with `nameRoute: true` in the manifest — the rule is
  decided by the finally selected version, so a weighted-routing selection of
  a protected version is refused, and a protected default does not hide a
  chosen version that opted in. The refusal happens in dispatch preparation,
  after the final version selection and before any dispatch, and does not
  count in the worker's request metrics; the own-host (vhost) routing,
  workers without `hosts` and internal requests (authenticated control-plane
  invoke, cron with root Bearer) are unchanged. Closes the bypasses that
  reached such a worker — around the protections it puts on its own
  domain's ingress, like a Cloudflare `ipAllowList` — through
  `https://<control-plane-host>/<name>/…`, through the homepage fallback and
  the plugin base on an owner-less host, and through a weighted selection of
  a protected version.

- Hidden workers no longer leak existence through tenant-gate errors (EDG-29):
  the EDG-27 route refusal now runs before the tenant gate, so a worker whose
  final version declares `hosts` (without `nameRoute: true`) answers
  `404 NOT_FOUND` in the same shape as an unknown worker on the owner-less
  name route (with or without the `@version` pin), the homepage fallback and
  a weighted selection of a protected version — even when the tenant gate
  would deny or the identity is unavailable — and the identify call is never
  made. The tenant gate still fails closed on the worker's own hosts, and
  `nameRoute: true` workers still pass through it.

- Resolution errors no longer reveal a hidden worker on owner-less routes
  (EDG-31): on a public owner-less origin (name route, `@version` pin,
  homepage fallback and plugin base), when NO version reachable by a public
  name/pin route is admitted by the EDG-27 route guard there — every
  reachable version (enabled and public, including enabled staged, which a
  pin such as `@latest` reaches) declares `hosts` without `nameRoute: true`,
  and disabled or internal versions never count — the resolution failures
  that happened before the guard (a pin to a version that does not exist, a
  malformed semver pin requirement, and an unavailable weighted selection)
  answer `404 NOT_FOUND` in the same status, body, `content-type` and
  `content-length` as an unknown worker of the same name size, with or
  without tenant routing, without calling identify and without falling back
  to the default version. The route refusal and the normalized failure on a
  homepage answer exactly what the absence of that route answers
  (`no homepage configured`), never the app's real name. On a plugin base
  the refusal is not imitated: the SAME original path is re-resolved through
  the router excluding that base and dispatched through the normal flow
  (weighted selection, route guard and tenant gate of the new route), so the
  answer is exactly what the router answers without the base — the next
  matching base, the nominal route, the homepage or its absence, or the
  router's own errors (the `HOMEPAGE` signal and `PARSE_ERROR` included) —
  and the hidden app never receives the dispatch. Internal requests (root),
  the worker's own hosts and `nameRoute: true` versions keep being served by
  the alias. The detailed errors (`version X not available`,
  `invalid semver requirement`, `503 application not available`) remain for
  apps with at least one admitted reachable version (no `hosts`, or
  `nameRoute: true`), on the worker's own hosts and for internal requests.

- Worker `release` command (EDG-24): only root may declare it — an install
  by a non-root key (`workers:install`) of a package with a non-empty
  `release`, and a non-root files upload (`files:write`) writing the
  version-root `manifest.yaml`/`manifest.yml` with a non-empty `release`,
  are refused with `403 RELEASE_REQUIRES_ROOT` before any write. The root
  is decided by the canonical destination (`path=.` and other root aliases
  are covered), the refusal is monotonic over every root manifest entry
  (both names, any order) and the upload manifest inspection has an
  aggregate 1 MiB budget across all root manifests — the sum of the
  declared sizes is checked before reading any entry and the sum of the
  bytes actually read is enforced too (`413 PAYLOAD_TOO_LARGE` over it).
  Reserved and manifest names are compared by Unicode case folding (double
  fold, upper then lower): `MANIFEST.YAML`/`Manifest.yml` count as the
  version-root manifest and `.EDGER-RELEASE` — including Unicode aliases
  such as `manife\u{17F}t.yaml` and `.edger-relea\u{17F}e` (long s) — as the
  reserved names; a non-root upload never writes a Unicode alias of the
  manifest name at the version root, even without `release`. The intended
  production target is Linux (case-sensitive filesystem), where the rule is
  conservative. The release subprocess now starts from a clean environment
  (only `PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL` plus the manifest `env`)
  and no longer inherits `ROOT_API_KEY`, `EDGER_*` or any other variable of
  the EdgeR process environment. `.edger-release` is a reserved
  EdgeR marker: the files delete answers the batch with a per-path error
  `code: FORBIDDEN`, message `"reserved file"` (HTTP 200), uploads skip a
  zip-root entry named like it, and a marker shipped inside a deployed
  package (including under the single wrapper folder and in case/Unicode
  variants) is purged before the version routes, so `release: completed`
  only reports a real run.
- EDG-37: package extraction (install and files upload) no longer rests on
  the `zip` library alone to keep entries inside the destination. After
  `enclosed_name`, EdgeR accepts a path only when every component is a
  plain name (no `..`, root, drive or verbatim prefix, `.`, `\` or NUL, and
  not empty) and re-checks that the joined target stays under the
  destination, all refused as `DEPLOY_PATH_DENIED`. A directory entry that
  points at the package root (`./`) is still ignored. A zip entry that cannot
  be read (declared size smaller than the content, wrong CRC, invalid
  deflate) now answers 400 `DEPLOY_INVALID_PACKAGE` instead of 500
  `DEPLOY_IO`.
- EDG-40: the files upload (`POST /api/admin/workers/{name}/files`) never
  follows a symbolic link below the version directory, in an intermediate
  or in the final component, even one planted from outside EdgeR and even
  one pointing back inside the version. A `?path=` segment that is a link is
  403 `FORBIDDEN` (`path crosses a symbolic link`), including a link in a
  cycle or to a target without search permission; a zip entry that meets a
  link is 400 `DEPLOY_PATH_DENIED` (`zip entry crosses a symbolic link:
  <entry>`). A refusal, including one caused by a link, undoes the whole
  upload; only a concurrent change that blocks the rollback itself (a
  version directory turned into a link mid-upload) leaves that step undone,
  logs a `warn` and keeps the backup dir for manual recovery. A link that was
  the final target is no longer written through. On the version side every
  operation (path walk, directory creation, write probe, backup, publication
  and rollback) is relative to directory descriptors opened one component at
  a time with `O_NOFOLLOW`, so a link swapped in between a check and the
  write fails the open instead of being followed. The guarantee is that the
  write never follows a link and acts on the directories opened at the
  start; since a descriptor pins the inode, not its place in the tree, an
  outside process that moves one of those directories out of the version
  during the upload is not stopped by it, and guarding against that is up
  to whoever has access to the node's filesystem.
- Egress guard responses and DNS (EDG-51, EDG-57): a destination could
  forge the guard's protocol headers in its own answer (for example
  `x-edger-egress-error: EGRESS_HOST_BLOCKED`) and the app could not tell
  the forgery from a real refusal; every `x-edger-egress-*` header
  (case-insensitive) is now stripped from the forwarded upstream response on
  every hop that reaches the worker, including the final answer after
  redirects, while the guard's own refusals keep `x-edger-egress-error`.
  And name destinations are resolved ABSOLUTE: the guard passes the name
  with a trailing dot to the resolver (adding at most one), because the
  pod's OS resolver otherwise applies the cluster search domains
  (`ndots:5`) and expands `svc.ns` or `kubernetes` into a cluster Service
  name — a 403 (the name exists and its IP is blocked) versus a 502
  `EGRESS_DNS_ERROR` (it does not) revealed which Services exist. The SNI,
  the `Host` header and every event field keep the name without the added
  dot.

### Dependencies

- `wasmtime` and `wasmtime-wasi` 49.0.4 -> 49.0.5 for RUSTSEC-2026-0422,
  RUSTSEC-2026-0423 and RUSTSEC-2026-0424 (the `cranelift`, `pulley` and
  `wiggle` crates move with them).
- `zip` 8.6.0 -> 9.0.4 for RUSTSEC-2026-0367, RUSTSEC-2026-0368 and
  RUSTSEC-2026-0369. Those advisories cover `ZipArchive::extract()` and
  `ZipStreamReader::extract()`, which EdgeR does not call: the install
  and the files upload extract entry by entry through `enclosed_name`,
  write plain files and apply no Unix mode and no symlink from the zip.
  The new major also validates more, so some malformed packages that
  were accepted before are now refused, among them:
  - an entry that holds more bytes than its declared uncompressed size
    (zip 9.0.1). A manifest entry that under-declares its size and goes
    past the manifest cap is now `400 DEPLOY_INVALID_PACKAGE`
    (`failed to read manifest entry: ...`) instead of
    `413 PAYLOAD_TOO_LARGE`; during extraction the same read fails as
    `DEPLOY_IO`;
  - an entry name with a separator inside a Windows verbatim path
    component (zip 9.0.4), now refused as `DEPLOY_PATH_DENIED`.

- `rustls` 0.23.46 and `wasmtime`/`wasmtime-wasi` 49.0.3 (lockfile only)
  for RUSTSEC-2026-0346 to 0349 and RUSTSEC-2026-0352 to 0364.

- `wasmtime` and `wasmtime-wasi` 36 -> 49 (49.0.2) and `wat` 1.261.0: the
  WASI preview1 bindings moved from `wasmtime_wasi::preview1` to
  `wasmtime_wasi::p1`; the sandbox capability configuration, the
  epoch watchdog and the memory limits are unchanged.

- Wasmtime and wasmtime-wasi 36.0.16 patch the RustSec advisories
  RUSTSEC-2026-0316 and RUSTSEC-2026-0314 while keeping the current major.

- `tokio` 1.53.1, `bytes` 1.12.1, `thiserror` 2.0.21 and `futures-core`
  0.3.34.
- `hyper` 1.12.0, `uuid` 1.27.0 and `serde_json` 1.0.151.
- `docker/login-action` v4 and `docker/metadata-action` v6 in the release
  workflow.
- `rusqlite` 0.40.2 with the `fallible_uint` feature: the 0.40 line drops
  the `u64` `ToSql`/`FromSql` impls, and the feature restores them as
  fallible conversions, so the key store keeps its `u64` fields. The
  embedded SQLite it ships moves 3.46.0 to 3.53.2 (`libsqlite3-sys` 0.30.1
  to 0.38.2); existing key stores open and migrate — the review probed an
  `api-keys.db` created by the 3.46.0 amalgamation: it opens, keeps
  `journal_mode delete`, preserves the row and `created_at`, and accepts
  the `user_version` migration.
- Rust 1.99 toolchain in the workspace `rust-version`, the `Dockerfile`
  and `Dockerfile.cross` builder images, the three GitHub Actions
  `dtolnay/rust-toolchain` steps, and the GitLab CI job images.
- `oven/bun` 1.4.2 in the frontend build stage of both Dockerfiles.
- `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp` and
  `opentelemetry-appender-tracing` 0.32 -> 0.33.1 and
  `tracing-opentelemetry` 0.33 -> 0.34.0, together, behind the optional
  `otel` feature (compiled into the release images; the export only runs
  when `EDGER_OTEL_ENABLED` and an OTLP endpoint are set, which the
  production values do not do); same signals, features and
  `OTEL_*` variables. Upstream change kept: the OTLP exporters now retry a
  failed export up to 3 times with backoff (off the request path, in the
  batch processor).

## [0.3.2-rc.41]

- A forced install of a draft ends the processes of the files that it replaces before the `on-deploy` health check. One of them could answer the check, and code that had never run was approved (EDG-186).
- Folders without write permission inside a version, which a `release` may leave, no longer keep EdgeR from removing it. Files that cannot be removed at all are a `warn` with their place, and not an error of an install, a refusal or a delete that is done; the refused version leaves its place by a rename, and the processes end in every case (EDG-186).
- On Linux, a Deno process of an app ends when EdgeR is killed, also without `EDGER_SPARE`: one in a loop kept running outside a container (EDG-155).
- An OIDC provider whose discovery document has another `issuer` than the configured one is refused, before its keys are read (EDG-182).
- Experimental: with `EDGER_JS_RUNTIME=workerd`, the output of `vite build` with the Cloudflare plugin installs as it is. `wranglerConfig` of the manifest is the path of a `wrangler.json` or `wrangler.jsonc` inside the version (without it, the root, as before); the paths of that file are relative to its folder, and `..` is accepted while the path stays in the version, also after its links. A field that EdgeR does not accept passes when it is empty (`null`, `[]`, `{}` or an object with only that), and any content of it, `false`, `0` and an empty text included, is refused by its name. The fields that a build writes about itself have no effect, and `rules` is accepted only in its default form. A D1 database, a KV namespace or an R2 bucket without an id uses the name of its binding, as workerd does; when that is the declared id of another one of the same kind, the package is refused. To declare another id later opens an empty store, and the data stay under the old one. `ai` and `send_email` are still refused. The configuration, wherever it is, cannot be in the public folder (EDG-165).
- The image has workerd (`/usr/local/bin/workerd`), and the chart accepts `runtime.jsRuntime: workerd` for a release of its own; any other unknown engine fails the render. `EDGER_JS_RUNTIME=process`, which the image and the chart set, is the Deno engine without a warning. `workerd` is found on `PATH` without `EDGER_WORKERD_BIN`, which did not work before (EDG-154).
- `EDGER_SPARE=on` (off by default, Linux only) keeps a second EdgeR process loaded in the same container. When the first one ends, or does not answer for 10 seconds, the second one takes its place after it reads the state again: new connections wait instead of being refused, and only the requests that were in the dead process are lost. The processes that the dead one had started are stopped first, and under memory pressure the second process gives way before any app of the first one. When both end at once, a new active one starts, and a pause for memory still holds. Metric `edger_spare_ready`, event `instance.takeover`; guide in `planning/edger/docs/spare-instance.md` (EDG-164, EDG-155, EDG-184).
- When the database of the console cannot be read in time, a session, a key, a user or the current password is no longer taken for an invalid one: the answer is 503 `CONSOLE_STORE_UNAVAILABLE`, on the Admin API, on `/api/mcp`, on `invoke` and on a request marked as internal, and the same credential works again afterwards. For an API key the code was `STORE_ERROR` (EDG-157).
- An instance that starts while another one uses the database of the console, the app secrets vault or the managed database registry waits for them, for up to 60 seconds in all, and one `warn` for each says which one it waits for. After that the start fails, also for the vault and the keys, which were left out before. What it waited is taken from the 240 seconds of the apps at the start (EDG-160).
- Writing, listing or removing an app secret while another instance uses the vault no longer holds the visits to the apps (EDG-160).
- An app receives `x-edger-internal` only in a request with the root credential, and then once and as `true`. Before, any other value, and a repeated header, went from a visitor to the app (EDG-161).
- With two instances on one volume, a login, a password change or a change of keys, users or sessions waits up to 5 seconds for the other instance to finish writing, instead of failing at once with 503 `database is locked`. With a long reader of the file, such as a copy, the whole wait is of at most 10 seconds, the queue of changes included. Meanwhile the console still reads, and a visit to an app never waits for that file (EDG-156).
- A `PUT` of the managed database of an app that reads the namespace while sqld still creates it waits up to 5 seconds for its key, instead of recording a `conflict` that had no way back; if the key does not come the answer is 503 `SQLD_UNAVAILABLE` and nothing is recorded. The reason of a failure of the database, and the version of the app that does not allow one, are now in the log, also when the client of the `PUT` left (EDG-159).
- Experimental: `EDGER_JS_RUNTIME=workerd` runs the JS apps of the whole installation on workerd (`EDGER_WORKERD_BIN`, default `workerd` on `PATH`), for apps built for Cloudflare Workers with a `wrangler.json` in the version root and `no_bundle: true`. One process per version serves all of its requests, so `maxProcesses` is the number of requests at once (32 when the manifest does not say) and `memoryMb` is of the whole version. After a request that ends early, a process that gives no sign of life for 5 s is killed. A request that reaches a process that is ending, before anybody accepts its connection, goes to the next process (EDG-185). EdgeR writes the configuration that workerd reads, and an install refuses, with 400 `DEPLOY_INVALID_PACKAGE`, what it does not apply: `workflows`, `allowNet`, `egress`, `sse`, any kind but `fetch`, a secret with a name that workerd itself reads (such as `HTTPS_PROXY`, `LD_*` or `OTEL_*`), and an `assets.directory` that is the version root or contains the main file, the `wrangler.json` or the manifest. `request.url` always starts with `http://`, the network access of an app is not controlled beyond the refusal of private addresses. Nothing changes with `deno` (the default) or `bridge`; another value now logs a `warn` (EDG-152).
- Experimental: with `EDGER_JS_RUNTIME=workerd`, an app can use D1, KV, R2, Durable Objects with alarms, queues and `triggers.crons`. The data are in `.edger/workerd-data` of the first worker root, one private folder per app for all of its versions, and one process at a time has it open, which a lock that the process inherits guarantees. Only the default version opens the data: another one answers 409 `WORKERD_DATA_OTHER_VERSION`. A promote, rollback, recycle or forced install has a short stop while the old process ends its visits (10 s at most); visits wait for it up to their `timeout` and then get 503 `WORKERD_DATA_BUSY` with `Retry-After`. An app with a cron, a queue consumer or a Durable Object always has a process, which is killed when it gives no answer for 5 s (it is asked every 30 s, while it has no visit: a visit has its own `timeout`) and then waits longer and longer before it starts again, until its version is changed, recycled or enabled, and `EDGER_CRON_ENABLED=false` turns these crons off too. Deleting an app keeps its data, and the answer says `"data": "kept"`. The state export leaves them out and says so, and there is no disk limit (see `edger_workerd_data_bytes` in `/metrics`) (EDG-153).
- Experimental: with `EDGER_JS_RUNTIME=workerd`, the D1 migrations of `migrations_dir` (and `migrations_table`) are applied when the process of the default version starts, before any visit. Each file and its line in the control table are one transaction. A file that fails keeps the version from starting, with 503 `WORKERD_MIGRATION_FAILED` and the reason in the log, until a rollback or a repair; a long migration has 10 minutes of its own. Two routes for root: `POST /api/admin/workers/{name}/data/backup` copies the data of an app that is running, keeping the last three copies on the same volume (each copy is compared with its own index before it is kept: the size and MD5 of every file of R2, and the files of KV; one that does not agree is made once more and then refused), and `DELETE /api/admin/workers/{name}/data?confirm=<name>` deletes the data of an app that is no longer installed. To restore is a procedure in the guide (EDG-163).
- A backup of the app secrets vault or of the managed database registry put in place with `mv` is used from the next operation on, without a restart; recycle the apps that need it. A file that cannot be used, or no file, makes the operations fail, and nothing is created at the path. A file in WAL mode, or with a `-wal` or a `-journal` of the previous one next to it, is refused with the reason in the log, and nothing is removed: use a backup made with `VACUUM INTO` or by the state export (EDG-147).
- Two instances on standby that cannot read the app secrets vault no longer take each other for a new leader, so one of them leads after the 60 seconds (EDG-148).

## [0.3.2-rc.40]

- **Check the proxy in front of EdgeR before updating if it changes the `Host` header.** A request whose host EdgeR cannot read is refused with 400 `INVALID_HOST` before any route, with and without `EDGER_APPS_URL` (EDG-118). It happens with more than one `Host`, bytes outside ASCII, a port that is not a number up to 65535, a user, a path, a list, a space, an empty label, or anything else that is not a DNS name, an IPv4 address or an IPv6 one in brackets, with an optional port. Before, such a request was answered as if its host had no owner. A missing or empty `Host`, a Service name, `localhost`, an address with a port and a final dot are read as before. When a proxy sends such a value, every request that comes through it gets that 400, and the log has one `warn` a minute with `INVALID_HOST`, the start of the value and how many were refused. A request with the host in the URI (`:authority` in HTTP/2, or the absolute form) now has that same host in the `Host` header that the app receives.
- The apps without a domain of their own can have an address apart from the console (EDG-118). The new option `EDGER_APPS_URL` (chart `appsUrl`, empty by default) takes one origin, such as `https://apps.example.com`, and needs the console host in `EDGER_RESERVED_HOSTS`. With it, the hosts of that list answer only the control plane, the console and the WebIDE, and the new address answers only the apps, on the routes they already have (`/<name>/`, `/<name>@<version>/`, `base`, and `/` for the app with `base: /`); anything else there is a 404. Every other host is as before: the domain of an app, the Pod address, the Service name. No app may declare the host of the new address (`HOST_RESERVED`). `GET /api/admin/session` returns `appsUrl`, and "Open URL" in the console and the Preview of the WebIDE open the apps there, existing projects included. A service worker that an app registered before at the console address is removed, by the console, by the WebIDE, or by the first update of its script; a page kept in the HTTP cache of the browser can still open until its `max-age` ends. `invoke` answers 403 when a browser opens it as a page, and its answers carry `Content-Security-Policy: sandbox`. An invalid value stops the boot with the reason. Before turning it on, prepare the DNS name, the certificate and the route of the address: from the restart on, the apps no longer answer at the console address. Without the option nothing changes.
- Console: an action that fails now says so, with the focus on the reason. A failed deletion of a key says whether the key still works; a confirmation stays open until its answer and can be tried again. This also covers users, sessions, versions, files, the copy of a new key and Refresh, and without a network an action fails at once instead of running later (EDG-149).
- Console: a refusal that arrives late, from a session that ended, no longer takes the data or the session from the next one (EDG-149).
- WebIDE: a click on a problem takes the cursor to its line and column (EDG-149).
- WebIDE: the search shows how many results it found and marks each one, a regular expression no longer skips the rest of a line, and `$` works in files with Windows line endings (EDG-149).
- WebIDE: without a network, a project opens and the Preview says what happened; below 640 px of width, the buttons of the Preview and of the panel leave the header (EDG-149).
- Console: API Keys, Users and Settings keep their data, with the outdated data notice and a Try again button, when a new read fails; without data, they say what happened and have the same button (EDG-145).
- WebIDE: the Preview says why when the address of the apps cannot be read, with a limit of 30 seconds and a Try again button, instead of staying empty, and it opens no app until it knows the right address (EDG-145).
- WebIDE: the Search icon puts the focus in the field, a search without a match says "No results.", and a result opens the file with the cursor at its line (EDG-145).
- WebIDE: below 640 px of width, the screen says that the editor needs a wider window instead of showing an empty area (EDG-145).
- WebIDE: Problems shows a manifest version that EdgeR would refuse, with the message of the deploy (EDG-145).
- Deleting, listing and downloading the files of an app, and the markers EdgeR keeps in each version (`.edger-revision`, `.edger-enabled` and `.edger-release`), no longer go through a symbolic link out of the version directory. A delete whose path crosses a link answers `FORBIDDEN` for that path, a link that ends inside the version can still be listed and downloaded, and a marker that is a link counts as one that cannot be read (EDG-41).
- A version has at most 256 folders one inside the other: an install or a files upload that would pass it is refused with 400 before any write, and so is the download of a folder that is deeper. A state export with a folder that it cannot read now fails and names it, instead of leaving it out (EDG-41).
- With a managed database, the boot check that keeps the key files out of the directories that apps can read also resolves the path of the Deno cache by its text (EDG-143, EDG-146).
- The unmaintained `chrono` (RUSTSEC-2026-0543) and `saffron` crates are gone: `jiff` keeps the time, and EdgeR reads the `cron` expressions itself, with the same accepted expressions, the same schedules and the same date texts. No expression can stop the cron of the other apps (EDG-100).
- Console: a read that gets no answer ends after 30 seconds and shows the error, or the outdated data notice when there is data; writes, installs, uploads and downloads keep no limit. The Files tab of an app also says when it is loading or failed, instead of showing an empty folder, and has a button to try again (EDG-141).
- Console: only a credential that EdgeR refuses (401 or 403) ends the session. When the first load gets no answer, a network failure, a 5xx or something that is not the answer of EdgeR, the console keeps the session, says what happened, tries again by itself and has a button for it. The sign-in page says when the credential was refused (EDG-141).
- Console: a screen that the credential may not open says which permission is missing and asks the API for nothing. This now covers Observability, Logs and Files opened by their address, and the Files tab only appears with `files:read` (EDG-141).
- WebIDE: Duplicate copies the project as it is now, also right after coming back to the dashboard, and Ctrl+Shift+F (Cmd on macOS) opens the search of the project with the focus in its field (EDG-139, EDG-142).
- WebIDE: a deploy only succeeds with the answer of the installation of the name and version sent, so a 200 from a proxy is a failure, and the version is checked before the upload by the rule of the server. The reason of a failed deploy or validation appears in full below the header and in Logs (EDG-139).
- A change made through the admin API or MCP now goes to its end when its client disconnects (EDG-142): an install, with or without `force` or `staged`, finishes or is fully undone even when the connection closes during its `release`, with nothing left in `.edger-swaps` and no version left turned off. The mutation slot and the leader lock are held until then, and the shutdown waits as before. Creating a user, changing or resetting a password and the managed database backup still end with their request.
- An enabled internal draft whose version is not a full semantic version no longer takes the host and the routes of its app out of service when the app has another version that can answer, and `enable` and `disable` without a version leave it out too; the `warn` in the log now covers internal versions too (EDG-142).
- A visit under a `base` looks for the default version once per app instead of once per version (EDG-142).
- An instance on standby that cannot read the app secrets vault or the managed database registry now leads after 60 seconds in a row of that failure, counted from when the leader left, and starts every app process again; a `warn` says so and to restore the file and restart the instance (EDG-122). Any other failure still holds it.
- Deleting an app, or one version of it, also clears its recent errors from "Needs attention" in the console (EDG-141).

## [0.3.2-rc.39]

- An app whose bundle keeps reaching the time or memory limit holds the others back less (EDG-110). The pause after a limit was always 60 s; now it doubles with each further limit of the same files, up to 480 s, and starts again at 60 s when the bundle works or a file of the app changes. A bundle stopped because the whole container was running out of memory still waits 60 s, and that does not make the next pause longer. During the pause the error keeps its code (`DENO_BUNDLE_TIMEOUT` or `DENO_BUNDLE_MEMORY`) and now says that the bundle is paused, in how many seconds EdgeR tries again, and the way out: deploy the server already bundled in a single file. These answers no longer open the circuit breaker of the app; the limit itself still counts.
- The egress guard records rare ends of a call correctly (EDG-137). An app that closes the connection with only the last bytes of the response unread is `ok` when the destination ended the response, as it already was with `Content-Length`. An app that ends only its writing side and goes on reading gets the whole response, and the end of the connection without a delay of up to 1 s; before, the response was cut.
- **Check before updating if a JS fullstack app declares `ssrEntrypoint` without `entrypoint`, and check the values of the manifests that you publish** (EDG-140):
  - The process of a JS fullstack app now starts with `ssrEntrypoint`, also when the package has an `index.html`, `index.ts` or other `index.*` at the root, or `main`/`module` in `package.json`; before, that other file was opened. This also applies to versions already installed, from the next start. An `entrypoint` written in the manifest is the one that is opened: declare it to keep another file. That now holds also for the process that replaces one stopped by the memory limit, and with `EDGER_JS_RUNTIME=bridge`; both opened `ssrEntrypoint`.
  - An install (HTTP, MCP, `force` and `staged` included) refuses, with 400 `DEPLOY_INVALID_PACKAGE` and before anything is written, an unknown `kind` (the message lists the accepted ones; `static-spa`, which was never one of them, still installs when the `entrypoint` is an `.html` file) and a value that EdgeR cannot read in `timeout`, `idleTimeout`, `warmup.timeout`, `ttl`, `streamTimeout`, `shutdownGrace`, `cooldown`, `queueTimeout` or `maxBodySize`, such as `1d`, `1.5s` or an empty text. Before, the default took its place without a word. A duration is a whole number of seconds or one with `ms`, `s`, `m` or `h`; a size is a whole number of bytes or one with `b`, `kb`, `mb` or `gb`. What worked before is still accepted.
  - An install also refuses a JS fullstack package whose `clientDir` is not a folder of it, unless it has a `release`, which may create the folder.
  - A version already installed with one of those values loads as before, with the default, and the log has one `warn` for it at each load. Look for `manifest values that EdgeR does not understand`, and correct the manifest before publishing the next version.
  - The error of a refused install or files upload has at most 2,000 characters: a longer one keeps its start and its end. That includes the output of a failed `release`.
- The console says when it is loading, when it failed and when a number is old (EDG-133). In Logs, Observability and Active sessions, an error before the first answer stays on the screen until there is data, instead of giving way to the loading state at every attempt. Overview shows that its numbers are loading, or the error, never a `0` that the API did not give. When the API fails after data was shown, Overview, Observability, Logs, Workers and Active sessions keep the data under a notice with the time of the last update, which goes away with the first good answer. For that, an API that does not answer no longer signs out a console that already shows data; a refused credential (401 or 403) still does. A read that the server refuses with 401 or 403 drops the data that it had shown, and the screen shows an error instead. Without `observability:read`, Overview and Workers leave out what depends on it (requests, processes, capacity, health and recent activity) and no longer ask the API for it, instead of showing zeros or errors; Needs attention still lists the disabled versions and the recent errors. The search and the level filter of Logs fit narrow screens.
- An app that answers on an address shared with the console no longer sends headers that act on the whole origin: EdgeR removes `NEL`, `Report-To`, `Reporting-Endpoints`, `Strict-Transport-Security`, `Clear-Site-Data`, `Alt-Svc`, `Accept-CH`, `Origin-Agent-Cluster`, `Set-Login` and `Use-As-Dictionary`, as it already did with `Service-Worker-Allowed`. Cookies stay, and on the own host of the app nothing changes; to use these headers, give the app its own host. On the shared address, a service worker script is always answered in full: the app does not receive `If-None-Match` or `If-Modified-Since`, the answer carries `Vary: Service-Worker`, and a 304 of the app becomes 502 `SERVICE_WORKER_NOT_MODIFIED`. A refused script (`SERVICE_WORKER_SCOPE`) records the operational event `worker.service_worker_scope`, at most one per app and version in a minute (EDG-136).
- **An app reaches only the query paths of its managed database**: `GET /v2`, `/v3` and `/v3-protobuf`, `POST` to their `/pipeline`, and to `/v3/cursor` and `/v3-protobuf/cursor`, written exactly so and without a query string. `@libsql/client` over HTTP and the Go example work as before. Any other request to the database is refused with 403 `EGRESS_DATABASE_PATH_DENIED` and does not leave EdgeR; provisioning and backups are unchanged (EDG-104).
- **Check before updating if an app declares `base:` in only some of its versions, or if two apps declare the same one.** A `base`, `/` included (`GET /` itself still goes to the console), is now always answered by the default version of the app, the one that answers `/<name>/`, so going back to an earlier version also takes its `base` back, at once and after a restart (EDG-101):
  - When the default version does not declare the `base` that another enabled version declares, that address is no longer served by the app: it answers what it would without the `base` (404 when nothing else is there). Declare `base:` in every version that may become the default. Staged and internal versions never answer a `base`.
  - A `base` belongs to the app that declares it in any installed version, a disabled one too. An install or a files upload that declares the `base` of another app answers `409 COLLISION` before anything is written; delete the versions that declare it first. Two apps already on disk with the same `base` both keep loading, with a `warn`, and can go on publishing.
  - An app with an enabled version that is neither a full semantic version nor `latest` (for example `1.0`, `2` or `v1.0.0`) no longer answers its `base`, as it already did not answer `/<name>/`; one such version is enough, also next to a full one. The log has a `warn` for each at boot. Install the app again with a full version, such as `1.0.0`, and disable or delete the old one.
- An install (HTTP, MCP, `force` and `staged` included) refuses such a version with 400 `DEPLOY_INVALID_PACKAGE`, before anything is written. This also applies to an app used only at `/<name>@1.0/` or on its own host, which keeps answering there with what is already installed: number its next version in full, such as `2.0.0`. A package without a version is still `latest` (EDG-101).
- While a `force` install runs, the app keeps the `base` and the hosts of the version being replaced, so when the `release` or the health check fails that version comes back whole (EDG-101).
- The hosts of a manifest changed by a files upload or a files delete belong to the app at once, so another app cannot declare them before the next restart. The routes still change only with the next load, and a host stays owned while any installed version declares it on disk (EDG-116).
- With a managed database, the boot check that keeps the key files out of the directories that apps can read also covers the apps that the boot leaves out, such as one with an invalid manifest. Move the key file when the boot now stops with `a key file lies inside a guest-readable root` (EDG-117).
- A reader of the log that stops reading no longer stops the visits. EdgeR wrote each log line straight to the standard output, so when that pipe was full every visit waited, while `/health` and `/ready` still answered 200. The lines now go through a queue of at most 8,192 lines and 8 MiB, written by a thread of its own. When it is full the new lines are dropped: the new metric `edger_log_dropped_lines_total` counts them, and one `warn` with `dropped_lines` tells how many when the output is back. Every normal exit writes what is in the queue and waits at most 1 s for it; a process ended by `SIGKILL` loses it. The messages about the resource limits of an app process go from the standard error to this log. The shutdown budget goes from 36 s to 37 s: with `updateStrategy: RollingUpdate` the chart now asks for `terminationGracePeriodSeconds` of at least 42 (the default is 45) (EDG-123).
- The log shows the messages of the `edger` program itself with the default filter. Before, warnings such as an unavailable app secrets vault, an API key store that does not open, a console without authentication or an invalid variable were dropped. A filter in `EDGER_LOG` or `RUST_LOG` is used as it is: add `edger=info` to it to see them (EDG-113).
- Chart: a large number without quotes in the values (from 1,000,000) reaches EdgeR as it was written, and no longer as `1.2e+06`, which EdgeR does not read. It applies to `httpDrainMs`, `bundle.*`, `sse.*`, `compression.minBytes` and `managedDatabase.budgetBytes` (EDG-124).
- The `entrypoint` of a static app has to be a file of the app when it is served; anything else answers `SPA_ENTRYPOINT_DENIED` (EDG-138).
- An install (HTTP, MCP, `force` and `staged` included) refuses a package without the file that starts the app, with 400 `DEPLOY_INVALID_PACKAGE` and a message that names the field and the path, before anything is written. Before, the version was accepted, could become the default and answered 500 `UDS_ENTRYPOINT_MISSING`. The file is the one the runtime opens: `entrypoint` (or `module`/`main` of `package.json` when the manifest has none), and `ssrEntrypoint` for a JS fullstack app without an `entrypoint`. A package with `release` is not checked, because the command may create the file, nor is a fullstack site whose files answer every path (Lume with `clientDir`), and versions already installed are unchanged (EDG-129).
- Deploying from the WebIDE no longer erases what is written meanwhile. The end of a deploy only adds its result (name, version, Preview, Deployments and Logs) to the project as it is then, also when another project is open; what was deployed is still the project of the start. A failed deploy is now listed in Deployments with its message, and in Logs, and the steps show where it failed. Validate project leaves its result in Logs, Ctrl+S or Cmd+S saves the draft at once, and only one deploy runs at a time, whatever starts it. Opening a project or going back to the dashboard no longer loads the page again, so a deploy in progress goes on, and an edit that waits for the autosave is kept. A deploy without an answer ends as a failure after 10 minutes, with a message that says to check Workers in the console before deploying again, and a project with a large file (from about 130,000 bytes) can be deployed. A page reload still ends the record of a deploy in progress in the browser (EDG-131, EDG-132).

## [0.3.2-rc.38]

- **Check before updating if an app with a service worker (a PWA) has no host of its own.** On an address shared with the console, the service worker of an app now controls only the path of that app (`/<name>/`, `/<name>@<version>/` or its `base`): EdgeR removes `Service-Worker-Allowed` from the answers of the app, and answers 403 `SERVICE_WORKER_SCOPE` when a browser asks for a service worker script that is not inside that path, such as `/<name>` without the final slash. Without that header the scope is the directory of the script, so keep the script at the root of the app (`/<name>/sw.js`). To use a wider scope, give the app its own host with `hosts` in the manifest: there nothing changes. A service worker already registered with a wider scope stays in the browser until its data for the site is cleared or the app unregisters it.
- The Preview of the WebIDE has an isolated origin: there an app has no `localStorage`, cookies or calls to its own API, and Open preview, in its own tab, has them all. For the Preview to load module scripts and fonts, a `GET` or `HEAD` with exactly `Origin: null` for a static file that EdgeR itself serves for a user app (static SPA, or the static part of a fullstack app) is answered with `Access-Control-Allow-Origin: *`, never with credentials, and those files always carry `Vary: Origin`. The control plane, the console, the WebIDE and what the code of an app answers are unchanged.
- Three journeys of the WebIDE are also tested in the real browser: the first project, deploy and preview, and a failed deploy that keeps the last good preview.
- A complete response of the egress guard is no longer recorded as an error (`reason=worker_disconnected`) when it has no declared length and the app closes the connection before the end of the framing, as Deno does after the last byte of a gzip body, for example with the managed database. The guard now waits up to 1 s for the destination to end the response before it writes the `worker.egress` event; a response that was really cut is still an error (EDG-134).
- The console is tested in a real browser against the real `edger` binary, on every pull request: signing in and out, publishing an app, switching the default version, disabling and enabling a version, reading logs and metrics, and what each profile may see and do (`tests/browser/`). The metric cards of Observability now have an accessible name.
- Observability and Logs in the console show that they are loading until the first answer of the API, instead of `0` and `No events match the current filters.`; when that first answer is an error, they show the error.
- CI runs the ignored tests, which start the real `edger` binary with Deno, sqld and Go modules, on every pull request and before a release is published (EDG-126). `scripts/build-wasm-fixtures.sh` builds the Go modules and the fullstack package with a record of their sources, which the tests check instead of a fixed SHA-256, and `scripts/real-tests.sh` runs the groups and fails on an ignored test that is neither in a group nor excluded with a reason.

## [0.3.2-rc.37]

- **Two instances can share one volume while one replaces the other** (EDG-115). One of them, the leader, holds a kernel lock on `<first worker root>/.edger/leader.lock`; it alone changes the disk, runs `release` commands and runs the cron. The other one stands by, ready and serving, and takes over when the leader leaves or dies:
  - On standby, every admin route that changes something answers `503 EDGER_STANDBY` with `Retry-After`, over HTTP and MCP. Reads, console login and logout, `invoke` and `health-check` go on; the state export needs the leader.
  - On a shutdown signal the leader refuses new changes, waits for the ones in progress (`EDGER_HTTP_DRAIN_MS`), stops the cron, releases the lock and only then stops accepting connections. The 36 s ceiling of the default limits does not change. With `EDGER_HTTP_DRAIN_MS=0`, changes whose client left have 300 s; after that the lock stays with the process until it exits.
  - An instance that may not open an existing lock file stands by, with a `warn` every 60 s, instead of leading.
  - Before it accepts changes, the new leader reads apps, defaults, markers and routing policies again, recycles the processes of the versions that changed and runs the pending releases. A version also changed when a secret it declares was written or removed, or its managed database was bound, while the instance stood by. A `recycle` asked on the old leader is not repeated.
  - `/metrics` has `edger_leader` and `edger_leader_changed_timestamp_seconds`.
  - An instance alone works as before, also where the lock does not work (a `warn` tells). Earlier versions do not know the lock: **the update to this version must still stop the old instance first**.
  - The chart has `updateStrategy`: `Recreate` (default, the same render as before) or `RollingUpdate`, which starts the new pod on standby before it stops the old one, so the apps go on answering. Use it from the second update on, with both pods on the same node for a `ReadWriteOnce` volume; see "Update without downtime" in the chart README. `replicaCount` other than 1 and the HPA are still refused.
- Visits waiting in the queue of an app are no longer answered with `500 WORKER_ERROR: pool is shut down` when the version is recycled, replaced, disabled, deleted or retired: each one that no process received yet is resolved again and gets what a new visit would, within the same queue deadline (EDG-121). A close or an eviction right before a visit starts to wait no longer leaves it there until that deadline (EDG-120).

## [0.3.2-rc.36]

- A version of a user app with a symbolic link that ends outside its own directory no longer starts (EDG-106). An app cannot create such a link; it can only arrive with a restore, a manual copy on the volume or the `release` command of a root install:
  - The whole version directory is checked before each new Deno process and before a WASM module is loaded. The request answers 500 with `WORKER_SYMLINK_OUTSIDE`, the app, the version and the path of the link, never its destination. Files that EdgeR serves itself (SPA and fullstack assets) are checked one by one: the file behind such a link is refused, the others are served.
  - At boot, that version is left out with a `warn` and the other apps load. A rescan is refused, as with an invalid manifest.
  - Links that end inside the version directory go on working, and the version directory can itself be reached through a link. A directory that cannot be read is refused.
- **An API key restricted to some apps no longer brings a new host** (EDG-103). An app keeps the hosts it already owns, so a new version with the same `hosts:` installs as before. For a host the app does not own yet, the key needs `workers: ["*"]` or the new optional `hosts` list, with exact hosts, `*.example.com` (subdomains only) or `*`; an empty list allows no new host. Otherwise install (staged, force and MCP too) and files upload answer `403 HOST_NOT_ALLOWED` before anything is written, and a files delete answers that code for each path it keeps. Console users and OIDC follow their `workers`; root is not affected.
  - **To do after the update:** give a deploy key that brings new domains a `hosts` list. The list is set when the key is created, over the API, MCP or the console, and nobody grants more hosts than it may claim.
  - Existing keys keep working without a change. The `hosts` column is added to `api-keys.db` on boot; the previous version still opens the file, but applies no list.
- A visit that arrives while the only process of an app with `minProcesses` is starting (after an install, a promote, an enable or a refill) is served as soon as the process is ready. Without `warmup` it waited in the queue until `WORKER_QUEUE_TIMEOUT` (EDG-119).
- When memory is short, the rest of a load of a few seconds is much less often taken for a memory leak (EDG-112). After a stop, EdgeR took what the app used one second after it was back as its size, so a steady app that was still loading could be stopped again and again for the slow leak of another one. Now that size is corrected when the load ends, within 10 s, and an app that was stopped and not measured yet has nothing against it.

## [0.3.2-rc.35]

- Bundling a worker can no longer take EdgeR and the other apps down (EDG-108):
  - Only one bundle runs at a time in the whole process. The others wait for at most their worker `timeout` and then fail with `DENO_BUNDLE_BUSY`. A version that is already bundled does not wait.
  - Each bundle has a time limit, `EDGER_BUNDLE_TIMEOUT_MS` (chart `bundle.timeoutMs`, default `120000`), and a memory limit for the bundler processes together, `EDGER_BUNDLE_MEMORY_MB` (chart `bundle.memoryMb`, default `2048`, or half of the container memory limit when that is less; Linux only). At a limit, the bundler and its children are killed and the app fails with `DENO_BUNDLE_TIMEOUT` or `DENO_BUNDLE_MEMORY`. For 60 s that version answers the same error at once, without holding the others back; a later request, or one after a file of the app changes, tries again.
  - Waiting for another app's bundle (`DENO_BUNDLE_BUSY`) does not open the circuit breaker of the app that waited.
  - The shutdown stops the bundle in progress instead of waiting for it. SIGTERM or SIGINT during the boot now also stops it, waits up to 30 s for a `release` command in progress, starts nothing new and ends the process, with exit code 143 or 130. A `release` that does not end in that time is killed and runs again at the next boot. Before, the image ignored both signals during the boot.
  - A request cancelled during a bundle that then failed no longer leaves the version answering `DENO_BUNDLE_WAIT_TIMEOUT` until a restart.
  - A long bundler output in an error message is cut to its first and last 32 KiB.
  - To avoid bundling a large server in EdgeR, deploy it already bundled in a single file.

- An app that fills the memory falls alone, instead of taking EdgeR and the other apps down (EDG-111, Linux only):
  - Close to the memory limit of the container (above 90%, without the disk cache), EdgeR stops one app process at a time until there is room: a bundle in progress first, then the process closest to its own `memoryMb`. For an hour, the app that grew since the first stop is the one that falls, also with a slow leak; an app that only came back to its size is left alone. When stopping every app would not make room, none is stopped and the log has a `warn`. Without a container limit this is off.
  - The `memoryMb` of each process is checked every 50 ms (it was 500 ms) and from the start of the process, so a module that leaks while it loads is stopped too.
  - A request whose process was stopped for its memory answers 500 with the code `WORKER_MEMORY_LIMIT`, the usage and the limit. It was `WORKER_ERROR` with a transport error, and a `GET` was run a second time. A process stopped between two requests is replaced without an error.
  - New operational event `worker.memory_limit`, with the cause `worker` or `container`, and a `warn` in the log.
  - A stop for the memory of the container does not count in the circuit breaker of the app; one for its own `memoryMb` does.
  - App processes and the bundler start with a higher `oom_score_adj` than EdgeR.

## [0.3.2-rc.34]

- `EDGER_RESERVED_HOSTS` (chart `reservedHosts`, empty by default) lists hosts no app may declare in `hosts:`. **Reserve the console host.** Installing a package that declares one, or uploading such a manifest, is refused with `403 HOST_RESERVED` before anything is written, for the root key and staged installs too. A version already on disk is indexed without the reserved host, with a `warn`, and keeps its other hosts. An invalid entry stops the boot (EDG-103).

- A user app may no longer declare a `base:` at or below `/cpanel` or `/webide`, in any spelling. Install and files upload answer `400 CORE_NAME_RESERVED` before anything is written, and a version already on disk is indexed without that `base:`, with a `warn`, instead of failing the boot. A files upload by the root key now follows the manifest limits the other keys already had (1 MiB in total, UTF-8) (EDG-103).

- Only root changes the core apps `cpanel` and `webide` (EDG-107). Install (staged and draft too), files upload and delete, promote, enable, disable, delete, recycle, secrets, managed database and routing policy answer `403 CORE_REQUIRES_ROOT` to any other credential, over HTTP and MCP, before anything is written. **This includes a console user with the `admin` role and an API key with every permission**: use the root credential to publish a console version. Reading, invoking and the health check keep their permissions.

- A files upload to the version root no longer changes the `name` or the `version` of the app: it is refused with `400 MANIFEST_IDENTITY_CHANGED`, for the root key too, before anything is written. To publish another version, install a package. A files delete that would change them keeps those files and answers that code for each of them, and an install of a package without a `name` is refused with it when the target directory would give the app another name at the next start. An uploaded manifest that declares a host of another app is refused with `409 COLLISION`, as an install already was (EDG-107).

- One rule for every manifest at the root of a version (EDG-109): it keeps the identity of the app, declares no console path, no reserved host and no host of another app, and declares a `release` command only when root sends it. Install, files upload and files delete apply it. A delete answers the code of the rule for each path it keeps (`RELEASE_REQUIRES_ROOT`, `COLLISION`, `HOST_RESERVED`, `CORE_NAME_RESERVED` or `MANIFEST_IDENTITY_CHANGED`). **A package or a files upload that would leave both `manifest.yaml` and `manifest.yml` at the root is now refused** with `400 DEPLOY_INVALID_PACKAGE`: keep only one. A version already on disk with both still loads.

- While the `release` command of a version is pending, only root changes its files: any other files upload or delete answers `403 RELEASE_REQUIRES_ROOT` and changes nothing. It opens again when the command finishes (EDG-109).

- An app that fails while EdgeR starts no longer stops EdgeR (EDG-105). Before, one app whose `minProcesses` prewarm, `release` command or manifest failed ended the `edger` process and no app came up. Now each failure is a `warn` in the log and the other apps start:
  - prewarm: the version stays enabled and the next request spawns it again; the failure is also a `worker.prewarm` operational event with the code. The boot waits for each version at most its `timeout` (plus the `warmup` budget) per `minProcesses`, then goes on while the spawn finishes in the background.
  - time: releases and prewarms together take at most 240 s of the boot, below the 300 s of the chart `startupProbe`. A `release` is cut and killed at 120 s at boot (install and rescan keep 300 s), and one that finds no time left does not start and counts as failed. The prewarms left go on in the background, one version at a time.
  - `release`: the version stays out of service, in memory only, and the next boot runs the command again; a rescan does not bring it back. The unversioned route serves the highest enabled version left, or 404, and the log names it. A core app goes back to its highest version without a pending release.
  - loading: a worker directory with an invalid manifest, a reserved core name, an unreadable file or a `name@version` or host already taken is left out; for a host, the `warn` names both apps. The hosts of an app left out have no owner until it loads again, so another app can take them meanwhile. An unreadable worker root and an invalid routing policy still stop the boot.
  - `POST /api/admin/workers/rescan` with `dryRun: false` now attempts every release and prewarm. It still answers the first error, whose message now also names the other failed versions. An invalid manifest still refuses the whole rescan.

## [0.3.2-rc.33]

- `wasmtime` and `wasmtime-wasi` 49.0.5 -> 50.0.5, `serde_json` 1.0.157, `url` 2.5.9, `rustix` 1.1.6 and `zip` 9.0.5 for the RustSec advisories published between October and December 2026 (the 49 line got no fix for the December ones); `serde` 1.0.230 and `pin-project-lite` 0.2.19 replace yanked releases. `chrono` is unmaintained with no safe upgrade (RUSTSEC-2026-0543): the exception is recorded in `deny.toml` until it is replaced (EDG-99, EDG-100).

- When the default version of an app changes (promote, or an install that becomes the default), EdgeR now keeps enabled only the new default and the version that was the default right before; the other enabled versions are disabled durably and release their processes. **On by default**: a URL pinned to a disabled version (`/<name>@<version>/`) and a `base:` path that only a disabled version declares stop answering until that version is enabled again. Staged versions, internal drafts, versions bundled in the image, versions with weight in the routing policy and the cPanel are never disabled by this rule, no file is deleted, and it does not run at boot or on a rescan. The promote and install responses gain `retired` (and `retireError` when the step fails, without failing the operation), with a `worker.version_retired` operational event. `EDGER_AUTO_DISABLE_OLD_VERSIONS=off` (chart `autoDisableOldVersions: false`) turns it off. An app with `base: /` whose registered version is disabled now answers `/` with its public default version (EDG-98).

- Manifest `logPath: full | redacted` (alias `log_path`, default `full`): with `redacted`, the `dispatch` operational event and the dispatch log line of that worker version record `[redacted]` instead of the request path, for apps whose links carry a token; method, status, error code and message, duration, content-type and the app console are unchanged. Limits: with `EDGER_LOG` at `debug` for `edger_orchestrator` or `tower_http` the path still appears (operator choice), the access log of the proxy in front of EdgeR is a separate place, and the cron log lines keep the job path declared in `cron[]` (EDG-96).

- Production `sqld` manifest: `LIBSQL_DISABLE_METRICS=true` and a 2 GiB memory limit. Without a reader of its `/metrics`, sqld v0.24.32 keeps every statement sample in memory (EDG-97).

## [0.3.2-rc.32]

- Disabling a worker version (EDG-94, #183): HTTP and MCP toggles persist
  the state first, then release its processes through the same bounded
  drain as explicit recycle; the response adds the `recycled` count. A
  persistence failure closes no processes. A cPanel enable also releases
  every version it mutually disables.
- Process floors (EDG-94, #183): live enabled checks prevent disabled
  versions from being kept by `minProcesses`, refilled or recreated by
  stale prewarm. Enable retains the existing background floor prewarm.
- `rusqlite` 0.41.1 and `libsqlite3-sys` 0.39.1 bundle SQLite 3.54.1,
  fixing the WAL page disclosure in RUSTSEC-2026-0459 without an advisory
  ignore (#184).
- Production manifests (#182): synchronize the checked-in rc.31 managed
  database configuration, external ledger PVC, `sqld` Services and ingress
  policy.

## [0.3.2-rc.31]

- Go/WASM HTTP runtime (EDG-52, #179): the bounded `edger_http_v1.fetch`
  import routes WASM guests through the egress guard with per-execution
  grants, and a stdlib-only Go WASIp1 example (`go-wasm-http`).
- WASM fullstack (EDG-53, #179): `kind: fullstack` with `adapter: wasm`
  serves a SPA and a WASM API (`apiPrefix`) from one package.
- Managed SQLD database (EDG-54, #179): the EdgeR manages one namespace
  per app on an external `sqld` (seven all-or-none `EDGER_SQLD_*`
  variables, per-app quota, sealed signing key and token renewal).
- Host-held SSE (EDG-55, #179): manifest `sse:` with short guest
  executions, an in-process broker and host connection limits; the
  bridge fallback refuses workers declaring `sse:` (EDG-91, #180).
- Bounded HTTP drain on shutdown (#179): `EDGER_HTTP_DRAIN_MS`
  (default 10 s); the cron supervisor's post-abort wait is bounded
  (EDG-90, #180), so the default shutdown ceiling is 33 s.
- Managed database backups (EDG-87, #180): cap `max(256 MiB, 4 x app
  quota)`, 1 MiB aggregation and HTTP/1.0 with a terminal `COMMIT` check;
  507 `SQLD_BACKUP_TOO_LARGE` and 504 `SQLD_BACKUP_TIMEOUT`. A 1 GiB app
  backs up in about 2.5 minutes and restores.
- Chart (EDG-88, #180): `managedDatabase` (existing Secrets, dedicated
  PVC, same-UID init fixing directory and file modes), `sse.*`,
  `httpDrainMs` and `terminationGracePeriodSeconds: 45`; the production
  `sqld` admin is reachable only from the `edger` pod.
- WASM compilation cache (EDG-89, #180): one process-wide `Engine` and an
  eight-module SHA-256 LRU, so `ttl: 0` workers compile once per module.
- Planning and UI gates (EDG-86, #180): fail closed without `rg`, run in
  Git Bash, and `refinement-lint` reports 0 RED and 0 WARN.

## [0.3.2-rc.30]

- The cPanel login screen waits for the login-options answer before
  rendering the password form, so the form no longer flashes and swaps
  to the token form when the server answers `passwordEnabled` false (an
  unknown answer keeps the password form); the username field takes
  focus once, only when nothing else on the card is focused and the
  token form is closed (#171).
- The production `sqld-ingress` policy admits the Cinzel collaborative
  hub (DJA-515): pods labeled `app.kubernetes.io/name=cinzel-collab` in
  namespace `cinzel` on port 8080, the same sqld database; the existing
  sources are unchanged (#172).
- Console admin role and temporary passwords (EDG-45, EDG-46, EDG-47,
  #173): a non-root console user with role `admin` manages the operators
  it covers (create, edit, disable, delete, reset password and revoke
  sessions); root and other admins are listed without actions, and only
  root assigns or removes `admin`. Created and reset users get a
  temporary password (`mustChangePassword`): until they choose a new,
  different one, every admin route answers 403 `PASSWORD_CHANGE_REQUIRED`
  except the session read, logout and the password change. See the
  `[Unreleased]` entry for the coverage and session rules.
- The cPanel takes the admin role end to end (EDG-48, EDG-49, #176): a
  temporary password opens a non-dismissable change screen before the
  Shell for password login, a pasted token and a restored session; a
  console admin sees the Users and Sessions panels within its coverage,
  Settings stays root-only, rows it cannot manage show no actions, and
  its grant pickers are limited to what it holds. See the `[Unreleased]`
  entries for the per-credential cache isolation and the fixes to file
  deletion, stale password changes and old-credential reads.
- `wasmtime` and `wasmtime-wasi` 49.0.5 (RUSTSEC-2026-0422,
  RUSTSEC-2026-0423 and RUSTSEC-2026-0424); the `cranelift`, `pulley` and
  `wiggle` crates move with them, and the workspace floor rises to
  49.0.5 (#174).
- The egress guard strips every `x-edger-egress-*` header of the
  upstream answer (the final answer after redirects included) before it
  reaches the worker, so a destination cannot fake the guard's refusal
  marker (the guard's own refusals keep the header), and resolves names
  as absolute: the name goes to the resolver with a trailing dot, so
  `svc.ns` and `kubernetes` no longer expand through the pod's search
  domains and the 403/502 difference no longer reveals which cluster
  Services exist; SNI, `Host` and the events keep the name without the
  dot (EDG-51, EDG-57, #175).

## [0.3.2-rc.29]

- The chart adds a `startupProbe` on `/livez` (`probes.startup.*`, default
  60 checks every 5 s), so a boot that rebuilds every bundle is no longer
  killed by the liveness probe, and the image pins Deno
  (`denoland/deno:debian-2.9.8`) (EDG-42, #162).

## [0.3.2-rc.28]

- `ctutils` 0.4.5 (RUSTSEC-2026-0385: non-constant-time mask generation and
  `u128` comparisons), reached through `chacha20poly1305`, the app secrets
  vault cipher.
- `tokio` 1.54.1 (RUSTSEC-2026-0386: `AsyncFd::new` and related constructors
  violate I/O safety).
  Both are lockfile-only bumps (#160).

## [0.3.2-rc.27]

- `rustls-webpki` 0.103.16 (RUSTSEC-2026-0382) and `webpki-roots` 1.0.10
  (RUSTSEC-2026-0381) for the outbound TLS clients (`reqwest`/`hyper-rustls`
  in `edger-orchestrator` and `edger-mcp`, and the egress guard's `rustls`
  client).
  Lockfile-only patch bumps.

## [0.3.2-rc.26]

- The files upload (`POST /api/admin/workers/{name}/files`) is all or
  nothing (EDG-39): the zip is validated in a `.edger-upload-*` staging dir
  next to the version and each file is published by one atomic rename, with
  the overwritten files kept in a backup dir; any refusal or failure undoes
  what was applied, with the same error codes and messages as before. The
  scanner no longer indexes `.edger-upload-*` or the install's
  `.edger-install-*` staging dirs.
- The files upload never follows a symbolic link below the version
  directory (EDG-40): every write is relative to directory descriptors
  opened with `O_NOFOLLOW`; a link in `?path=` answers `403 FORBIDDEN` and a
  zip entry that meets a link answers `400 DEPLOY_PATH_DENIED`.
- `wasmtime`/`wasmtime-wasi` 49.0.4 (RUSTSEC-2026-0378, RUSTSEC-2026-0379),
  with the matching `cranelift` 0.136.4 patch releases.
- `opentelemetry` family 0.33.1 and `tracing-opentelemetry` 0.34.0 behind the
  optional `otel` feature (export still off unless `EDGER_OTEL_ENABLED` and an
  OTLP endpoint are set).

## [0.3.2-rc.25]

- Package extraction (worker install and files upload) checks every entry
  path itself after zip's `enclosed_name()`: only plain components, no
  backslash or NUL, never empty, and the target must stay inside the
  destination, refused as `DEPLOY_PATH_DENIED` (EDG-37). A directory entry
  that points at the package root (`./`) is still ignored. A zip entry that
  cannot be read (bad CRC, more bytes than declared, invalid deflate) now
  answers `400 DEPLOY_INVALID_PACKAGE` instead of `500 DEPLOY_IO`.

## [0.3.2-rc.24]

- Egress guard for user-chosen hosts (EDG-38): a worker version with
  `egress.enabled` reaches HTTPS hosts picked by its users only through the
  EdgeR, which resolves the name, refuses internal, metadata, cluster and
  node addresses, dials the checked IP, revalidates redirects and enforces
  timeouts, response size and concurrency per worker version. See the
  `[Unreleased]` entry for the contract and the operator variables.
- App secrets vault (EDG-38): secrets encrypted at rest
  (ChaCha20-Poly1305), written through `PUT /api/admin/workers/{name}/secrets/{secret}`
  (`secrets:write`; the value is never returned) and injected only into the
  env of the worker's process. Needs the master key Secret and the chart's
  `appSecrets` block; without the key the instance boots with the vault
  unavailable.
- Duration values no longer overflow, and the manifest validation caps
  `cron[]` at 32 entries with an `@every` of at least 1 s (EDG-36). Before
  upgrading, check that no version the scanner admits crosses those limits.
- Production manifests: the `pinar-stg` database objects are gone, and the
  production values enable the app secrets vault.
- Dependencies: serde_json 1.0.154, http 1.5.0, serde 1.0.229, base64 0.23.1
  and oven/bun 1.4.3.

## [0.3.2-rc.23]

- `zip` 8.6.0 -> 9.0.4 (RUSTSEC-2026-0367 to 0369). The new version
  refuses more malformed packages: an entry that holds more bytes than
  its declared size (a manifest entry past the manifest cap is now
  `400 DEPLOY_INVALID_PACKAGE` instead of `413 PAYLOAD_TOO_LARGE`) and an
  entry name with a separator inside a Windows verbatim path component
  (`DEPLOY_PATH_DENIED`).
- Security: package extraction (worker install and files upload) no
  longer writes outside its staging directory for an entry name with a
  Windows verbatim prefix, which 0.3.2-rc.22 and earlier accepted (see
  Security under `[Unreleased]`).

## [0.3.2-rc.22]

- `GET /api/admin/cron/jobs` (permission `observability:read`, filtered by
  the key's worker scope) lists the tracked cron jobs with the version the
  unversioned route resolves now, `state` (`active` or `draining`) and
  `nextRunAt`, the deadline the job task really sleeps until; `/metrics`
  gains `edger_cron_jobs{state="active"|"draining"}`, and every job-set
  change logs one `info` line (`cron job started`, `stopped`, `drained`).
  Cron log lines escape manifest text, and the manifest validation refuses
  control characters in `cron[]` `path`, `schedule` and `method` (EDG-34).
- An API key that expires while cached is rejected on the next request,
  instead of authenticating for up to 60 s after its `expires_at` (EDG-35).

## [0.3.2-rc.21]

- When a request reaches a worker through its own host, the fetch, routes
  and fullstack workers receive `request.url` with the real origin
  (`<scheme>://<routed host><path and query>`, the scheme from the first
  `X-Forwarded-Proto` value, `https` or `http`) instead of
  `http://edger.local`, so an app that compares `Origin` with the origin of
  `request.url` accepts the browser POST; static SPA and WASM workers and
  every other route keep the worker-relative URI (EDG-33).
- On a public owner-less origin, a worker hidden from those routes no longer
  leaks through resolution errors: a missing or malformed `@version` pin and
  an unavailable weighted selection answer like an unknown worker, a hidden
  homepage answers like no homepage, and a plugin base that does not admit
  the request is resolved again without that base, so the answer is exactly
  what the router answers without it (EDG-31).
- Tests that spawn real Deno processes keep their own per-worker Deno cache
  instead of growing the shared temporary directory (EDG-32).

## [0.3.2-rc.20]

- Console hash slots stay held until the Argon2 calculation ends, so a
  client that disconnects mid-login no longer frees the slot while the
  calculation keeps running and abandoned logins can no longer exceed the
  configured limit; the login serialization test checks the observed peak
  instead of a millisecond margin (EDG-28).
- With tenant routing on, a worker hidden from owner-less public routes
  answers like an unknown worker instead of with the tenant gate error, and
  the identify service is not called for it (EDG-29).
- When `deno bundle` cannot reach the npm registry, the minimal fallback
  bundle is never published to the per-version bundle cache, and a fallback
  that still has a local `file:` code dependency fails with
  `DENO_BUNDLE_FAILED` (validated with `deno info`) instead of a module that
  breaks at runtime (EDG-30).
- Production platform (EDG-25): shared `sqld` limit 1 Gi, backup jobs with
  1 CPU and an 1800 s deadline, a single-line control-plane route rule, the
  Pinar backup sentinel, and the rehearsal and cutover results in the
  runbook.

## [0.3.2-rc.19]

- Only root may declare a worker `release` command: a non-root install or
  files upload that sets it is refused with `403 RELEASE_REQUIRES_ROOT`;
  `.edger-release` is reserved and purged from packages, reserved names
  compare by Unicode case folding and the release runs with a clean
  environment (EDG-24).
- Cron jobs follow the default version and track the index: the
  scheduler reconciles every 5 s and dispatches through the unversioned
  route, so install, promote, enable, disable and delete take effect
  without a restart; removal never aborts an in-flight dispatch and
  shutdown reports tasks that do not yield (EDG-26).
- Workers with their own hosts are not served by owner-less public
  routes (name route, `@version` pin, homepage fallback, plugin base)
  unless the manifest sets `nameRoute: true` (EDG-27).
- Production platform manifests for the `edger` namespace and the shared
  `sqld` under `deploy/production/` (EDG-25, nothing applied).
- `rustls` 0.23.46 and `wasmtime` 49.0.3 for RustSec advisories.

## [0.3.2-rc.18]

- Root-only console sessions and settings: `GET /api/admin/sessions` lists
  opaque session metadata (never a token or hash), `DELETE
  /api/admin/sessions/{id}` revokes another user's session immediately (your
  own session is a 403; logout ends it) and `GET /api/admin/settings` returns
  a read-only allowlist of the runtime version, routing flags and console
  policies. All three answer `Cache-Control: no-store` (EDG-23).
- cPanel: Sessions and Settings pages under a root-only System group, the
  navigation grouped into Management, Operations and System, and the Users /
  API Keys toolbar and column layout pins (EDG-23).

## [0.3.2-rc.17]

- Each opt-in warmup now emits a `worker.warmup` operational event (outcome
  `ok`, `status` or `failed`, with the HTTP status, process id and duration),
  `info` on success and `warn` otherwise, so production can confirm that a
  warmup happened (EDG-19).
- Worker manifests are parsed with `serde-saphyr` (safe Rust) instead of
  `serde_yaml`, so the unmaintained `unsafe-libyaml` (`RUSTSEC-2024-0449`)
  leaves the dependency graph. Real manifests parse to the same values; the
  corner-form differences are listed under Unreleased / Changed (EDG-22).
- `deno bundle` is retried once after a transient esbuild fetch failure
  before the minimal fallback, and the legacy bridge isolate runs the CLI
  runner off the async runtime thread (EDG-14).
- The clippy gate now covers test targets, and the yanked `spin` 0.9.8 is
  updated to 0.9.9.

## [0.3.2-rc.16]

- Enabling or disabling a worker version through the Admin API or MCP now
  survives restarts: the toggle is a `.edger-enabled` marker inside the
  version dir, applied at load before the `minProcesses` prewarm and winning
  over `manifest.yaml`. Before, every restart re-enabled the versions an
  operator had disabled, with their floor processes. Package installs and
  the files API cannot set or delete the marker; the state export keeps it.

## [0.3.2-rc.15]

- A worker version is bundled once and reused by every later process of
  that version (`<worker_dir>/.edger-bundle-cache/<key>/`), and the bundler
  no longer blocks an async runtime thread. Before, every new process ran
  `deno info` and `deno bundle` again (0.6-0.9 s locally and about 3.7 s in
  production for a 6 MB worker) on every prewarm, floor refill, on-demand
  spawn and recycle. An edited file invalidates the cache, the cache never
  follows a symlink, and a non-writable worker dir keeps the per-process
  bundle. `/metrics` exposes `edger_worker_bundle_total{outcome}`.

## [0.3.2-rc.14]

- A streamed body that stalls past the per-frame timeout (the worker
  `timeout`) is cancelled and drained like the total-duration cut, and the
  process is reused after a clean end. Before, every stall recycled the
  process, and an SSE stream without keepalive paid a cold start on each
  reconnect. The cut counts in `edger_stream_frame_timeout_total{outcome}`
  and emits the operational event `stream.frame_timeout` (with `timeoutMs`).
- Wasmtime and wasmtime-wasi 49.0.2 and wat 1.261.0; the WASI preview1
  sandbox, the epoch watchdog and the memory limits are unchanged.
- Rust 1.99 toolchain; `hyper` 1.12.0, `uuid` 1.27.0, `serde_json` 1.0.151.

## [0.3.2-rc.13]

- Opt-in `warmup: { path, timeout }` in the worker manifest: right after a
  `minProcesses` prewarm or floor-replenishment spawn, the pool sends one
  synthetic `GET` to the fresh process, so the first user request no longer
  pays the first-execution cost (tanstack-demo: 24-27 ms down to 9-10 ms).
  It never counts toward `maxRequests`, request metrics, the TTL or the
  circuit breaker.
- Streamed responses have a total duration limit: `streamTimeout` in the
  manifest or `EDGER_STREAM_MAX_DURATION_MS` (default 5 min; `0` disables).
  On expiry the process is cancelled and drained like an abandoned stream
  and reused after a clean end. Before, an SSE response with a heartbeat
  could hold a process forever.
- `/metrics/stats` shows each process's own `id` and its `activeRequest`.
- `POST /api/admin/workers/{name}/recycle?version=<v>` recycles the
  processes of one version without deleting it.

## [0.3.2-rc.12]

- Install (active version), promote and enable prewarm `minProcesses` in the
  background; their responses report `prewarm: "scheduled"` or
  `"not_configured"`. Before, a new version paid a cold start on its first
  request.
- A removal that empties a group with a `minProcesses` floor (a
  `maxRequests` retirement, a stream recycle, a crash) no longer drops the
  group: it stays admitted and the floor is refilled in the background.
  Before, with `minProcesses: 1` the floor was never refilled.

## [0.3.2-rc.11]

- An abandoned streamed response (client disconnect, `HEAD`, fetch abort) is
  cancelled inside the worker: the harness aborts `request.signal`, cancels the
  body and ends the response, so infinite SSE streams no longer recycle the Deno
  process. The new `cancelled` outcome shows in the lifecycle detail, the
  operational event and `edger_stream_abandoned_total`.
- Deploy precompresses immutable assets of static SPA and fullstack workers
  (`.br` at quality 11, `.gz` at level 9) and serves the variant matching
  `Accept-Encoding` with `Vary` and the same weak ETag; versions installed
  before keep live compression.
- Compression is configurable with `EDGER_COMPRESSION`,
  `EDGER_COMPRESSION_MIN_BYTES` and `EDGER_COMPRESSION_LEVEL` (chart
  `compression.*`). Only app responses answer 406 for an unsatisfiable
  `Accept-Encoding`; `HEAD` is never compressed; every 304 omits
  `Content-Length`. New `edger_http_compression_bytes_in/out_total{encoding}`.
- `minProcesses` is a maintained floor: the idle TTL keeps those instances
  and a removal below the floor starts one background replacement
  (`ttl: 0` stays ephemeral).
- `/metrics` adds `edger_worker_requests_total{...,outcome}` per worker for the
  life of the process (also `requestsTotal` in `/metrics/stats`) and the
  stream detach/abandon counters.
- `EDGER_STREAM_IDLE_MS` was removed from the docs; it was never read.

## [0.3.2-rc.10]

- The per-request dispatch log (method, path without query string, response
  content type) is on by default, and operational events print the same
  fields as `http_method`, `http_path` and `content_type`. Setting `EDGER_LOG`
  or `RUST_LOG` still replaces the default filter.

## [0.3.2-rc.9]

- When a client drops a streamed response before it ends (disconnect,
  aborted fetch, `HEAD` over a streamed page), EdgeR keeps reading and
  discarding the rest of that response and reuses the Deno process instead
  of killing it, so the next request no longer pays a cold start.
  `EDGER_STREAM_ABANDON_DRAIN_MAX_BYTES` (default 8 MiB) and
  `EDGER_STREAM_ABANDON_DRAIN_MAX_MS` (default 2000 ms; `0` in either
  disables) bound that drain. Server-sent events and other streams without
  an end are still recycled when abandoned.
- Worker dispatch logs and operational events include the request method,
  the path without query string and the response content type, and stream
  terminations record their real cause (`stream_abandoned_drained`,
  `stream_abandoned_recycled` with `bytes_limit`, `time_limit`,
  `stream_error`, `relay_timeout` or `socket_poisoned`). `drain_timeout` now
  means only a shutdown acknowledgement that did not arrive in time.

## [0.3.2-rc.8]

- A streamed response from a persistent Deno worker releases its worker slot
  as soon as the worker finishes producing it, instead of waiting for the
  client to download the whole body; the remaining bytes are delivered from
  memory. A slow client no longer makes other requests to the same worker
  time out in the queue.
- `EDGER_STREAM_DETACH_MAX_BYTES` (default 8 MiB, `0` disables) bounds that
  memory per response and `EDGER_STREAM_DETACH_TOTAL_BYTES` (default 64 MiB)
  across all responses; a response that does not fit keeps the previous
  behavior. Server-sent events and other streams without an end keep their
  slot as before.

## [0.3.2-rc.7]

- App responses are compressed with brotli or gzip when the client accepts
  it, including streamed server-rendered HTML, which is flushed chunk by
  chunk. Server-sent events, the control plane, already-compressed media,
  attachments, responses marked `Cache-Control: no-transform` and known-size
  bodies under 1 KiB are left as they are.
- A strong `ETag` set by a worker becomes weak when its response is
  compressed.
- Static SPA and fullstack files carry a weak `ETag`, and a matching
  `If-None-Match` revalidation answers 304 Not Modified without a body.
- A request whose `Accept-Encoding` accepts no supported coding receives 406
  Not Acceptable.
- wasmtime moves to 36.0.17 for RUSTSEC-2026-0321, RUSTSEC-2026-0322 and
  RUSTSEC-2026-0323.

## [0.3.2-rc.6]

- The cPanel overview now follows the selected language and shortens long
  worker identifiers in the table while preserving the full value on hover.
- The routing policy editor reflects the runtime feature flags and stays
  disabled in lab-dev while tenant and weighted routing are off.
- API key permissions can be edited without replacing the secret; the server
  checks the editor's grants and refreshes authorization after an update.
- Permission badges in the API key table are limited to two lines with a
  count and accessible list of hidden permissions.
- The API key list uses the shared DataGrid with a bounded permissions column;
  its creation action shares the page action row, and the page follows the
  selected language.
- Token sign-in shows progress only on its own button.

## [0.3.2-rc.5]

- Tenant routing adds opt-in per-app tenant allowlists resolved through
  Tenancit and weighted version rollout for requests without an explicit
  version. Both controls remain independently disabled by default.
- The cPanel console adds password and token sign-in plus administration of
  console users and their access; chart configuration can reference an
  existing Secret for the root password.

## [0.3.1] - 2026-09-25

Validated on labdev as `0.3.1-rc.7`. The `0.3.1-rc.4` upgrade from 0.3.0 ran
through the Rancher UI, `0.3.1-rc.6` and `0.3.1-rc.7` came in through
`helm upgrade`, and the `0.3.1-rc.7` form was checked in the Rancher UI.
Release candidates: `v0.3.1-rc.1` was tagged but never published (two
advisories disclosed after 0.3.0 failed the `cargo deny` gate that guards the
release job); `v0.3.1-rc.2` published its image, but the chart push failed on
Helm's "Tag" step against ghcr (helm/helm#31223); `v0.3.1-rc.3` was the first
complete publish; `v0.3.1-rc.4` added the Rancher form changes;
`v0.3.1-rc.5` added the cPanel actions and file permissions;
`v0.3.1-rc.6` made `Ingress Class` a select and `Ingress Annotations` a
`questionMap`, which Rancher 2.13 does not render (the dashboard lowercases
the type before looking up the component, so the field fell back to plain
text); `v0.3.1-rc.7` moved the annotations to `map[string]`.

### Added

- Agent skill `skills/edger-deploy` (install with
  `bunx skills add djalmajr/edger --skill edger-deploy`): `manifest.yaml`, zip
  layout, static-SPA contract, deploy channels (cPanel, REST, MCP HTTP, MCP
  stdio), versions, staged promotes and deletion.
- The chart README documents installing and upgrading through the Rancher UI
  (OCI repository, form fields, labdev values) and through Helm on the
  terminal.
- API-key permissions `workers:toggle`, `files:read`, `files:write` and
  `files:delete` join the catalog (11 entries; the order is a contract — the
  key migration and the cPanel mirror it).
- `POST /api/admin/workers/{name}/files/delete`: batch deletion of files and
  directories inside a deployed user version — body
  `{"paths": ["a.txt", "dir/sub"]}` (1 to 1000 paths), per-item failures in
  the `200` body (`{"deleted", "errors", "revision", "entries"}`, where
  `entries` is the version's root listing after the operation). The route
  never follows a symlink (a link is removed as the link), refuses the
  version root and the reserved `.edger-revision` file per item, and
  advances the revision and recycles the worker only when at least one item
  was removed. `files:delete` is never granted automatically.
- cPanel: "Set as default" (promote, applied immediately) and "Delete
  version" actions on the workers view — the delete behind a confirmation
  dialog that warns when the version is the default or the only one; file
  deletion in the Files tab — one at a time and in batch via row checkboxes,
  with a confirmation dialog and per-item errors shown inline; and every
  action is rendered only when the logged-in key holds the matching
  permission.

### Changed (chart)

- The Rancher form (`questions.yaml`) now covers an Ingress like labdev's:
  `Ingress Path Type`, `Ingress Class` (a select over the cluster's
  `IngressClass` resources, where empty keeps the cluster default),
  `Ingress Annotations` (a key/value editor), a host that accepts wildcards,
  and `Root Key Secret` / `Root Key Secret Field` to use an existing Secret
  instead of typing the key.
- `ingress.annotations` and `extraEnv` accept YAML text as well as a map/list
  (Rancher sends multiline fields as strings); invalid YAML fails the render
  with an explicit message. Previously the form's default `extraEnv` (`"[]"`)
  was written verbatim into the container `env`.

### Fixed (release)

- The publish job pins Helm to v3.18.6 (later versions fail to tag OCI charts
  on ghcr) and retries `helm push` up to three times to absorb ghcr
  propagation delays.

### Security

- `rustls` 0.23.41 → 0.23.45 (RUSTSEC-2026-0285: TLS 1.3 handshake messages
  accepted across encryption-level boundaries), pulling `aws-lc-rs` 1.18.1,
  `aws-lc-sys` 0.45.0 and `rustls-webpki` 0.103.15.
- `wasmtime`/`wasmtime-wasi` 36.0.13 → 36.0.15 (RUSTSEC-2026-0269: filesystem
  sandbox escape through paths or symlinks with trailing slashes), with the
  matching `cranelift`/`cap-std` patch releases.

### Fixed

- A worker addressed with its version (`/name@1.2.3/...`, `/@scope/name@1.2.3/...`)
  got `/` as its public base: the `<base href>` injected into a static SPA and
  the `x-base` header lost the address segment, so every relative asset
  resolved outside the worker and the page loaded blank. The base now keeps
  the version segment (`<base href="/name@1.2.3/" />`), also behind
  `X-Forwarded-Prefix` (`/apps/name@1.2.3/`).
- cPanel behind a proxy prefix (`/apps/cpanel/`): menu navigation dropped
  the prefix from the URL and a refresh under the prefix fell back to the
  overview. Routes now derive from the runtime-injected `<base href>` (also
  for versioned addresses like `/cpanel@x.y.z/`), so navigation and refresh
  keep the prefix.
- The cPanel deploy dialog's drop zone used to open or download the dropped
  file; it now stages the dropped `.zip` (any other file is rejected) and the
  dialog cancels the browser's default drop.
- A fullstack `tanstack` or `sveltekit` worker with base path `/` (fixed, or
  resolved by `auto`) got `//` instead of `/` on its root, so the router saw
  a doubled-slash pathname; the root now keeps a single `/`.

### Changed

- The release workflow now also publishes the Helm chart as an OCI artifact at
  `oci://ghcr.io/djalmajr/charts/edger`, with the digest of the image built
  for the same tag recorded in `image.digest`. Installing a chart version
  therefore runs exactly that release's image without passing a digest by
  hand. The job fails before publishing anything when `Chart.yaml`
  `version`/`appVersion` differ from the tag.
- `values-labdev.yaml` no longer declares an empty `image.digest` (it would
  override the digest carried by the published chart), and its install
  command, like the chart README, now points at the ghcr chart.
- Behavior change for existing API users — the permission each route
  requires moved to the new granular set: listing and downloading worker
  files now requires `files:read` (was `workers:read`); uploading files now
  requires `files:write` (was `workers:install`) and no longer requires an
  `internal` version — any user-origin version accepts uploads (core stays
  read-only; `DEPLOY_PUBLIC_VERSION_IMMUTABLE` no longer applies to this
  route); enabling/disabling a version now requires `workers:toggle` (was
  `workers:promote`; `promote` itself still requires `workers:promote`).
- One-time migration of existing API keys on store open
  (`PRAGMA user_version`): a key holding `workers:read` gains `files:read`,
  `workers:install` gains `files:write` and `workers:promote` gains
  `workers:toggle`, so the routes above keep working with pre-existing keys;
  `files:delete` is never added. Idempotent: reopening the store changes
  nothing.

## [0.3.0] - 2026-08-27

### Added

- `/api/mcp`: the control-plane MCP over HTTP — POST-only stateless JSON-RPC
  (native batch; tool failures come back as `isError` results, carrying
  `_meta.status` whenever the failure has an HTTP status behind it).
  Tools self-dispatch through the Admin API router with the caller's own
  credential, so permissions, CSRF, worker scope and deploy contracts are
  identical to REST. Remote subset only: no local filesystem/authoring tools,
  and install takes `zipBase64` (96 MiB body limit).
- Persistent API keys with permissions: SQLite store (`EDGER_API_KEYS_DB`,
  default `<workerDirs>/.edger/api-keys.db` on the existing PVC), `egk_`
  prefixed secrets hashed with the historical `edger-auth-v1` salt, per-key
  permission catalog (`workers:read|install|delete|promote|invoke`,
  `observability:read`, `keys:manage`), tenant `namespaces` and a new
  per-worker resource scope (`workers`: exact name or suffix glob). Auth
  order: root key, then `egk_` store, then OIDC.
- Key management everywhere: REST (`GET/POST /api/admin/keys`,
  `POST /api/admin/keys/{id}/revoke`, `DELETE /api/admin/keys/{id}` — 201
  returns the raw key ONCE; revoke is terminal; delete requires prior revoke),
  MCP tools (`edger.list_api_keys`/`create_api_key`/`revoke_api_key` on both
  transports) and a cPanel screen (scope checkboxes, one-time secret panel,
  revoke/delete) gated by `keys:manage`. Anti-escalation everywhere: a
  non-root creator only grants a subset of its own permissions/scopes, with
  no glob subsumption.

- Docs caught up with the code, including debt that predates this release:
  `04-seguranca-e-isolamento` still described an `AuthGate` and `publicRoutes`
  that no longer exist (the data plane has been open since Epic 17) and
  credited API keys to the deleted `edger-ext-auth` crate; `06-operacao-e-testes`
  documented `EDGER_AUTH_DB`, so its backup runbook copied a file the runtime
  never writes. Both now describe the real auth order, the permission catalog,
  both scopes and the anti-escalation rule; `03-contratos-http-e-workers` gained
  the REST and `/api/mcp` contracts; ADR 0006 records why the MCP vocabulary
  moved into `edger-core` and why HTTP tools self-dispatch through the Admin
  router. `planning/edger/scripts/api-keys-mcp-e2e.py` is a re-runnable
  end-to-end gate against a live instance (22 checks).

### Fixed

- Observability no longer hands a scoped key the whole store. Moving `events`,
  `series` and the SSE stream off root-only (above) made
  `observability:read` enough to read every worker's events — worker name,
  namespace and message included — because the only `worker=`/`namespace=`
  filters were the ones the caller chose. The query now also carries the
  principal, and the single `event_matches` predicate the three routes share
  drops anything outside the key's scope. Events that name no worker and no
  namespace belong to the runtime, not to a tenant, and stay visible.
- Per-worker scope no longer leaks through the error feed.
  `GET /api/admin/workers/{name}/errors` read straight from the raw name, so a
  key scoped to one worker got `200` with another worker's recent messages and
  stack traces — the single route by name that skipped the choke point every
  sibling goes through. It now resolves the worker first and answers `404` for
  anything outside the scope, like the rest.
- The aggregate error summary is scoped too. `GET /api/admin/workers/error-summary`
  takes no worker name, so it never met the choke point and returned the whole
  map: every worker that has failed, plus each one's latest message. A non-root
  principal now sees only its own slice.

  All three leaks were found by auditing the new documentation against the
  code, reproduced against a live instance, and pinned by regression tests that
  fail without the fix. They share one shape — a route that reads by name, or
  returns an aggregate, without going through the scope filter — which is now
  spelled out in `docs/developers/04-seguranca-e-isolamento.adoc`.

### Changed

- Observability endpoints (`events`, `series`, `events/stream`) moved from
  root-only to the `observability:read` permission; worker enable/disable
  moved from root-only to `workers:promote` (same which-versions-serve-traffic
  family). Root keeps everything — the change is purely additive for keys.
- BREAKING (stdio MCP): tool failures now come back as `isError` results
  instead of JSON-RPC `-32603` errors, unifying the failure contract with
  `/api/mcp`. JSON-RPC errors remain for parse/unknown-method/unknown-tool.

## [0.2.4] - 2026-08-26

### Fixed

- Digit-less Vite asset hashes (e.g. `index-DgsWFCcn.js`) are now recognized
  as fingerprints and pinned immutable — case mixing beyond a leading capital
  marks a hash; plain words never qualify.

## [0.2.3] - 2026-08-26

### Fixed

- The root redirect (`/` → cPanel) uses a RELATIVE Location: behind a
  stripping proxy the browser now resolves it inside the public prefix
  instead of escaping to whatever owns `/cpanel/` on the shared host.

### Changed

- StaticSpa responses carry a cache policy: HTML is `no-cache` (a stale SPA
  shell kept old code running across deploys), Vite-shaped fingerprinted
  assets (`assets/name-<hash>`) are immutable for a year, and everything
  else revalidates after five minutes. The cPanel and WebIDE builds now emit
  fingerprinted filenames under `assets/` to match.

## [0.2.2] - 2026-08-26

### Fixed

- The cPanel and WebIDE are proxy-prefix-aware: router basepath, admin/metrics
  calls and worker links now derive from the runtime-injected `<base href>`
  instead of hardcoded absolute paths — behind a stripping proxy the SPA no
  longer escapes its prefix (logins hit whatever owned `/api` out there and
  navigation rewrote URLs out of the mount).

## [0.2.1] - 2026-08-25

### Added

- The dispatch honors `X-Forwarded-Prefix` (charset-checked — the value lands
  inside served HTML) when composing `base_href` and `x-base`, so workers
  behind a stripping proxy (e.g. a Kong route with `strip_path`) emit a
  `<base href>` aligned with the public URL.

### Fixed

- Cross-builds from arm64 hosts: the frontend stage runs on the build
  platform (static output; the x86_64 bun requires AVX2 and dies under
  emulation) and `Dockerfile.cross` cross-compiles the orchestrator with the
  cross GCC as linker instead of emulating rustc, which segfaults under
  Rosetta.
- The labdev chart overlay routes public workers through Kong on the shared
  wildcard host (`/p-` as a string prefix, no strip): the rke2 ingress-nginx
  normalizes every pathType to segment semantics, so a string prefix never
  matches there; the Admin API has no public route at all. The image now
  comes from the public ghcr (SemVer tag, digest-pinned), like tenancit.

## [0.2.0] - 2026-08-25

### Changed

- Future releases adopt the O'Saasy License and are classified as source
  available. Copies previously received under MIT retain the rights granted by
  those distributions.
- The Community/commercial boundary is documented without reintroducing a
  generic plugin runtime.

### Added

- Local-first worker observability in the cPanel: bounded operational events,
  logs, live tail, passive health, request correlation and process lifecycle.
- Optional OTLP traces/logs export with W3C context propagation and
  Helm/Rancher configuration, without making a Collector a runtime dependency.
- Version-scoped worker workspace for files, observability and logs.

### Security

- Upgraded Wasmtime and WASI to a patched release line after the public
  dependency audit identified advisories affecting the previous runtime.
- Bounded and redacted worker console capture.
- Manual/on-deploy health checks without periodic polling that would keep
  serverless workers warm.
