# Measured coverage

Written by `node tools/coverage/summary.mjs`; do not edit it. What the numbers mean, and what they do not prove: `planning/edger/docs/coverage.md`.

Commit `79002e6c0230`, with 69 files not committed. Measured from 2026-12-27 21:25 UTC to 2026-12-27 23:05 UTC.

What the report warns about:

- console: run 20261227T230537Z-jfF7Cm, of 2026-12-27 23:05: 1 page(s) of one process closed without counters: the numbers are lower than what ran

## operations of the Admin API

| Source | Measured | used | outcomes | only it: used | only it: outcomes |
| --- | --- | --- | --- | --- | --- |
| `rust` | 2026-12-27 22:19 UTC | 50 of 50 (100.0%) | 136 of 150 (90.6%) | 19 | 89 |
| `runtime` | 2026-12-27 21:25 UTC | 9 of 50 (18.0%) | 11 of 150 (7.3%) | 0 | 0 |
| `sqld` | 2026-12-27 21:55 UTC | 6 of 50 (12.0%) | 10 of 150 (6.6%) | 0 | 0 |
| `wasm` | 2026-12-27 21:59 UTC | 4 of 50 (8.0%) | 5 of 150 (3.3%) | 0 | 0 |
| `workerd` | 2026-12-27 21:41 UTC | 12 of 50 (24.0%) | 13 of 150 (8.6%) | 0 | 0 |
| `console` | 2026-12-27 23:05 UTC | 22 of 50 (44.0%) | 33 of 150 (22.0%) | 0 | 0 |
| **all** |  | **50 of 50 (100.0%)** | **136 of 150 (90.6%)** |  |  |

## server (Rust)

| Source | Measured | functions | lines | only it: functions | only it: lines |
| --- | --- | --- | --- | --- | --- |
| `rust` | 2026-12-27 22:19 UTC | 4558 of 5318 (85.7%) | 38161 of 43284 (88.1%) | 1362 | 11530 |
| `runtime` | 2026-12-27 21:25 UTC | 2118 of 5318 (39.8%) | 17605 of 43284 (40.6%) | 6 | 165 |
| `sqld` | 2026-12-27 21:55 UTC | 1932 of 5318 (36.3%) | 16056 of 43284 (37.0%) | 1 | 54 |
| `wasm` | 2026-12-27 21:59 UTC | 1658 of 5318 (31.1%) | 13383 of 43284 (30.9%) | 0 | 1 |
| `workerd` | 2026-12-27 21:41 UTC | 2115 of 5318 (39.7%) | 16747 of 43284 (38.6%) | 208 | 1385 |
| `console` | 2026-12-27 23:05 UTC | 1534 of 5318 (28.8%) | 11619 of 43284 (26.8%) | 0 | 1 |
| **all** |  | **4785 of 5318 (89.9%)** | **39846 of 43284 (92.0%)** |  |  |

## console (TypeScript)

| Source | Measured | functions | lines | branches | only it: functions | only it: lines | only it: branches |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `console` | 2026-12-27 23:05 UTC | 398 of 734 (54.2%) | 1081 of 1861 (58.0%) | 1024 of 1999 (51.2%) | 398 | 1081 | 1024 |
| **all** |  | **398 of 734 (54.2%)** | **1081 of 1861 (58.0%)** | **1024 of 1999 (51.2%)** |  |  |  |

## Not measured

- WebIDE (TypeScript), 14 files: the owner of the project left the WebIDE out of this measurement; its journeys still run in the CI job Browser tests.
- server (Rust), 6 files: it only declares modules, types or traits: it has no function to run.
- environments, `macos-and-windows`: the measurement runs on Linux: the code built only for another system is in no total and in no list of what never ran.
- environments, `feature-otel`: no source turns the feature `otel` on, so its code is not built here; the CI job Optional OTLP integration tests it.
- environments, `real-name-resolution`: the tests of the egress guard bring their own resolver: a real one needs the network, and an address outside this machine.
- environments, `large-database-tests`: the tests in EXCLUDED of scripts/real-tests.sh write about 1 GiB each or are measurements of time, and are run by hand.
- environments, `console-unit-tests`: the unit tests of the console run in a simulated page and are not a source: the platform `console` has only what the browser tests ran.
- environments, `shared-ui-kit`: workers/ui is shared by the console and the WebIDE, and has no counters.
- environments, `release-build`: the counters are of a debug build; scripts/image-smoke.sh visits the release one, in the CI job Container image.

## Never used

0 operations and 135 functions with a name, and 734 without one.

### Access and secrets (16)

- `crates/edger-core/src/principal.rs:37` principal_can_access_namespace
- `crates/edger-orchestrator/src/app_secrets.rs:877` lock_err
- `crates/edger-orchestrator/src/auth.rs:38` fmt
- `crates/edger-orchestrator/src/console_auth.rs:578` db_path
- `crates/edger-orchestrator/src/console_auth.rs:1645` db_path
- `crates/edger-orchestrator/src/console_auth.rs:1650` limiter
- `crates/edger-orchestrator/src/egress_database.rs:35` fmt
- `crates/edger-orchestrator/src/egress_guard.rs:272` upstream_error
- `crates/edger-orchestrator/src/egress_guard.rs:377` resolve
- `crates/edger-orchestrator/src/egress_guard.rs:410` fmt
- `crates/edger-orchestrator/src/egress_guard.rs:2256` fmt
- `crates/edger-orchestrator/src/managed_database_egress.rs:67` fmt
- `crates/edger-orchestrator/src/oidc.rs:49` new
- `crates/edger-orchestrator/src/oidc.rs:60` discovery
- `crates/edger-orchestrator/src/oidc.rs:79` jwks
- `crates/edger-orchestrator/src/oidc.rs:119` with_http_source

### Data and state of the apps (30)

- `crates/edger-orchestrator/src/managed_database_config.rs:60` fmt
- `crates/edger-orchestrator/src/routing_policy.rs:612` utf8_width
- `crates/edger-orchestrator/src/sqld_provision.rs:1127` fmt
- `workers/core/cpanel/src/components/routing-policy.tsx:45` RoutingPolicyPanel
- `workers/core/cpanel/src/components/routing-policy.tsx:98` RoutingPolicyEditor
- `workers/core/cpanel/src/components/routing-policy.tsx:191` RoutingPolicyForm
- `workers/core/cpanel/src/components/routing-policy.tsx:232` touch
- `workers/core/cpanel/src/components/routing-policy.tsx:262` requestSave
- `workers/core/cpanel/src/components/routing-policy.tsx:619` EffectivePolicy
- `workers/core/cpanel/src/components/routing-policy.tsx:663` reasonKey
- `workers/core/cpanel/src/components/routing-policy.tsx:678` issueKey
- `workers/core/cpanel/src/components/routing-policy.tsx:693` issueText
- `workers/core/cpanel/src/components/routing-policy.tsx:717` slugIssue
- `workers/core/cpanel/src/components/routing-policy.tsx:725` weightIssue
- `workers/core/cpanel/src/lib/routing-policy.ts:5` appFullName
- `workers/core/cpanel/src/lib/routing-policy.ts:64` isTenantSlug
- `workers/core/cpanel/src/lib/routing-policy.ts:68` parseWeight
- `workers/core/cpanel/src/lib/routing-policy.ts:74` versionExclusion
- `workers/core/cpanel/src/lib/routing-policy.ts:82` routingPolicyBlock
- `workers/core/cpanel/src/lib/routing-policy.ts:93` classifyVersions
- `workers/core/cpanel/src/lib/routing-policy.ts:110` weightRows
- `workers/core/cpanel/src/lib/routing-policy.ts:146` draftFromPolicy
- `workers/core/cpanel/src/lib/routing-policy.ts:163` draftOutcome
- `workers/core/cpanel/src/lib/routing-policy.ts:170` includedWeightSum
- `workers/core/cpanel/src/lib/routing-policy.ts:182` collectIssues
- `workers/core/cpanel/src/lib/routing-policy.ts:223` toPolicy
- `workers/core/cpanel/src/lib/routing-policy.ts:246` parseRoutingPolicy
- `workers/core/cpanel/src/lib/routing-policy.ts:260` routingPolicyFromResponse
- `workers/core/cpanel/src/lib/routing-policy.ts:271` parseTenantAccess
- `workers/core/cpanel/src/lib/routing-policy.ts:285` parseTraffic

### Deploy and versions (7)

- `crates/edger-orchestrator/src/deploy.rs:979` delete_worker
- `crates/edger-orchestrator/src/deploy.rs:1779` run_pending_releases
- `crates/edger-orchestrator/src/deploy.rs:1785` run_pending_releases_with_events
- `crates/edger-orchestrator/src/manifest_index_stub.rs:355` fmt
- `crates/edger-orchestrator/src/manifest_index_stub.rs:1402` enabled_cron_jobs
- `crates/edger-orchestrator/src/manifest_loader.rs:727` restore_persisted_default_version
- `crates/edger-orchestrator/src/manifest_loader.rs:1383` restore_policy_file

### Execution of the apps (29)

- `crates/edger-isolation/src/deno/bundle.rs:115` load_eszip
- `crates/edger-isolation/src/deno/bundle.rs:119` load_precompiled
- `crates/edger-isolation/src/deno/bundle.rs:1458` materialize_fallback_bundle
- `crates/edger-isolation/src/deno/bundle.rs:2419` load_existing_artifact
- `crates/edger-isolation/src/deno/bundle.rs:2474` binary_exists_on_path
- `crates/edger-isolation/src/deno/facade.rs:16` module_loader_registered
- `crates/edger-isolation/src/deno/mod.rs:23` not_impl
- `crates/edger-isolation/src/deno/mod.rs:46` facade
- `crates/edger-isolation/src/deno/mod.rs:50` bundler
- `crates/edger-isolation/src/deno/mod.rs:54` runner
- `crates/edger-isolation/src/error.rs:44` into_core
- `crates/edger-isolation/src/error.rs:57` from
- `crates/edger-isolation/src/limits.rs:146` is_soft
- `crates/edger-isolation/src/limits.rs:236` new
- `crates/edger-isolation/src/memory_guard.rs:217` deref
- `crates/edger-isolation/src/mock.rs:48` with_fail_on_terminate
- `crates/edger-isolation/src/mock.rs:79` default
- `crates/edger-isolation/src/multiproc.rs:385` total_bytes
- `crates/edger-isolation/src/wasm/handler.rs:640` default
- `crates/edger-isolation/src/wasm/http.rs:80` fmt
- `crates/edger-isolation/src/wasm/http.rs:93` fmt
- `crates/edger-isolation/src/wire.rs:52` _core_error_bridge
- `crates/edger-isolation/src/workerd/config.rs:319` expecting
- `crates/edger-isolation/src/workerd/config.rs:335` visit_f64
- `crates/edger-orchestrator/src/bin/edger.rs:1034` configure_tenant_identity
- `crates/edger-orchestrator/src/cron.rs:324` fmt
- `crates/edger-worker/src/metrics.rs:188` identity
- `crates/edger-worker/src/metrics.rs:240` label
- `crates/edger-worker/src/pool.rs:380` new

### Console (36)

- `workers/core/cpanel/src/components/api-keys.tsx:740` copy
- `workers/core/cpanel/src/components/console-sessions.tsx:43` ConsoleSessions
- `workers/core/cpanel/src/components/console-sessions.tsx:63` formatEpoch
- `workers/core/cpanel/src/components/console-sessions.tsx:67` SessionsPanel
- `workers/core/cpanel/src/components/console-users.tsx:109` coversEntries
- `workers/core/cpanel/src/components/console-users.tsx:805` EditUserDialog
- `workers/core/cpanel/src/components/console-users.tsx:945` ResetPasswordDialog
- `workers/core/cpanel/src/components/edit-key-dialog.tsx:23` EditKeyDialog
- `workers/core/cpanel/src/components/password-change.tsx:68` describeChangeError
- `workers/core/cpanel/src/components/password-change.tsx:102` logout
- `workers/core/cpanel/src/components/permission-badges.tsx:11` pack
- `workers/core/cpanel/src/components/permission-badges.tsx:30` chooseLayout
- `workers/core/cpanel/src/components/permission-badges.tsx:52` PermissionBadges
- `workers/core/cpanel/src/lib/api.ts:347` apiDownload
- `workers/core/cpanel/src/lib/api.ts:541` routingPolicyPath
- `workers/core/cpanel/src/lib/api.ts:545` getRoutingPolicy
- `workers/core/cpanel/src/lib/api.ts:554` putRoutingPolicy
- `workers/core/cpanel/src/lib/api.ts:569` deleteRoutingPolicy
- `workers/core/cpanel/src/lib/api.ts:655` login
- `workers/core/cpanel/src/lib/api.ts:820` updateUser
- `workers/core/cpanel/src/lib/api.ts:833` resetUserPassword
- `workers/core/cpanel/src/lib/api.ts:845` deleteUser
- `workers/core/cpanel/src/lib/files.ts:37` deleteDialogText
- `workers/core/cpanel/src/lib/files.ts:61` deletablePaths
- `workers/core/cpanel/src/lib/files.ts:81` deleteEntriesCacheUpdates
- `workers/core/cpanel/src/lib/service-workers.ts:7` removeServiceWorkers
- `workers/core/cpanel/src/main.tsx:293` formatBytes
- `workers/core/cpanel/src/main.tsx:338` PageActions
- `workers/core/cpanel/src/main.tsx:1386` Files
- `workers/core/cpanel/src/main.tsx:1458` showDeletion
- `workers/core/cpanel/src/main.tsx:1471` toggleSelected
- `workers/core/cpanel/src/main.tsx:1479` openBatchDelete
- `workers/core/cpanel/src/main.tsx:1492` pick
- `workers/core/cpanel/src/main.tsx:1498` downloadPath
- `workers/core/cpanel/src/main.tsx:1914` close
- `workers/core/cpanel/src/main.tsx:2553` requireLogin

### The rest (17)

- `crates/edger-core/src/wire.rs:253` fmt
- `crates/edger-mcp/src/control_plane.rs:446` default_invoke_path
- `crates/edger-mcp/src/control_plane.rs:450` default_invoke_method
- `crates/edger-mcp/src/discovery.rs:63` from_env
- `crates/edger-mcp/src/discovery.rs:79` workspace_root
- `crates/edger-mcp/src/main.rs:5` main
- `crates/edger-orchestrator/src/admin_api.rs:1906` fmt
- `crates/edger-orchestrator/src/admin_api.rs:2632` format_versions
- `crates/edger-orchestrator/src/log_writer.rs:90` flush
- `crates/edger-orchestrator/src/log_writer.rs:323` flush
- `crates/edger-orchestrator/src/mcp_http.rs:426` default_invoke_path
- `crates/edger-orchestrator/src/mcp_http.rs:430` default_invoke_method
- `crates/edger-orchestrator/src/mcp_http.rs:434` invoke_worker
- `crates/edger-orchestrator/src/mcp_http.rs:535` observability_events
- `crates/edger-orchestrator/src/metrics.rs:432` as_str
- `crates/edger-orchestrator/src/server.rs:36` from_port
- `crates/edger-orchestrator/src/server.rs:390` live

## Operations that never ended in some way

- `ANY /api/admin/workers/{name}/invoke`: never failed
- `GET /api/admin/catalog`: never failed
- `GET /api/admin/cron/jobs`: never failed
- `GET /api/admin/login-options`: never refused
- `GET /api/admin/observability/events`: never failed
- `GET /api/admin/observability/events/stream`: never failed
- `GET /api/admin/observability/series`: never failed
- `GET /api/admin/routing-policy`: never failed
- `GET /api/admin/settings`: never failed
- `GET /api/admin/workers/error-summary`: never failed
- `GET /api/admin/workers/{name}/errors`: never failed
- `GET /api/admin/workers/{name}/files`: never failed
- `GET /api/admin/workers/{name}/files/download`: never failed
- `POST /api/admin/workers/{name}/health-check`: never failed
