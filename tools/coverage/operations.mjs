// The surface `operation` of coverage.config.json: the routes of the Admin API,
// read from the code of its router, and the uses that the measured server wrote.
//
//   node tools/coverage/operations.mjs     prints the list, as JSON
import { readFileSync, readdirSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const METHODS = { get: "GET", post: "POST", put: "PUT", patch: "PATCH", delete: "DELETE", any: "ANY" }
// The other calls of the router. None of them declares a route.
const OTHER_CALLS = ["new", "layer", "route_layer", "max", "map_response", "from_fn", "from_fn_with_state", "clone"]

// What decides the answers, from the folder `crates`. A name that ends in `/` is a
// folder, with all its sources. When in doubt a file is in the list: a use that
// expires too soon costs one more measurement, and one that stays is a wrong number.
const server = (...names) => names.map((name) => `edger-orchestrator/src/${name}`)

// Every operation: who calls, with which permission, on which app, on the leader
// or not, and how an error becomes an answer (`map_error_status`, `admin_error`).
const EVERY = [
  "edger-core/src/",
  ...server("admin_api.rs", "api_keys.rs", "auth.rs", "console_auth.rs", "leadership.rs", "manifest_index_stub.rs", "oidc.rs", "operational_log.rs", "pipeline.rs", "security.rs", "server.rs", "sqlite_store.rs", "workerd_data.rs"),
]
// Which apps and versions there are, and which one answers.
const VERSIONS = ["edger-isolation/src/version_dir.rs", ...server("app_env.rs", "apps_origin.rs", "deploy.rs", "js_engine.rs", "manifest_loader.rs", "router.rs", "routing_policy.rs")]
// The process of an app: its start, its stop and the visit to it.
const PROCESSES = ["edger-isolation/src/", "edger-worker/src/", ...server("bin/", "egress_database.rs", "egress_guard.rs", "egress_wasm_bridge.rs", "managed_database_config.rs", "managed_database_egress.rs", "managed_database_isolate.rs", "observability.rs", "sqld_provision.rs", "sqld_registry.rs")]
const SECRETS = ["edger-secrets-kv/src/", ...server("app_secret_versions.rs", "app_secrets.rs", "app_secrets_file.rs", "external_secrets.rs", "state_file.rs")]
const WORKERD_DATA = ["edger-isolation/src/workerd/", "edger-worker/src/", ...server("workerd_backup.rs", "workerd_backup/check.rs")]
// The whole path of a request to an app.
const VISIT = server("compression.rs", "conditional.rs", "isolated_origin.rs", "metrics.rs", "rate_limit.rs", "request_host.rs", "service_worker.rs", "shared_origin.rs", "sse_broker.rs", "sse_directive.rs", "tenant_identity.rs", "wire.rs")

// One line for each group of routes, by the path below /api/admin. Each pattern
// says whole paths: a new route is in no line until somebody follows its handler,
// and it is an error until then. So is a route in two lines.
export const AREAS = [
  [/^\/(?:session|login|login-options|logout|me\/password|settings)$/, server("apps_origin.rs", "tenant_identity.rs")],
  [/^\/(?:keys(?:\/\{id\}(?:\/(?:revoke|rotate))?)?|users(?:\/\{id\}(?:\/reset-password)?)?|sessions(?:\/\{id\})?)$/, []],
  [/^\/(?:catalog|workers|routing-policy)$/, VERSIONS],
  [/^\/workers\/(?:install|inspect|rescan|\{name\}\/(?:enable|disable|promote|recycle))$/, [...VERSIONS, ...PROCESSES, ...SECRETS, ...server("old_versions.rs")]],
  [/^\/workers\/cleanup$/, [...VERSIONS, ...PROCESSES, ...server("old_versions.rs", "worker_errors.rs")]],
  // It takes the data, the secrets and the errors of the app with it.
  [/^\/workers\/\{name\}$/, [...VERSIONS, ...PROCESSES, ...SECRETS, ...WORKERD_DATA, ...server("worker_errors.rs")]],
  [/^\/workers\/(?:error-summary|\{name\}\/errors)$/, [...VERSIONS, ...server("worker_errors.rs")]],
  [/^\/workers\/\{name\}\/(?:invoke(?:\/\{\*path\})?|health-check)$/, [...VERSIONS, ...PROCESSES, ...SECRETS, ...VISIT]],
  // A write can start the versions that use the secret again.
  [/^\/workers\/\{name\}\/secrets(?:\/\{secret\}(?:\/(?:reference|restore|rotate))?)?$/, [...VERSIONS, ...PROCESSES, ...SECRETS]],
  [/^\/workers\/\{name\}\/database(?:\/backup)?$/, [...SECRETS, ...server("managed_database_config.rs", "sqld_admin.rs", "sqld_backup.rs", "sqld_managed_config.rs", "sqld_provision.rs", "sqld_registry.rs", "sqld_signer.rs")]],
  [/^\/workers\/\{name\}\/data(?:\/backups?|\/restore)?$/, [...WORKERD_DATA, ...server("observability.rs")]],
  [/^\/workers\/\{name\}\/env(?:\/\{variable\}(?:\/restore)?)?$/, [...VERSIONS, ...PROCESSES]],
  [/^\/workers\/\{name\}\/files(?:\/(?:delete|download))?$/, [...VERSIONS, ...PROCESSES]],
  [/^\/observability\/(?:events(?:\/stream)?|series)$/, server("observability.rs")],
  [/^\/observability\/output$/, server("observability.rs", "saved_output.rs")],
  [/^\/observability\/access$/, server("access_stats.rs")],
  [/^\/workers\/\{name\}\/deployments$/, [...VERSIONS, ...server("deployments.rs")]],
  [/^\/deployments$/, [...VERSIONS, ...server("deployments.rs")]],
  [/^\/cron\/jobs$/, [...VERSIONS, ...server("cron.rs", "cron_expression.rs")]],
  [/^\/state\/export$/, [...VERSIONS, ...SECRETS, ...server("state_export.rs")]],
]

/** The files of a list, with each folder turned into its sources. A file that is only tests decides nothing. */
export function sourcesOf(names, root = ".") {
  const files = names.flatMap((name) => {
    const path = `crates/${name}`
    if (!name.endsWith("/")) return [path]
    const inside = readdirSync(join(root, path), { recursive: true }).map((file) => `${path}${file.replaceAll("\\", "/")}`)
    return inside.filter((file) => /\.(?:rs|js|mjs)$/.test(file) && !/_tests\.rs$/.test(file))
  })
  return [...new Set(files)].sort()
}

const callsIn = (code) => [...code.matchAll(/(\w+)\s*\(/g)].map(([, name]) => name)

/** `["GET /api/admin/session", ...]`. A route declared in a way not known here is an error, and not a shorter list. */
export function operationsOf(source) {
  const whole = source.split("pub fn router(")[1]?.split("\n}\n")[0]
  if (whole === undefined) throw new Error("there is no `pub fn router(`")
  const body = whole.slice(whole.indexOf("{") + 1).split("\n").filter((line) => !line.trimStart().startsWith("//")).join("\n")
  const [before, ...declarations] = body.split(".route(")
  const strange = callsIn(before).find((call) => !OTHER_CALLS.includes(call))
  if (strange !== undefined) throw new Error(`unknown call before the routes: ${strange}`)
  const out = []
  for (const declaration of declarations) {
    const [, path, rest] = /^\s*"([^"]*)"([\s\S]*)$/.exec(declaration) ?? []
    if (path === undefined) throw new Error(`a route without a literal path: ${declaration.trim().slice(0, 60)}`)
    const methods = []
    for (const call of callsIn(rest)) {
      if (Object.hasOwn(METHODS, call)) methods.push(METHODS[call])
      else if (!OTHER_CALLS.includes(call)) throw new Error(`${path}: unknown call ${call}`)
    }
    if (methods.length === 0) throw new Error(`${path}: no method`)
    out.push(...methods.map((method) => `${method} ${path}`))
  }
  if (out.length === 0) throw new Error("the router has no route")
  return out
}

/** The items of the surface, with the files that decide what each one does. */
export function itemsOf(source, areas = AREAS) {
  return operationsOf(source).map((id) => {
    const path = id.split(" ")[1].replace(/^\/api\/admin/, "")
    const found = areas.filter(([pattern]) => pattern.test(path))
    if (found.length !== 1) throw new Error(`${id} is in ${found.length === 0 ? "no area" : `${found.length} areas`} of operations.mjs: follow its handler, and put it in one, with the files that decide its answer`)
    return { id, files: sourcesOf([...EVERY, ...found[0][1]]) }
  })
}

/**
 * The uses in the lines `<method> <route> <status>` of the measured server, one
 * JSON line for each operation and status. `HEAD` runs the handler of `GET`, and
 * a route of `any` has one item. A method that the route does not have is no use,
 * whoever answered: the router with 405, or a layer above it. An unknown route is an error.
 */
export function usesOf(lines, operations) {
  const known = new Set(operations)
  const routes = new Set(operations.map((operation) => operation.split(" ")[1]))
  const uses = new Set()
  for (const line of lines) {
    const [, method, path, status] = /^([A-Z]+) (\/\S*) (\d{3})$/.exec(line) ?? []
    if (status === undefined) throw new Error(`a line of the operations cannot be read: ${JSON.stringify(line)}`)
    if (!routes.has(path)) throw new Error(`the server answered ${path}, which is not in the list of the operations`)
    const id = [`${method} ${path}`, ...(method === "HEAD" ? [`GET ${path}`] : []), `ANY ${path}`].find((candidate) => known.has(candidate))
    if (id !== undefined) uses.add(JSON.stringify({ surface: "operation", id, outcome: status }))
  }
  return [...uses].sort()
}

export const readOperations = (root = ".") => readFileSync(join(root, "crates/edger-orchestrator/src/admin_api.rs"), "utf8")

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) console.log(JSON.stringify(itemsOf(readOperations()), null, 2))
