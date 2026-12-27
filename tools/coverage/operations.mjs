// The surface `operation` of coverage.config.json: the routes of the Admin API,
// read from the code of its router, and the uses that the measured server wrote.
//
//   node tools/coverage/operations.mjs     prints the list, as JSON
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const SOURCE = "crates/edger-orchestrator/src"
const METHODS = { get: "GET", post: "POST", put: "PUT", patch: "PATCH", delete: "DELETE", any: "ANY" }
// The other calls of the router. None of them declares a route.
const OTHER_CALLS = ["new", "layer", "route_layer", "max", "map_response", "from_fn", "from_fn_with_state", "clone"]

// What decides the answer of each group of routes, besides admin_api.rs. The
// first pattern that takes a route wins, and a route that none takes is an error.
const AREAS = [
  [/\/workers\/\{name\}\/secrets/, ["app_secrets.rs", "app_secrets_file.rs"]],
  [/\/workers\/\{name\}\/database/, ["sqld_provision.rs", "sqld_registry.rs", "sqld_backup.rs", "sqld_admin.rs"]],
  [/\/workers\/\{name\}\/files/, ["version_dir.rs", "deploy.rs", "manifest_loader.rs"]],
  [/\/workers\/\{name\}\/(?:invoke|health-check)/, ["pipeline.rs"]],
  [/\/workers(?:\/|$)|\/catalog$|\/routing-policy$/, ["deploy.rs", "manifest_loader.rs", "manifest_index_stub.rs", "routing_policy.rs"]],
  [/\/observability\//, ["observability.rs"]],
  [/\/cron\//, ["cron.rs"]],
  [/\/state\/export$/, ["app_secrets.rs", "leadership.rs"]],
  [/\/(?:keys|users|sessions?|login|login-options|logout|me|settings)(?:\/|$)/, ["auth.rs", "console_auth.rs", "sqlite_store.rs"]],
]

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
export function itemsOf(source) {
  return operationsOf(source).map((id) => {
    const area = AREAS.find(([pattern]) => pattern.test(id.split(" ")[1]))
    if (area === undefined) throw new Error(`${id} is in no area of operations.mjs`)
    return { id, files: ["admin_api.rs", ...area[1]].map((file) => `${SOURCE}/${file}`) }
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

export const readOperations = (root = ".") => readFileSync(join(root, SOURCE, "admin_api.rs"), "utf8")

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) console.log(JSON.stringify(itemsOf(readOperations()), null, 2))
