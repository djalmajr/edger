//   node --test tools/coverage/operations.test.mjs
import assert from "node:assert/strict"
import { existsSync } from "node:fs"
import { test } from "node:test"
import { AREAS, itemsOf, operationsOf, readOperations, sourcesOf, usesOf } from "./operations.mjs"

const router = (routes) => `pub fn router(state: S) -> R {\n    Router::new()\n        ${routes}\n}\n\nfn after() {}\n`

test("lists each method of each route, and not the layers", () => {
  const source = router('.route("/a/{id}", get(read).put(write).layer(DefaultBodyLimit::max(1)))\n        // .route("/old", get(read))\n        .route(\n            "/b/{*path}",\n            any(call),\n        )')
  assert.deepEqual(operationsOf(source), ["GET /a/{id}", "PUT /a/{id}", "ANY /b/{*path}"])
})

for (const route of [
  '.route("/a", on(MethodFilter::POST, write))',
  '.route("/a", get(read).on(MethodFilter::POST, write))',
  '.route("/a", methods)',
  ".route(PATH, post(write))",
  '.route_service("/a", write)',
  ".merge(other())",
  '.route("/a", get(read)).nest("/b", other)',
])
  test(`a route declared in an unknown way is an error: ${route}`, () => assert.throws(() => operationsOf(router(route))))

test("the router of the product can be read, and each route has its files", () => {
  const items = itemsOf(readOperations())
  const ids = items.map(({ id }) => id)
  assert.equal(new Set(ids).size, ids.length)
  for (const id of ["GET /api/admin/session", "DELETE /api/admin/workers/{name}", "ANY /api/admin/workers/{name}/invoke/{*path}", "PUT /api/admin/workers/{name}/database"]) assert.ok(ids.includes(id), id)
  assert.ok(items.every(({ files }) => files.length > 1))
})

test("each file of the areas exists, and no area is left without a route", () => {
  for (const { id, files } of itemsOf(readOperations())) for (const file of files) assert.ok(existsSync(file), `${id}: ${file}`)
  const paths = operationsOf(readOperations()).map((id) => id.split(" ")[1].replace("/api/admin", ""))
  for (const [pattern, names] of AREAS) {
    assert.ok(paths.some((path) => pattern.test(path)), String(pattern))
    assert.equal(sourcesOf(names).every((file) => existsSync(file)), true, String(pattern))
  }
})

test("each operation of the router is in exactly one area", () => {
  for (const id of operationsOf(readOperations())) {
    const path = id.split(" ")[1].replace("/api/admin", "")
    assert.equal(AREAS.filter(([pattern]) => pattern.test(path)).length, 1, id)
  }
})

for (const path of ["/new-thing", "/workers/{name}/new-thing", "/workers/new-thing", "/workers/{name}/data/new-thing", "/keys/{id}/new-thing", "/state/new-thing"])
  test(`a new route is an error that says its name: ${path}`, () => {
    assert.throws(() => itemsOf(router(`.route("/api/admin/session", get(a)).route("/api/admin${path}", post(b))`)), new RegExp(`POST /api/admin${path.replace(/[{}]/g, "\\$&")} is in no area`))
  })

test("a route in two areas is an error", () => {
  assert.throws(() => itemsOf(router('.route("/api/admin/session", get(a))'), [[/session/, []], [/^\/s/, []]]), /GET \/api\/admin\/session is in 2 areas/)
})

// What each handler calls, read from admin_api.rs, and not from the areas.
const DECIDES = {
  "DELETE /workers/{name}/data": ["workerd_data", "workerd_backup", "workerd_backup/check", "observability"],
  "POST /workers/{name}/data/backup": ["workerd_data", "workerd_backup", "workerd_backup/check", "observability"],
  "GET /workers/{name}/data/backups": ["workerd_data", "workerd_backup"],
  "POST /workers/{name}/data/restore": ["workerd_data", "workerd_backup", "workerd_backup/check", "observability"],
  "GET /state/export": ["state_export", "api_keys", "app_secrets", "app_secrets_file", "manifest_loader", "deploy"],
  "GET /keys": ["api_keys"],
  "POST /keys": ["api_keys", "security"],
  "POST /keys/{id}/revoke": ["api_keys"],
  "POST /keys/{id}/rotate": ["api_keys", "security"],
  "PATCH /keys/{id}": ["api_keys"],
  "DELETE /keys/{id}": ["api_keys"],
  "GET /workers/{name}/errors": ["worker_errors", "manifest_index_stub"],
  "GET /workers/error-summary": ["worker_errors", "manifest_index_stub"],
  "DELETE /workers/{name}": ["deploy", "worker_errors", "workerd_data", "workerd_backup"],
  "POST /workers/install": ["deploy", "manifest_loader", "js_engine", "observability"],
  "POST /workers/inspect": ["deploy", "manifest_loader", "js_engine", "observability"],
  "POST /workers/{name}/enable": ["manifest_loader", "workerd_data", "observability"],
  "POST /workers/{name}/health-check": ["observability", "bin/edger", "bin/edger/managed_database_boot"],
  "ANY /workers/{name}/invoke": ["pipeline", "wire", "service_worker", "rate_limit"],
  "GET /workers/{name}/database": ["sqld_provision", "sqld_registry"],
  "PUT /workers/{name}/database": ["managed_database_config", "sqld_provision", "sqld_registry", "sqld_admin", "sqld_signer", "app_secrets"],
  "POST /workers/{name}/database/backup": ["sqld_backup"],
  "PUT /workers/{name}/secrets/{secret}": ["app_secrets", "app_secrets_file", "observability"],
  "POST /workers/{name}/files": ["deploy", "manifest_loader"],
  "GET /observability/events": ["observability", "operational_log"],
  "GET /observability/series": ["observability"],
  "GET /observability/events/stream": ["observability"],
  "GET /observability/output": ["observability", "saved_output"],
  "GET /observability/access": ["access_stats"],
  "GET /cron/jobs": ["cron", "cron_expression", "manifest_index_stub"],
  "GET /login-options": ["oidc", "auth", "console_auth"],
  "POST /login": ["console_auth", "sqlite_store"],
  "GET /session": ["auth", "apps_origin", "server"],
  "GET /settings": ["console_auth", "server"],
  "PUT /routing-policy": ["routing_policy", "manifest_loader"],
}
const items = new Map(itemsOf(readOperations()).map(({ id, files }) => [id, files]))

for (const [operation, modules] of Object.entries(DECIDES))
  test(`expires when what decides it changes: ${operation}`, () => {
    const files = items.get(operation.replace(" ", " /api/admin"))
    for (const module of modules) assert.ok(files.includes(`crates/edger-orchestrator/src/${module}.rs`), module)
  })

test("the operations that reach a process expire with the code of the engines", () => {
  for (const [operation, file] of [
    ["DELETE /workers/{name}/data", "crates/edger-isolation/src/workerd/data.rs"],
    ["POST /workers/{name}/data/backup", "crates/edger-isolation/src/workerd/still.rs"],
    ["POST /workers/{name}/data/restore", "crates/edger-isolation/src/workerd/still.rs"],
    ["ANY /workers/{name}/invoke/{*path}", "crates/edger-isolation/src/multiproc_harness.mjs"],
    ["POST /workers/{name}/recycle", "crates/edger-worker/src/pool.rs"],
    ["POST /workers/install", "crates/edger-isolation/src/version_dir.rs"],
    ["POST /workers/{name}/files", "crates/edger-isolation/src/version_dir.rs"],
  ]) assert.ok(items.get(operation.replace(" ", " /api/admin")).includes(file), `${operation}: ${file}`)
})

test("a change elsewhere does not expire everything", () => {
  assert.ok(!items.get("GET /api/admin/keys").includes("crates/edger-orchestrator/src/workerd_backup.rs"))
  assert.ok(!items.get("GET /api/admin/workers").includes("crates/edger-worker/src/pool.rs"))
})

const LIST = ["GET /a", "POST /a", "ANY /call"]
const uses = (...lines) => usesOf(lines, LIST).map((line) => JSON.parse(line))

test("keeps the status as it was, so a refusal is not a success", () => {
  assert.deepEqual(uses("GET /a 200", "GET /a 403", "GET /a 403", "GET /a 503"), [
    { surface: "operation", id: "GET /a", outcome: "200" },
    { surface: "operation", id: "GET /a", outcome: "403" },
    { surface: "operation", id: "GET /a", outcome: "503" },
  ])
})

test("HEAD is the GET of the route, and any method is the one item of `any`", () => {
  assert.deepEqual(uses("HEAD /a 200", "PATCH /call 201").map(({ id }) => id), ["ANY /call", "GET /a"])
})

test("a method that the route does not have is no use, and the next line still counts", () => {
  assert.deepEqual(uses("DELETE /a 405", "PUT /a 503", "POST /a 201"), [{ surface: "operation", id: "POST /a", outcome: "201" }])
})

test("a use outside the list, or a line that is not one, is an error", () => {
  assert.throws(() => uses("GET /b 200"), /not in the list/)
  assert.throws(() => uses("GET /a 200 more"), /cannot be read/)
})
