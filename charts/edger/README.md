# EdgeR Helm chart

## Chart source

The chart is published to the GitHub Container Registry at
`oci://ghcr.io/djalmajr/charts/edger` on every `vX.Y.Z` tag, one chart version
per tag, including pre-release tags such as `X.Y.Z-rc.N`. It is a public
package: pulling it needs no credentials.

The published chart records the `image.digest` (sha256) of the image built for
the same release, so installing it runs exactly that image, and no digest is
ever passed by hand. A chart packaged directly from this repository has an
empty digest and falls back to the `appVersion` tag.

The image and the chart are two ghcr packages that share the same tag:
`ghcr.io/djalmajr/edger` (image) and `ghcr.io/djalmajr/charts/edger` (chart).

## Rancher (UI)

### Add the chart repository

Apps → Repositories → Create, with target **OCI Repository**:

- Name: `edger`
- URL: `oci://ghcr.io/djalmajr/charts/edger`
- No authentication (public package)

Use the full chart path, not just the `charts` namespace: ghcr does not
expose the catalog listing Rancher would use to discover the charts inside a
namespace.

Declarative equivalent:

```yaml
apiVersion: catalog.cattle.io/v1
kind: ClusterRepo
metadata:
  name: edger
spec:
  url: oci://ghcr.io/djalmajr/charts/edger
  refreshInterval: 3600
```

Pre-release versions only appear with the "show pre-release versions" user
preference enabled in the Rancher preferences page.

### Install

Apps → Charts → `edger` → **Install**. Choose the namespace and the release
name (for example `edger`). The form is grouped into **Runtime**,
**Networking**, **Auth**, **Resources**, **Observability**, **Scaling** and
**Routing**.

While **Enable Ingress** is on, the Networking fields are:

- **Ingress Host** — hostname for the Ingress; wildcards such as
  `*.example.com` are allowed.
- **Ingress Class** — select with the IngressClasses available in the
  cluster; leave empty to use the cluster default.
- **Ingress Path** — path prefix routed to EdgeR (default `/`).
- **Ingress Path Type** — `Prefix` (default), `ImplementationSpecific` or
  `Exact`; use `ImplementationSpecific` for Kong string-prefix paths such as
  `/apps/`.
- **Ingress Annotations** — Ingress annotations as key/value pairs.
- **Enable TLS** — attach TLS configuration to the Ingress (default off);
  when on, **TLS Secret Name** asks for the existing Kubernetes TLS Secret.

The Auth fields are:

- **Root Key Secret** — existing Secret holding the root key. Leave empty to
  create one from **Root Key**.
- **Root Key Secret Field** — Secret data key holding the root key value
  (default `root-key`).
- **Root Key** — required while **Root Key Secret** is empty. The chart stores
  it in the `<release-name>-root-key` Secret.
- **Initial Root Password Secret** — optional existing Secret used to seed the
  `root` console user when that account does not yet exist, including a store
  that already has operator accounts created through the root token.
  The chart mounts the selected field read-only and passes only its path as
  `EDGER_ROOT_PASSWORD_FILE`. The root key remains available for token login.
- **Initial Root Password Secret Field** — field inside that existing Secret
  (default `password`). Leaving the Secret name empty disables password
  bootstrap.
- **Console Root Username** (`consoleAuth.rootUsername`) — which existing
  console account is the root (sets `EDGER_ROOT_USERNAME`). Empty keeps the
  default `root` and renders no variable. A non-empty name must already exist
  and be active in the console store, or the boot fails naming the variable;
  the initial root password seed is not used for it. Choosing an account
  changes only its `is_root` flag, never its stored role or scopes. The old
  `root` account stays as a common admin account and can never be deleted.
  Going back to the default gives the root back to it, but does not enable it
  nor change its password: check both before.
  The root token (`ROOT_API_KEY`) is a separate credential and is
  unaffected.

For a chart-created root key, retrieve it with:

```bash
kubectl -n <namespace> get secret <release-name>-root-key \
  -o jsonpath='{.data.root-key}' | base64 --decode
echo
```

The initial password is never a chart value or ConfigMap entry. After a root
user exists, changing the mounted Secret does not replace that user's stored
password; use the authenticated password-change flow. Keep the API key database
on persistent storage so users and sessions survive a restart.
The cPanel **Users** and **Sessions** pages are available to root and to a
console session whose user row has role admin; the console **Settings** page
and the other root-only operations (catalog, routing-policy, state export,
release-marked worker installs and the internal-call bypass) keep their
guards. The app's own **Settings** tab is not one of them (EDG-221): it opens
with `workers:read` alone; its Scheduled tasks card reads
`GET /api/admin/cron/jobs` and needs `observability:read` on top, and shows
what it needs when the credential lacks it. Console
access control is database state, not a chart value: the `root` user is
unique and immutable (role admin, `isRoot`), and only root creates, promotes
or demotes the admin role. A console admin manages only the covered
operators: every permission, namespace and worker of the target must be
within the admin's own grants (no glob subsumption; a `*` entry covers a
whole scope dimension), and the root row and the other admins are listed
without actions. The covered operations are create, edit, disable and delete
of operators, their password reset and their session revocation. An admin may
revoke its own other sessions; its current session stays protected (only
logout ends it). Role demotion, disabling and a grant reduction revoke the
target's sessions in the same write. An `egk_` API key with role admin gains
no user or session management.

A user created or password-reset by someone else gets a temporary password,
generated by EdgeR when the request body omits `password` (EDG-221): it is
returned once as `temporaryPassword` in the answer and the cPanel shows it in a
one-time reveal dialog. No chart value is involved; an explicit `password`
(automation) keeps working and answers without `temporaryPassword`. Until the
user chooses a new, different password, every admin route answers
403 `PASSWORD_CHANGE_REQUIRED` except `GET /api/admin/session`,
`POST /api/admin/logout` and `POST /api/admin/me/password`, and a successful
change rotates the user's sessions and returns the new token. The cPanel
shows a non-dismissible change screen before the Shell for every entry path
(password login, pasted token, restored session). Existing users and the
root seeded from the Secret are not pending. The root key remains a separate
token credential.

### labdev example

Values taken from `values-labdev.yaml`:

| Field | Value |
| --- | --- |
| Enable Ingress | `true` |
| Ingress Class | `kong` |
| Ingress Host | `*.cloud4biz.com` |
| Ingress Path | `/apps/` |
| Ingress Path Type | `ImplementationSpecific` |
| Ingress Annotations | 3 key/value pairs (see below) |
| Enable TLS | `false` |
| Root Key Secret | `edger-root-key` |
| Root Key Secret Field | `root-key` |
| Persist Workers | `true` |
| Workers Volume Size | `5Gi` |

```yaml
konghq.com/preserve-host: "true"
konghq.com/protocols: https
konghq.com/strip-path: "true"
```

The `edger-root-key` Secret (key `root-key`) is pre-provisioned in the
namespace before the first install; the Helm section below shows the command.

### Upgrade

Apps → Installed Apps → `edger` → **Upgrade**, then choose the target version.
The release's current values come pre-filled; anything not exposed by the form
goes through **Edit YAML**. A release installed with Helm on the terminal also
appears in Installed Apps and can be upgraded from the UI — and vice versa.

## Topology: single replica by design

Workers live on the pod filesystem and the manifest index is in-memory, so a
second replica would install/serve different state per pod. Until worker
distribution exists, the chart **enforces** this: any render with
`replicaCount` other than 1 or `hpa.enabled=true` **fails on purpose**. Two
instances work together only during an update, while one replaces the other
(see the next section). Do not try to scale by replicas; scale vertically or
wait for worker distribution.

## Update without downtime

`updateStrategy` says how an upgrade replaces the pod:

| Value | What happens | When to use |
| --- | --- | --- |
| `Recreate` (default) | The old pod stops, then the new one starts. EdgeR is down meanwhile, for some seconds to some tens of seconds. | Always safe. Required by the two cases below. |
| `RollingUpdate` | The new pod starts on standby and gets ready, then the old one stops (`maxSurge: 1`, `maxUnavailable: 0`). The apps go on answering. | When every condition below holds. |

Any other value fails the render. Without a persistent volume (workers and
managed database) the default keeps the strategy of Kubernetes, as before.

Conditions of `RollingUpdate`:

- **The running version and the new one have the leader lock** (EDG-115). A
  version with it shows `edger_leader` in `/metrics`. The first upgrade to a
  version with the lock uses `Recreate`, and so does going back to a version
  without it: that version ignores the lock, and two instances would write to
  the same volume.
- **A `ReadWriteOnce` volume needs both pods on the same node.** Elsewhere the
  new pod waits for the volume and the upgrade does not end; the old one goes
  on serving. `ReadWriteOncePod` does not work. The file system must support
  `flock`: where it does not, both instances lead.
- **The node has room for two pods.** Requests and limits count twice during
  the upgrade, and each instance keeps its own app processes.
- **Who installs apps tries again.** During the switch the Service can reach
  the instance on standby, which answers a change with `503`, the code
  `EDGER_STANDBY` and `Retry-After: 5`. Repeat the request.
- **Who listens to SSE reads the state again after a reconnection.** The stream
  stays with the old pod until its signal, then ends cleanly, and the client
  connects to the new pod. What an app publishes through the new pod meanwhile
  (some 5 seconds, plus the time to reconnect) does not reach that client:
  events are not shared between instances nor kept.
- **Apps that keep data on workerd answer through the new pod during the
  switch** (EDG-234). The new pod, on standby, forwards their visits to the
  old one over a Unix socket on the shared volume, and a visit waits only
  for the data to change hands. This needs both pods to run a version with
  the socket (EDG-234) and a file system that supports Unix sockets;
  without it, those visits wait and get `503` as before. A visit the old
  pod may have run but did not answer gets `502` with
  `WORKERD_LEADER_LOST` and is never sent again.

The upgrade that turns `RollingUpdate` on still cuts some visits for a second or
two: the pod it stops was created without the `preStop`. To do it together with
the first upgrade to a version with the lock, stop the old pod first
(`kubectl -n <namespace> scale deployment/<name> --replicas=0`, and wait for the
pod to be gone), then upgrade with `updateStrategy=RollingUpdate`. That upgrade
stops EdgeR as `Recreate` does; the next ones do not.

With `RollingUpdate` the chart also sets:

- a `preStop` of 5 seconds, so that the Service stops sending visits to the old
  pod before its signal. The old pod goes on serving, and leading, meanwhile. A
  proxy that takes longer than that to drop a pod still loses visits; Traefik
  with its default settings takes about 2 seconds;
- `terminationGracePeriodSeconds` of at least the `preStop` plus the shutdown
  budgets (5 + 37 s; more when `httpDrainMs` is above `10000`). Less than that
  fails the render. With `httpDrainMs: 0` the drain has no limit, so only the
  usual 37 s are checked: choose the grace period yourself;
- `fsGroupChangePolicy: OnRootMismatch`, unless `podSecurityContext` has its
  own. Without it, some storage drivers open the mode of every file of the
  volume for the new pod, and the leader refuses its database ledger
  (`503 SQLD_UNAVAILABLE`) until the init container of the new pod ends. It only
  helps when the root of the volume already has the group: after you restore a
  volume or change `fsGroup`, do the first update with `Recreate` and
  `fsGroupChangePolicy: Always`.

The render refuses `RollingUpdate` with `managedDatabase.enabled` and no
persistence for the workers, because the lock is on the workers volume. It also
refuses `EDGER_HTTP_DRAIN_MS` in `extraEnv`: use `httpDrainMs`. Without any
volume, the installed apps are lost in every update, as before.

A new pod that never gets ready changes nothing: the old one goes on serving
and leading. Fix the values, or run `helm rollback`.

To go back to a version without the lock, install the published chart of that
version. It carries the digest of its own image, and it always uses `Recreate`
with a persistent volume:

```bash
helm upgrade edger oci://ghcr.io/djalmajr/charts/edger --version <old version> \
  -n <namespace> -f <values>
```

Do not go back with `--set image.tag` on the new published chart: its
`image.digest` wins over the tag, so the pod restarts with the new version.
`helm rollback` to a revision from before the lock is also safe, because that
revision has `Recreate` in its own manifest.

With `kubectl apply` of a rendered manifest, go back by applying the whole
render of the old version. Never use `kubectl rollout undo` or
`kubectl set image` for that: they keep `RollingUpdate`, and the version without
the lock would write to the volume next to the leader.

## Routing: tenant allowlists and A/B splits

Two independent opt-ins, both **off by default**; each flag enables only its
own half of the per-app routing policy, and with both off the render has no
Tenancit dependency (no env, no volume, no Secret reference).

- **Enable Tenant Routing** (`tenantRouting.enabled`) — gate a worker's
  access by tenant allowlists. With it on, EdgeR resolves the request
  hostname against the Tenancit Consumer API and only serves apps whose
  routing policy lists the identified tenant slug.
- **Enable Weighted Routing** (`weightedRouting.enabled`) — split versionless
  requests across weighted app versions (A/B) from the app's routing policy.
  It can be enabled alone.

While tenant routing is on, the render **fails on purpose** until all of this
is provided:

- **Tenancit Identify URL** — the exact HTTPS URL of the Consumer API
  endpoint in this cluster, for example
  `https://tenancit.<host>.<cluster>/v1/identify`. The path must be exactly
  `/v1/identify`, with no query, fragment or userinfo; plain HTTP is only
  accepted for loopback hosts.
- **Tenancit Token Secret** and **Tenancit Token Secret Field** — an
  existing Kubernetes Secret holding the `tenant:identify` API client token.
  The chart never creates that Secret and there is no form field for the
  token: it is mounted read-only at the fixed path
  `/var/run/secrets/edger-tenancit/token` and referenced only through
  `EDGER_TENANCIT_TOKEN_FILE`, so the token never appears in the ConfigMap,
  in release values or in logs. Pre-provision it in the namespace, reading
  the value from a file:

```bash
kubectl -n <namespace> create secret generic tenancit-identify-token \
  --from-file=token=./tenancit-token.txt
```

The ConfigMap always carries `EDGER_TENANT_ROUTING_ENABLED` and
`EDGER_WEIGHTED_ROUTING_ENABLED` (`"true"`/`"false"`) and only carries
`EDGER_TENANCIT_IDENTIFY_URL` while tenant routing is on.
EdgeR reads the mounted token at startup; restart the pod after rotating the
Secret so the client uses the new credential.

Limits:

- The identified domain is **domain context, not user authentication**: it
  only decides which tenants may reach the app. Each worker keeps its own
  authentication/authorization for its data.
- The routing policy of an app is process-local memory backed by the workers
  PVC; with no policy for an app the current public routing applies. Do not
  assume a `traffic`/allowlist policy is already published.
- The chart remains single-replica (see the topology section above), so
  nothing in this section claims production readiness.

## Compression

EdgeR compresses **app responses** (brotli + gzip) through the full pipeline.
Three independent switches in the **Runtime** group, all mapped to the
`EDGER_COMPRESSION*` envs of the ConfigMap:

- **Enable Response Compression** (`compression.enabled`) — mounts the
  compression layer. When disabled, **no layer is mounted at all**: no
  `content-encoding`, no `406` for an unsatisfiable `Accept-Encoding`, and
  no `Vary` added by the layer.
- **Compression Minimum Body Size** (`compression.minBytes`, default `1024`)
  — the minimum body size to compress **when the size is known**. Unknown-size
  (streaming) bodies are always candidates: the encoder flushes per chunk.
- **Compression Level** (`compression.level`, default `default`) —
  `default`, `fastest`, `best` or a precise integer. `best` is brotli quality
  11, the most expensive setting for dynamic/streaming bodies; prefer
  `default` (quality 4) unless a specific ratio target justifies it.

Behavior, always on with compression enabled:

- Only responses marked as app are compressed; the control plane
  (`/health`, `/ready`, `/metrics`, admin API, MCP) is never compressed.
- Responses that already carry a `content-encoding`, `Cache-Control:
  no-transform`, an already-compressed media type, or an `attachment`
  disposition pass through intact.
- An `Accept-Encoding` that accepts **neither `br`, `gzip` nor `identity`**
  answers `406 Not Acceptable` **only for app responses** (same body and
  headers the layer would pass through, plus `Vary: Accept-Encoding`);
  the control plane returns its normal response, uncompressed, and never
  answers 406.
- `/metrics` exposes the byte counters
  `edger_http_compression_bytes_in_total{encoding="br"|"gzip"}` (response
  bytes before compression) and
  `edger_http_compression_bytes_out_total{encoding="br"|"gzip"}` (compressed
  bytes delivered), recorded when the compressed body ends — streaming and
  abandoned bodies count whatever passed.

Invalid `EDGER_COMPRESSION*` values never fail the boot: the binary logs a
warning and falls back to the default of that variable (`on` / `1024` /
`default`).

Breach note (size channel): a compressed body leaks information through its
size. Responses that reflect user input together with a secret (CSRF token,
session data) can leak the secret by size — mitigate with `Cache-Control:
no-transform` on those routes, per-request masked tokens, or
`EDGER_COMPRESSION=off`.

## Version retention

Every enabled version of an app can keep processes alive, so old releases
would pile up. With `autoDisableOldVersions: true` (the default, mapped to
`EDGER_AUTO_DISABLE_OLD_VERSIONS=on`), a change of the default version — a
promote, or an install that becomes the default — leaves enabled only the new
default and the version that was the default right before it. The other
enabled versions are disabled the same way as the manual toggle: the choice
survives a restart, their processes drain in the background, and no file is
deleted.

- Never disabled by this rule: staged versions, internal drafts
  (`visibility: internal`), versions bundled in the image, versions with
  weight in the app's routing policy, and the cPanel (it has its own rule). Installing an internal draft is not a
  default change.
- A URL pinned to a disabled version (`/<name>@<version>/`) stops answering,
  and so does a `base:` path that only a disabled version declares.
  To go back to a disabled version, enable it first and then promote it.
- The promote and install responses list the disabled versions in `retired`.
  If the step fails, the promote or install still succeeds, nothing is
  disabled, and the response carries `retireError` with the error code; the
  next default change tries again.
- Each disabled version records a `worker.version_retired` operational event
  (`info`); a failure records one `warn` event with `outcome: failed`.
- The rule runs only on a default change, never at boot or on a rescan, so an
  upgrade alone disables nothing.

Set `autoDisableOldVersions: false` to keep every version enabled. An invalid
value of the variable logs a warning and falls back to `on`.

### Old versions leave the volume

Since 0.7.0, after the same change of version, the disabled versions that are not
among the newest ones of the app are **deleted**. `keepVersions: 5` (the default,
mapped to `EDGER_KEEP_VERSIONS`) says how many of the newest stay, the one that
answers included; `0` keeps every version, and so does a value that cannot be
read, with a warning. `keepVersions` in the manifest of the version that answers
decides for its app.

- Never deleted: the version that answers, the one before it, any enabled
  version, the ones with weight in the routing policy, staged versions, internal
  drafts, the ones with a `release` still to run, and the core apps. An app that
  is off the air keeps every version.
- Only the files of the version leave. The data, the variables of the other
  versions and the secrets of the app stay. A version of a secret that only the
  deleted version asked for is forgotten when that secret is written again.
- The promote and install responses list them in `removing`; they leave in the
  background. Each one records a `worker.version_removed` event with the bytes it
  gave back, and a line in the history of the app. A version that cannot be
  deleted stays, with a `warn`, and the next change tries again.

**Before the upgrade to 0.7.0**, to choose what leaves, install it with
`keepVersions: 0` and look at the list, which deletes nothing:

```bash
edger admin workers cleanup --keep 5
```

Then run it again with `--yes` to delete them now, or set `keepVersions: 5` and
let each app do it at its next change of version.

## Console of the apps on the volume

EdgeR keeps the last events of all the apps in memory: 2,000 in all and 200 for
each version. A restart loses them, and a busy app pushes out its own older lines.
With `consoleLogs.persistent: true`, each line that an app writes on its console
also goes to `<first runtime.workerDirs>/.edger/console-logs/`, and the logs of a
version in the console have the tab **Saved console**, with search.

| Value | Variable | Default |
| --- | --- | --- |
| `consoleLogs.persistent` | `EDGER_CONSOLE_LOGS_PERSIST` (`on`/`off`) | `false` |
| `consoleLogs.maxMbPerApp` | `EDGER_CONSOLE_LOGS_MAX_MB` (1 to 200) | `20` |
| `consoleLogs.days` | `EDGER_CONSOLE_LOGS_DAYS` (1 to 90) | `7` |

- The quota is of one app, with all its versions: a noisy app loses only its own
  oldest lines. Count `maxMbPerApp` for each app in the size of the volume.
- The lines are the ones that the console shows: at most 500 characters, without
  the secrets that EdgeR gave to the app, and whole lines that announce a secret
  are masked. Anything else that an app writes is kept, so personal data that it
  prints stays for `days`.
- It needs `userWorkers.persistence.enabled`, or a new Pod starts without them.
- Deleting an app does not delete its lines; they leave after `days`.
- The files are not in the state export. A line that could not be kept counts in
  `edger_saved_output_lost_lines_total`, and the next one of that app says how
  many are missing.

## Access statistics per app

With `accessStats.enabled: true` (on by default), every answer of a user app is
counted: requests, bytes as they left (after compression), statuses, the time to
the head of the answer, unique visitors, and four short lists of keys (paths,
countries, referrer origins, devices). The numbers live in
`<first runtime.workerDirs>/.edger/access-stats.db` for `days` days, answer
`GET /api/admin/observability/access` and the **Access** tab of the app, and the
counts of the whole installation are kept for 30 days whatever `days` says.

| Value | Variable | Default |
| --- | --- | --- |
| `accessStats.enabled` | `EDGER_ACCESS_STATS` (`on`/`off`) | `true` |
| `accessStats.days` | `EDGER_ACCESS_STATS_DAYS` (1 to 90) | `30` |

- **Nothing personal is stored.** The visitor's address and User-Agent exist
  only as one hash per day (a daily key, so a visitor cannot be followed across
  days), and are never written, logged or exported; bots are not visitors.
- The visit never waits for the disk: the request hands a small sample to a
  writer thread of its own, which writes every 10 s and once at the exit. A
  full queue drops the sample and counts in `edger_access_stats_dropped_total`;
  a broken file renames to `access-stats.db.damaged` and a new one starts.
- Core apps (`cpanel`, `webide`), the control plane, health checks, warmups,
  cron and internal calls are not counted. The store is not in the state export.

## Copies of the data on workerd

With `runtime.jsRuntime: workerd`, `workerdBackup.every: 6h`
(`EDGER_WORKERD_BACKUP_EVERY`) makes EdgeR copy the data of each app when its newest
copy is that old, without stopping the app for more than an instant. The value is in
minutes (`30m`) or hours (`6h`); empty, the default, never copies by itself.

- **The copies stay on the same volume,** in
  `<first runtime.workerDirs>/.edger/workerd-backups/<app>/scheduled-<date>/`. The last
  3 of each app are kept, or the number of `workerdBackup.keep`
  (`EDGER_WORKERD_BACKUP_KEEP`, from 1 to 1000), apart from the ones that you ask for:
  count their size in the volume, and take the newest to another place.
- `edger_workerd_backup_timestamp_seconds{worker,namespace}` has the time of the newest
  copy of each app, and `0` without any. Alert on its age.

## Reserved hosts

An app claims a domain by declaring it in `hosts:`, and then receives every
path of that domain. `reservedHosts` (empty by default, mapped to
`EDGER_RESERVED_HOSTS`, read once at boot) lists the hosts no app may claim.
**Reserve the console host**, and any other host EdgeR itself answers:

```yaml
reservedHosts:
  - edger.example.com
```

In the Rancher form, write them separated by commas.

- Installing a package that declares a reserved host is refused with
  `403 HOST_RESERVED`, for the root key and for `staged=true` too, before
  anything is written. A files upload that replaces the manifest is refused
  the same way.
- A version already on disk with a reserved host (found at boot or on a
  rescan) is indexed without that host and keeps its other hosts, with one
  `warn` line naming the worker, the version and the host. The boot goes on.
  A version left with no host does not start to answer on `/<name>/`.
- A reserved host is served as any host without an owner: `/api`, the health
  and metrics routes and the console (`/cpanel`, `/webide`) answer, and `/`
  redirects to the console. Apps without `hosts:` still answer there on
  `/<name>/` and on their own `base:`; the list does not turn that off, an
  [address for the apps](#an-address-for-the-apps) does.
- With or without this list, a user app cannot take a console path: a `base:`
  at or below `/cpanel` or `/webide` is refused with `400 CORE_NAME_RESERVED`
  on install and on a files upload. A version already on disk is indexed
  without that `base:`, with one `warn` line, and keeps answering on
  `/<name>/`.
- Only root changes `cpanel` and `webide`: every write on them (install, files,
  promote, enable, disable, delete, recycle, secrets, database, routing
  policy) answers `403 CORE_REQUIRES_ROOT` to any other credential, a console
  user with the `admin` role and a key with every permission included.
- The other hosts are held by the API key: an app keeps the hosts it owns, and a
  new one needs a key whose `hosts` list covers it or, without a list, a key with
  `workers: ["*"]`. Anything else answers `403 HOST_NOT_ALLOWED`; root is never
  held by this rule. The boot adds a nullable `hosts` column to `api-keys.db`:
  existing keys stay without a list, and a rollback to the previous version still
  opens the file, but that version applies no list.
- Reserved names match exactly, ignoring case, port and trailing dot. A subdomain is
  another host. Write an internationalized name in its punycode (`xn--`) form.
- A malformed entry stops the boot with an error that names it. A misspelled
  but well-formed host is accepted and protects nothing: check the value.

## An address for the apps

An app without `hosts:` answers on `/<name>/` at the address of the console, so
for the browser both are one origin. `appsUrl` (empty by default, mapped to
`EDGER_APPS_URL`, read once at boot) gives those apps an address of their own:

```yaml
reservedHosts:
  - edger.example.com
appsUrl: https://apps.example.com
```

**The DNS name, the certificate and the route (Ingress, Gateway or proxy) of the
new address are up to you.** The chart creates none of them. The route goes to
the same Service and has to keep the `Host` header. Prepare them first: from the
restart on, the apps no longer answer at the console address.

| Host of the request | Control plane, health, metrics | `cpanel`, `webide` | Apps without `hosts:` | `/` |
|---|---|---|---|---|
| in `reservedHosts` | answers | answers | 404 | goes to the console |
| of `appsUrl` | 404 | 404 | answers: name, `@version`, `base:` | the app with `base: /`, or 404 |
| any other one | as without `appsUrl` | as without `appsUrl` | as without `appsUrl` | as without `appsUrl` |

- The console and the WebIDE open the apps at the new address. A project that is
  already in the WebIDE does too, with nothing to change in it.
- An app with its own domain keeps it. Cron jobs, `invoke`, health checks and
  the Kubernetes probes do not depend on this option.
- No app may declare the host of `appsUrl`, as with a reserved host.
- At the console address the server answers 404 to an old link to `/<name>/`.
  What a browser stored there for an app (cookies, `localStorage`) does not move.
- A browser that visited an app before may still have its service worker, which
  answers for the old page without asking the server. The console and the WebIDE
  remove every service worker of their address when someone signed in opens them.
  Without that visit, the first one to the old link may still show the old page:
  the browser then looks for the script of the app, gets one that removes itself,
  and loads the page again, now with the 404. For that, the proxy has to keep
  sending the old paths of the apps at the console address to EdgeR; when it
  answers them itself, only the visit to the console removes the service worker.
- A page that the app sent with a long `Cache-Control: max-age` can still open
  from the cache of the browser until that time ends or the person reloads it.
  EdgeR cannot take it back. To end it at once, clear the data of the site, which
  also erases the WebIDE projects kept in that browser.
- With the option, `invoke` refuses to be opened as a page (`403 FORBIDDEN`).
  Over plain HTTP the browser does not tell EdgeR that it opens a page, so every
  answer of `invoke` also carries `Content-Security-Policy: sandbox`: the page
  has neither the origin of the console nor scripts. Calls to it do not change.
- The apps still share the new address among themselves. An app that must be
  apart from the others needs its own `hosts:`.
- The value is one origin: `http` or `https`, a host, maybe a port. The boot
  stops with an error that names the variable when it has a user, a path, a
  query or a fragment, when its host is not a plain host name or is also in
  `reservedHosts`, or when `reservedHosts` is empty.

## SSE, WASM guests and the managed database

These features are implemented in PR #179 (EDG-52 to EDG-56) and not yet
released; nothing here says an environment already runs them. This
section lists what the chart exposes today and what it does not.

**Host-held SSE** ([planning doc](../../planning/edger/docs/sse.md)). Three
environment variables, read once at boot, with no upper bound; an invalid value
logs a `warn` and falls back to the default:

- `EDGER_SSE_MAX_CONNECTIONS` (default `1024`, process total; `0` keeps the
  broker registered but disabled, so an authorized subscription answers
  `503 SSE_UNAVAILABLE`).
- `EDGER_SSE_MAX_CONNECTIONS_PER_APP` (default `256`, minimum `1`; a ceiling over
  the manifest `sse.maxConnections`).
- `EDGER_SSE_HEARTBEAT_MS` (default `15000`, minimum `1000`; also the TTL check
  granularity).

Set `sse.maxConnections`, `sse.maxConnectionsPerApp` and `sse.heartbeatMs`
to emit these variables. Empty strings omit them and retain the binary defaults;
explicit `0` is passed through. Rancher exposes the same fields.

```yaml
sse:
  maxConnectionsPerApp: "128"
```

`websocket.maxConnections` (default `1024`, `0` accepts none) and
`websocket.maxConnectionsPerApp` (default `256`) do the same for the WebSockets of
the apps on workerd (EDG-216).

The broker lives in the process memory, so there is no fan-out across pods (the
chart is single-replica by design). A client that stopped reading keeps its
slot until the TCP connection ends, and disabling or deleting a worker does not
close open subscriptions: they end at their own TTL.

**App secrets and egress** (already in the chart). `appSecrets.enabled`,
`appSecrets.dbPath` and `appSecrets.keySecret.name`/`.key` become
`EDGER_APP_SECRETS_DB` and `EDGER_SECRETS_KEY_FILE`; the master key comes from an
existing Secret and is never stored by the chart. `egress.blockCidrs` becomes
`EDGER_EGRESS_BLOCK_CIDRS`, and the node IP is always set in `EDGER_NODE_IP`.
WASM guests use the same vault (secrets are injected per execution) and the same
egress guard (through the `edger_http_v1.fetch` import). These keys have no
Rancher form fields.

**External secrets vault** ([planning doc](../../planning/edger/docs/external-secrets.md)).
`externalSecrets.enabled=true` with `url` lets the value of an app secret be in an
OpenBao or HashiCorp Vault (KV v2); it needs `appSecrets.enabled=true`. Choose one
login: `kubernetes.role`, with a token of the service account that the chart projects
(`kubernetes.audience` optional), or `tokenSecret.name`/`.key`, an existing Secret with
a token of the vault. `caConfigMap.name`/`.key` adds a private CA. The policy only needs
`read` on `<mount>/data/<prefix>/*`. These keys have no Rancher form fields.

**Managed SQLD database** ([planning doc](../../planning/edger/docs/sqld-managed.md)).
EdgeR manages namespaces on an **external** `sqld`; it does not start one, and
this chart does not deploy one. Set `managedDatabase.enabled=true` and configure
`adminUrl`, `userUrl`, `adminKeySecret.name`/`.key`,
`signerKeySecret.name`/`.key` and `budgetBytes`. All are required, together with
`appSecrets.enabled=true` and its existing vault Secret. Incomplete configuration
fails rendering. Rancher exposes these fields. No key contents belong in values.

The seven `EDGER_SQLD_*` variables are emitted together. Admin and signer keys
are mounted read-only at `/var/run/secrets/edger-sqld-admin/key` and
`/var/run/secrets/edger-sqld-signer/key`, outside the default worker, overlay and
Deno cache roots. Secret files use `0440` with the process group supplied by
`fsGroup`; the effective `runAsGroup` must equal `podSecurityContext.fsGroup`.
Keep custom guest-readable roots away from every key mount; boot verifies this.
The signer master must differ from the app vault master. Admin keys must be
printable ASCII without internal spaces; signer masters are 32 raw bytes or
base64 of exactly 32 bytes. The chart never creates these Secrets.

`managedDatabase.persistence` creates a dedicated RWO PVC (`size`, `storageClass`)
or mounts `existingClaim`. An init container using the same image and security
context as EdgeR creates/chmods `registry` and `backups` to `0700` without
special bits as the same UID. It restores `0600` on existing regular files
under both directories after fsGroup remount changes, including ledger,
journal, backups and staging, without following symlinks or modifying other
file types. Existing files must belong to that UID; boot still rejects unsafe
paths and WAL/SHM sidecars. The ledger is `/var/lib/edger-managed/registry/registry.db`, and backups go
to `/var/lib/edger-managed/backups`; the root filesystem stays read-only. The
backup cap is `max(256 MiB, 4 × app quota)`. Budget for three retained copies
plus one staging file per app, each up to that cap (up to 16× a large app's
quota), in addition to its database, WAL and temporary files. The
storage driver must honor `fsGroup` so this non-root init container can write
the volume root. Existing claims must permit that UID to create/chmod these
directories. A release with only managed storage uses `Recreate`.
Back up the ledger consistently and retain its signer master separately.

`adminUrl` must be a reachable HTTP(S) origin; `userUrl` must be a distinct HTTP
data origin, never port 9090. `budgetBytes` is decimal, at least 16 MiB and a
multiple of 4096; the ledger rejects budget changes on later boots. File,
URL and budget validation still runs at boot. The external manifest
`deploy/production/sqld.yaml` provides a separate `sqld-admin` ClusterIP Service
on 9090 and a NetworkPolicy admitting only the `edger` pod in its namespace.
These source changes do not imply a release or an installation in any environment.
Run `bash charts/edger/tests/render-check.sh` from the repository root for
offline rendering checks; `HELM_BIN` can point to a specific Helm executable.

**Pod shutdown.** On SIGTERM the `edger` drains open HTTP connections for at
most `EDGER_HTTP_DRAIN_MS` (default `10000`, counted from the signal; `0`
removes the limit and the wait is unbounded again; an invalid value logs a
`warn` and falls back to the default). When it expires, the remaining
connections die with the process after a `warn`; cron and the worker pool still
shut down normally and the exit is successful. It applies to every HTTP
connection, not only SSE. The default budgets add up the drain (10 s), cron
(8 s: 5 grace, 1 abort-wait, 1 margin, 1 post-abort wait), the pool (up to
15 s), the stop of a worker bundle in progress (up to 3 s) and the last lines of
the log (up to 1 s, only when nobody reads it), which is a 37 s
ceiling when `EDGER_HTTP_DRAIN_MS` is not `0`.
After aborting the cron supervisor, shutdown waits at most one more second
and warns if it still has not stopped. This chart sets
`terminationGracePeriodSeconds: 45` by default, configurable through the value
of the same name, leaving margin over those default budgets, also with the 5 s
`preStop` of `updateStrategy: RollingUpdate`. Increase it when
changing shutdown budgets. This is derived from the code, not tested in a
cluster. A SIGTERM during the boot has nothing to drain: EdgeR stops a worker
bundle in progress (up to 3 s), waits up to 30 s for a `release` command in
progress, starts nothing new and exits with code 143. Set `httpDrainMs` to emit `EDGER_HTTP_DRAIN_MS`; an empty string
retains the binary default, and `0` is passed through (unbounded drain).


**Ephemeral WASM.** A `kind: wasm` worker with `ttl: 0` (also the default for
this kind) creates a fresh isolate per request. One Engine and a content cache
of compiled modules are shared per process, keyed by SHA-256 of the bytes with
an eight-module LRU limit. Identical bytes compile once while cached, including
across worker versions; eviction or process restart requires recompilation.
Stores, instances, env, secrets and HTTP grants remain per execution, and import
policy is checked again on every cache hit. `ttl` controls isolate lifetime.

## Helm (terminal)

### Get the overlay

The labdev overlay lives in the repository at `charts/edger/values-labdev.yaml`
and is also shipped inside the published chart package:

```bash
helm pull oci://ghcr.io/djalmajr/charts/edger --version X.Y.Z --untar
# the overlay lands at edger/values-labdev.yaml
```

### Pre-provision the root key

Before the first install, create the `edger-root-key` Secret in the namespace.
Read the key from a file — never pass it on the command line:

```bash
kubectl -n hyper create secret generic edger-root-key \
  --from-file=root-key=./edger-root-key.txt
```

### Install or upgrade

```bash
helm upgrade --install edger oci://ghcr.io/djalmajr/charts/edger \
  --version X.Y.Z \
  -n hyper \
  -f edger/values-labdev.yaml \
  --history-max 5
```

If you are at the repository root, use the versioned overlay with
`-f charts/edger/values-labdev.yaml`. The overlay pins the single-replica
topology and expects the `edger-root-key` Secret. The published chart already
carries the image digest in `image.digest`, so no digest is passed by hand —
and never declare
`image.digest: ""` in a values file of your own: the empty value overrides the
chart's digest and the image falls back to the mutable tag.

### Verify

```bash
helm history edger -n hyper
kubectl -n hyper rollout status deploy/edger
kubectl -n hyper get deploy edger \
  -o jsonpath='{.spec.template.spec.containers[0].image}'
# ghcr.io/djalmajr/edger@sha256:...
curl https://<host>/apps/health
```

The `@sha256:` reference in the printed image proves the pod runs the
immutable image of the release. Kong strips the `/apps/` prefix (the
`konghq.com/strip-path` annotation), so `/apps/health` reaches EdgeR's
`/health` route.

### Roll back

```bash
helm rollback edger <revision> -n hyper
```

## Worker enable, disable and recycle

`POST /api/admin/workers/{name}/disable?version=<v>` persists the disabled
state, then releases that version's processes using the same bounded drain
as explicit recycle. The response keeps the existing fields and adds
`recycled`, the number released. If persistence fails, no process is closed.
The pool reads the current enabled state for TTL floor protection and floor
replenishment: a disabled version is not kept alive or recreated by
`minProcesses`. Enabling still schedules the floor prewarm in the background
(`prewarm: "scheduled"`); a cPanel enable also releases every version it
mutually disables. HTTP and MCP toggles share this behavior.

`POST /api/admin/workers/{name}/recycle?version=<v>` remains available to
restart an enabled version from its current files or apply changed secrets;
it keeps the enabled flag and schedules its floor prewarm when configured.

## Admin CLI inside the pod

`kubectl -n edger exec deploy/edger -- edger admin workers list` (or
`kubectl -n edger exec deploy/edger -- edger admin state export > estado.zip`)
operates
the local instance through its Admin API: no new tool in the image, no
direct file access, and the same rules, locks and events as the API.
Commands cover workers, secrets, keys, managed database and workerd data,
cron, events, stats and state export, plus `call` for any other Admin API
route. Details and exit codes: `planning/edger/docs/admin-cli.md`. Anyone
with `exec` in the pod already holds the mounted root key, so this adds no
new privilege.

## Upgrade notes

With worker persistence enabled, the Deployment uses the `Recreate` strategy by
default: an upgrade terminates the pod and starts the new one, so EdgeR is down
meanwhile. `updateStrategy: RollingUpdate` avoids it, under the conditions of
[Update without downtime](#update-without-downtime). The installed workers live
on the PVC and survive the upgrade either way.

From this version on, with `userWorkers.persistence.enabled` and
`runtime.persistCoreWorkerOverlay` (default `true`), the core worker overlay
(`/app/core-worker-overlays`) also survives restarts and upgrades: it is
mounted from the workers PVC under `.edger/core-overlays`. Content from the
previous `emptyDir` is not migrated, because it was already lost on every
restart. On image upgrades, the highest enabled cPanel semver is active
unless a version was explicitly promoted; a promoted version remains the
default.

The console users and sessions live in the same `api-keys.db` SQLite file as
the persistent API keys. From 0.3.2-rc.30 on, the boot adds
`must_change_password INTEGER NOT NULL DEFAULT 0` to `console_users`
through an additive, idempotent `ALTER TABLE` (only when the column is
absent): existing users keep `0`, no table is recreated, and rolling back to
an older image is data-safe (the older binary never references the column).
Take a consistent backup of `api-keys.db` before the upgrade — the state
export above already ships a consistent copy (`VACUUM INTO`) — and a raw
file copy is only consistent while EdgeR is stopped.

## Worker bundle limits

EdgeR runs `deno bundle` for a Deno app that is not a single file, once per
version (again when a file of the version or the image's Deno version changes).
The bundler runs in the same Pod as every app, so it is limited:

- **One at a time** in the whole process. The others wait for at most their
  worker `timeout` and then fail with `DENO_BUNDLE_BUSY`. A version that is
  already bundled does not wait.
- **Time:** `bundle.timeoutMs` (`EDGER_BUNDLE_TIMEOUT_MS`, default `120000`)
  for all the steps of one bundle. Above it: `DENO_BUNDLE_TIMEOUT`.
- **Memory:** `bundle.memoryMb` (`EDGER_BUNDLE_MEMORY_MB`, default `2048`, or
  half of the container memory limit when that is less) for the resident memory
  of the bundler processes together, checked every 20 ms. Above it:
  `DENO_BUNDLE_MEMORY`. A bundler that allocates fast can pass the limit for a
  moment, so keep a margin.

At a limit, the bundler and the processes it started are killed. Only that app
fails, and nothing retries on its own. A bundle that reached the time or memory
limit is paused for 60 s: it answers an error with the same code at once, without
waiting for its turn, so that it does not hold the others back. Each further
limit doubles the pause, up to 480 s; it is 60 s again after a bundle that
works. A request after the pause tries again, and so does one after a file of
the app changes. The `warn` in the log names the app
and the limit. An invalid value or zero logs a `warn`
and keeps the default.

Measured on x86_64 with Deno 2.9.8: an app whose output has 20 MB needs 1.25 to
1.30 GB, and one of 40 MB needs 1.6 to 1.8 GB. **Size the Pod for it:**
`resources.limits.memory` has to hold EdgeR, the running apps and one bundle.
With the default limit of 512Mi, a bundle gets 256 MB, which is enough for small
apps only.

The simple way out is to deploy the server already bundled in a single file:
EdgeR then runs it as it is, and these limits do not apply.

## Spare process

`spare.enabled: true` (off by default) sets `EDGER_SPARE=on`: the pod keeps a
second EdgeR process loaded, and when the active one dies or hangs the second
takes over while the port stays open. It covers the process only. The loss of
the pod, of the node or of the volume, and the whole container killed for
memory, are as before, and `replicaCount` stays 1.

Before you turn it on:

- **Memory.** Both processes and their apps share `resources.limits.memory`.
  Count each app with `minProcesses` twice, and raise the limit if the sum does
  not stay below 85% of it: above that the spare leaves, and there is no spare
  until it is back.
- **Probes.** The ones of this chart fit. A liveness probe of your own has to
  give up after more than 15 s in total, or it restarts the container before the
  spare can replace a hung process.
- **Alert.** `edger_spare_ready` in `/metrics` is 1 when a process can take over
  now. Alert when it stays at 0.

`terminationGracePeriodSeconds` and `updateStrategy` do not change. How a
takeover works, and what it loses: `planning/edger/docs/spare-instance.md`.

## Deno cache

By default each Pod starts with an empty Deno module cache in `/tmp`, and a
new Pod downloads every `npm:` dependency again before it can serve. With
`denoCache.persistent: true` the chart sets `EDGER_DENO_CACHE_ROOT` to
`<first of workerDirs>/.edger/deno-cache`, on the app volume, and a new Pod reuses
what the previous one built (measured: 4 to 37 MB per version in the
examples, and the startup of a new Pod drops from cold to warm — see
`planning/edger/docs/deployment-k8s.md`). It requires
`userWorkers.persistence.enabled`; the render fails without it. The
`workerd` engine does not use this cache. There is no size limit, and the
cache of versions that left the volume is removed at the next start or
takeover, by the leader only. The volume must be on local disk: the Deno cache uses
SQLite in WAL mode, which a network volume may not accept — on such a
volume either keep `denoCache.persistent: false`, or move the apps to a
local-disk volume.

## App memory limits

An app that uses too much memory falls alone, on Linux:

- **Its own limit.** Each Deno process is checked every 50 ms and killed at
  `memoryMb` of the app's manifest (default 512, or 128 with `lowMemory`).
- **The container.** When the memory in use passes 90% of
  `resources.limits.memory`, EdgeR stops one app process, waits for its memory
  to be released and looks again. The disk cache, which the kernel frees by
  itself, does not count. A bundle in progress is stopped first
  (`DENO_BUNDLE_MEMORY`). Then comes the process closest to its own `memoryMb`.
  For an hour after that, EdgeR compares each app with what it used at that
  first stop: the one that grew falls, and an app that only came back to its
  size is left alone, even when the other one leaks slowly. When stopping every
  app would not make room, because something else holds the memory, none is
  stopped and the log has a `warn`. Without a memory limit in the Pod this check
  is off.

A request in progress on that process gets a 500 with `WORKER_MEMORY_LIMIT`,
which says how much the app used and its limit; a response that was already
streaming is cut. The next request starts another process. The `warn` in the log
and the `worker.memory_limit` event name the app, the version, the usage, the
limit and the cause: `worker` (its own limit) or `container`. Only the first one
counts as a failure of the app in the circuit breaker.

The sum of `memoryMb` may be larger than the Pod's limit, but `container` events
mean that the apps do not fit: raise `resources.limits.memory` or reduce them.
WebAssembly apps run inside the EdgeR process: their memory counts for the
container, and stopping a Deno process is the only thing EdgeR can do about it.

App processes and the bundler also start with a higher `oom_score_adj` than
EdgeR, so the kernel chooses them first if the memory ends before EdgeR acts. This does not help in a
Pod of the BestEffort class, where EdgeR already has the maximum value, nor
where the kubelet makes the kernel kill the whole container at once
(`memory.oom.group`).

## Access and validation

Without an Ingress, forward the service from a machine with cluster access:

```bash
kubectl -n <namespace> port-forward service/<release-name> 3000:3000
curl --fail http://127.0.0.1:3000/healthz
open http://127.0.0.1:3000/cpanel/
```

The Deployment exposes liveness and readiness probes at `/livez` and `/ready`,
plus a `startupProbe` at `/livez` to cover rebuilding all worker bundles when
the image's Deno version changes. `probes.startup.enabled` enables it (default
`true`); `probes.startup.periodSeconds` sets the check interval (default `5`),
`probes.startup.timeoutSeconds` sets the timeout per check (default `1`), and
`probes.startup.failureThreshold` sets the number of failed checks allowed
(default `60`). The default startup budget is 5 minutes (60 × 5 seconds);
liveness and readiness checks start after the startup probe succeeds.
The configured root key is mounted from its Secret and is required for root
control-plane access.

## Backup and restore

The EdgeR state (installed workers, the core worker overlay and the API key
store) is backed up online through the admin API:

```bash
kubectl -n <namespace> port-forward service/<release-name> 3000:3000
curl --fail -H "authorization: Bearer <root-key>" \
  -o edger-state-$(date +%Y%m%d).zip \
  http://127.0.0.1:3000/api/admin/state/export
```

The route requires the root key and answers `application/zip`
(`Content-Disposition: attachment; filename="edger-state-<timestamp>.zip"`).
The export is consistent: it waits up to 30 s for in-flight deploys to
settle (otherwise `503 STATE_BUSY`), and a mutation started while the export
runs answers `409 STATE_EXPORT_IN_PROGRESS`. The zip contains `user-roots/0/`
(each user worker root), `core-overlay/` (the overlay root), `api-keys.db`
(a consistent copy made with `VACUUM INTO`) and `edger-state.json` (format,
EdgeR version, creation date and the source paths). Transient deploy files,
the raw database file and its sidecars, the top-level `.edger/` of the user
roots and symlinks are not included.

The zip contains the key hashes and every installed worker: keep it as a
secret. Sending it to a bucket is still manual; a scheduled upload lands in
0.3.3.

### Restore

Restore is offline: stop EdgeR, replace the workers PVC content with the zip
content, start EdgeR again.

1. Scale the deployment down:

   ```bash
   kubectl -n <namespace> scale deploy/<release-name> --replicas=0
   ```

2. Run a helper pod that mounts the workers PVC
   (`<release-name>-user-workers`, or `existingClaim` when set) as root:

   ```yaml
   apiVersion: v1
   kind: Pod
   metadata:
     name: edger-restore
     namespace: <namespace>
   spec:
     containers:
       - name: restore
         image: busybox:1.37
         command: ["sh", "-c", "sleep infinity"]
         volumeMounts:
           - name: workers
             mountPath: /data
     restartPolicy: Never
     volumes:
       - name: workers
         persistentVolumeClaim:
           claimName: <release-name>-user-workers
   ```

3. Empty the PVC, extract the zip into the chart paths (`user-roots/0/` at
   the PVC root, `core-overlay/` at `.edger/core-overlays/`, `api-keys.db`
   at `.edger/api-keys.db`) and fix ownership — the EdgeR pod runs as UID
   `10001`, the helper extracts as root:

   ```bash
   kubectl -n <namespace> cp edger-state-<date>.zip edger-restore:/tmp/
   kubectl -n <namespace> exec edger-restore -- sh -c '
     rm -rf /data/..?* /data/.[!.]* /data/*
     mkdir -p /data/.edger/core-overlays /tmp/restore
     unzip -q /tmp/edger-state-<date>.zip -d /tmp/restore
     cp -a /tmp/restore/user-roots/0/. /data/
     cp -a /tmp/restore/core-overlay/. /data/.edger/core-overlays/
     if [ -f /tmp/restore/api-keys.db ]; then
       cp /tmp/restore/api-keys.db /data/.edger/api-keys.db
     fi
     chown -R 10001:10001 /data
   '
   ```

   The `api-keys.db` destination is the `apiKeysDb` path from the zip's
   `edger-state.json`, translated onto the PVC. With the chart default that
   path is `/app/workers/.edger/api-keys.db`, i.e. `.edger/api-keys.db` at
   the PVC root (the command above). If `apiKeys.dbPath` points outside
   `/app/workers`, copy the `api-keys.db` entry to that path translated onto
   the corresponding volume, and mount that volume at the matching path in
   the helper pod as well.

4. Remove the helper pod and scale back up:

   ```bash
   kubectl -n <namespace> delete pod edger-restore
   kubectl -n <namespace> scale deploy/<release-name> --replicas=1
   ```

## Release notes

### 0.3.1

- Published as an OCI chart at `oci://ghcr.io/djalmajr/charts/edger`, with
  the release image digest recorded in `image.digest`.

### 0.2.0

- Initial EdgeR Helm chart release.
