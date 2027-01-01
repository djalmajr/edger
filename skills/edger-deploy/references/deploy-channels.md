# Deploy channels

All four channels land in the same admin API handler, so behavior (limits,
collisions, versions) is identical: cPanel is a UI over REST, and the two MCP
servers are JSON-RPC wrappers over the same REST routes.

Credentials: `Authorization: Bearer $EDGER_API_KEY` (or the `x-api-key`
header when no Bearer is present; if both are present, Bearer wins).
`$EDGER_API_KEY` can be the root key or a scoped `egk_` API key; the server
applies the key's permissions. Plain `curl` passes the CSRF check — it is
only enforced when the request looks browser-originated (`Origin` or
`Sec-Fetch-*` present).

## cPanel ("Publish a version")

The cPanel is served at `$EDGER_URL/cpanel/` (for example
`https://<host>/apps/cpanel/` behind the `/apps` prefix). Open the
**Publish a version** dialog:

1. Choose the zip (cap: 64 MiB). The server checks it without an install, and
   the dialog says the version that it replaces, its address and what is missing.
2. Publish, with a note of what changed if you want: the UI POSTs the raw zip to `POST /api/admin/workers/install` with
   `content-type: application/zip` and `x-edger-package-name` set to the zip
   file name.
3. The worker is active without a runtime restart.

The deploy and the Refresh action need the `workers:install` permission.
The page of the app also offers **Go back to this one** (promote a version back
to default, `workers:promote` — applied immediately) and **Delete version**
(`workers:delete`), the latter behind a confirmation dialog; the Files tab
lists, uploads and deletes files under `files:read` / `files:write` /
`files:delete` (file deletions behind a confirmation dialog too), and every
action is hidden unless the key holds the matching permission.

## REST

```bash
curl -sS -X POST "$EDGER_URL/api/admin/workers/install" \
  -H "Authorization: Bearer $EDGER_API_KEY" \
  -H "content-type: application/zip" \
  --data-binary @my-spa-1.0.0.zip
```

- **Body:** the raw zip (not JSON), up to 64 MiB.
- **Query:** `force=true` and/or `staged=true` (both default false).
- **Accepted headers:** `x-edger-package-name` (name hint when the manifest
  has no `name`), `x-edger-expected-revision` (the CAS revision for
  `force`).
- **Responses:** `201` for a new version, `200` for a replacement. The JSON
  body carries `name`, `version`, `url` (`/my-spa`), `kind`, `origin`,
  `revision` (save it for a later `force`), `staged` and `retired` (the older
  versions this install disabled, see "Versions, staged and promote").

With `hosts:` in the manifest, the domain follows the version the name serves,
so a new release goes in without taking the domain offline: install it with
`staged=true`, test it under `/<name>@<version>/`, then `promote` it — the
host switches to the promoted version. Rollback is promoting the previous
version, which stays enabled; to go back further, enable that version first.

## MCP HTTP (`$EDGER_URL/api/mcp`)

`POST`-only JSON-RPC. The install tool accepts **`zipBase64` only** —
`zipPath` is a local-transport argument and is rejected over HTTP. Body
limit: 96 MiB.

```bash
curl -sS -X POST "$EDGER_URL/api/mcp" \
  -H "Authorization: Bearer $EDGER_API_KEY" \
  -H "content-type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"edger.install_worker","arguments":{"zipBase64":"<base64 of the zip>","packageName":"my-spa","staged":true}}}'
```

Other arguments: `force` (boolean, default false), `expectedRevision`
(string; required with `force`). Tool failures come back as
`result.isError: true`, with `_meta.status` when a failure has an HTTP
status behind it.

## MCP stdio (`edger-mcp`)

A local binary that speaks newline-delimited JSON-RPC on stdin/stdout. Build
it from the repo with `cargo run -q -p edger-mcp --bin edger-mcp`.

Environment:

- `EDGER_URL` and `EDGER_ROOT_KEY` — both required together for the
  control-plane tools; `https` is required outside loopback. Despite the
  name, `EDGER_ROOT_KEY` accepts a scoped `egk_` API key: the value is sent
  as the Bearer credential and the server applies its permissions.
- `EDGER_MCP_WORKSPACE_ROOT` — optional; defaults to the current directory.
  `zipPath` (and any `workspaceRoot` argument) must stay inside it.

Example client registration (Claude Code; the shell expands the variables):

```bash
claude mcp add edger \
  -e "EDGER_URL=$EDGER_URL" \
  -e "EDGER_ROOT_KEY=$EDGER_API_KEY" \
  -e "EDGER_MCP_WORKSPACE_ROOT=$PWD" \
  -- cargo run -q -p edger-mcp --bin edger-mcp
```

`edger.install_worker` takes `zipPath` or `zipBase64` (exactly one), plus
`packageName`, `force`, `staged`, `expectedRevision` — the same semantics as
over HTTP. With `zipPath` the agent only passes the path to a local zip.

## API-key permissions

Catalog: `workers:read`, `workers:install`, `workers:delete`,
`workers:promote`, `workers:toggle`, `workers:invoke`, `files:read`,
`files:write`, `files:delete`, `observability:read`, `keys:manage`
(`*` is not storable; root passes everything).

| Operation | Permission |
|---|---|
| `GET /api/admin/workers` (list; read the `revision` field) | `workers:read` |
| `POST /api/admin/workers/install` | `workers:install` |
| `POST /api/admin/workers/{name}/promote` | `workers:promote` |
| `POST /api/admin/workers/{name}/enable`, `.../disable` | `workers:toggle` |
| `DELETE /api/admin/workers/{name}` | `workers:delete` |
| `GET /api/admin/workers/{name}/files`, `.../files/download` | `files:read` |
| `POST /api/admin/workers/{name}/files` (zip upload; any user version) | `files:write` |
| `POST /api/admin/workers/{name}/files/delete` (batch; per-item errors in the 200 body) | `files:delete` |
| `GET /api/admin/state/export` (state backup zip; waits up to 30 s for in-flight mutations, `503 STATE_BUSY` otherwise; a mutation during the export gets `409 STATE_EXPORT_IN_PROGRESS`) | root key only, no permission |

Keys also carry scopes: `namespaces` (default `["*"]`) and `workers` (exact
name or suffix glob such as `p-abc*`, default `["*"]`). A non-root key
outside its scope gets `403 FORBIDDEN` on install and `404 NOT_FOUND` on
list/delete/promote/enable/disable and the file routes. Writes on the core
apps `cpanel` and `webide` are root only, whatever the permissions and the
scope: `403 CORE_REQUIRES_ROOT`.

An optional `hosts` list says which hosts the key may give to an app that does
not own them yet: an exact host, `*.example.com` (any subdomain, never
`example.com` itself) or `*`. Without the field, only a key with
`workers: ["*"]` may bring a new host; an empty list allows none. An app always
keeps the hosts it already owns, so a key scoped to it installs new versions
with the same `hosts:` as before. Anything else answers `403 HOST_NOT_ALLOWED`
and writes nothing. The host is free again when the last version that declares
it is deleted: reinstalling then needs a key that may claim it.

A deploy key is created with
`POST /api/admin/keys` (needs `keys:manage`); the raw `egk_` key is returned
once.

## Versions, staged and promote

- **Public versions are immutable as a whole.** Reinstalling the same
  `name@version` answers `409 COLLISION`; `force` on a public version
  answers `409 DEPLOY_PUBLIC_VERSION_IMMUTABLE`. Update by installing a new
  version. File-level edits are the exception: `POST .../files` (upload,
  `files:write`) and `POST .../files/delete` (`files:delete`) mutate files
  of any user version, public included — the version stays the same
  `name@version`, its revision advances. An upload that changes the `name` or
  the `version` in the manifest is refused with
  `400 MANIFEST_IDENTITY_CHANGED`; a delete that would change them keeps the
  files and reports the same code for those paths.
- **`force`** replaces an existing **internal** draft version only, and only
  with `x-edger-expected-revision` (REST) / `expectedRevision` (MCP)
  matching the installed revision — the compare-and-swap; a stale revision
  answers `409 DEPLOY_REVISION_STALE`.
- **Staged install.** `?staged=true` (REST) or `"staged": true` (MCP) on a
  `public` worker: the new version is installed and enabled, but `/<name>/`
  keeps serving the current default until you promote.
- **Promote.** `POST $EDGER_URL/api/admin/workers/<name>/promote?version=X`
  (MCP: `edger.promote_worker` with `name` and `version`). Only existing
  public versions are eligible.
- **Older versions are disabled automatically.** When the default changes (a
  promote, or an install that becomes the default), only the new default and
  the version that was the default right before stay enabled. The others are
  disabled, not deleted: their pinned URLs `/<name>@<version>/` stop
  answering, and so does a `base:` path that only a disabled version declares. The response lists them in `retired`; `retireError` means the
  step failed and nothing was disabled, while the promote or install stands.
  Staged versions, internal drafts, versions bundled in the image and versions
  with weight in the routing policy are kept.
  The operator can turn this off with `EDGER_AUTO_DISABLE_OLD_VERSIONS=off`.
- **Old versions are deleted (0.7.0).** After the same change, the disabled
  versions that are not among the 5 newest of the app leave the disk, files only,
  and the response lists them in `removing`. The operator sets the number with
  `EDGER_KEEP_VERSIONS` (`0` keeps all), and `keepVersions` in the manifest
  decides for the app. Keep the packages you may need to publish again.
- **Rollback.** The previous default is still enabled: promote it. For an
  older, disabled version, first
  `POST $EDGER_URL/api/admin/workers/<name>/enable?version=X`
  (`workers:toggle`; MCP: `edger.enable_worker`), check
  `/<name>@X/`, then promote it.
- **What answers `/<name>/` (unversioned URL):** the promoted version, if it
  is still an enabled public non-staged version; otherwise the highest semver
  among enabled public non-staged versions (the literal `latest` wins only
  when no version parses as semver). Keep `version` a SemVer (or `latest`):
  the field is a free string, but when no version is promoted, resolving
  `/<name>/` parses every candidate version, and a non-SemVer candidate
  fails the route with `PARSE_ERROR` (HTTP 400) instead of picking another.
  Version-pinned URLs `/<name>@<version>/` serve that exact version, staged
  included.
- **Delete.** `DELETE /api/admin/workers/<name>?version=X` (one version) or
  `DELETE /api/admin/workers/<name>` (all versions of the name). MCP:
  `edger.delete_worker` with `version`, or with `allVersions: true` — exactly
  one of the two, never both. Over HTTP, `?purge=true` (without `version`) also
  deletes the data of the app on workerd (root only) and its secrets
  (`secrets:write`); it refuses before anything leaves, and the answer says
  what stayed. Deleting a bundled or overlay version is
  refused with `409 CORE_WORKER_IMMUTABLE`.

## Behind a prefix

When the runtime sits behind a prefix-stripping proxy, set `$EDGER_URL` to
the public base including the prefix — for example
`EDGER_URL=https://<host>/apps`. The proxy strips `/apps` and forwards
`X-Forwarded-Prefix: /apps`, so the control plane (`/api/admin/...`,
`/api/mcp`) and the published app (`/<name>/`) both work through that URL,
and the injected `<base href>` keeps the prefix (see
[spa-contract.md](spa-contract.md)).
