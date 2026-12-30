// The external programs of the real tests, as links in one folder: the sources
// `runtime`, `sqld`, `wasm` and `workerd` of coverage.config.json name them in
// `requires`, so a group without its programs is absent and not a failure.
//
//   node tools/coverage/external-tools.mjs
//
// It makes a link for each variable below that is set, and removes the others.
import { existsSync, mkdirSync, realpathSync, rmSync, statSync, symlinkSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

export const FOLDER = "target/coverage-tools"
export const TOOLS = ["EDGER_DENO_BIN", "EDGER_BAO_BIN", "EDGER_SQLD_BIN", "EDGER_WORKERD_BIN", "EDGER_GO_WASM_FIXTURE", "EDGER_GO_WASM_SSE_FIXTURE", "EDGER_GO_WASM_CRUD_FIXTURE", "EDGER_GO_WASM_FULLSTACK_ZIP"]

/** The variables of the links that exist, each one with the real file. */
export function linkedTools(folder = FOLDER) {
  return Object.fromEntries(TOOLS.filter((name) => existsSync(join(folder, name))).map((name) => [name, realpathSync(join(folder, name))]))
}

export function linkTools(env, folder = FOLDER) {
  mkdirSync(folder, { recursive: true })
  for (const name of TOOLS) {
    if (env[name] && !statSync(env[name], { throwIfNoEntry: false })?.isFile()) throw new Error(`${name} does not name a file`)
  }
  for (const name of TOOLS) {
    rmSync(join(folder, name), { force: true })
    if (env[name]) symlinkSync(realpathSync(env[name]), join(folder, name))
  }
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  linkTools(process.env)
  const linked = linkedTools()
  for (const name of TOOLS) console.log(`${name in linked ? "linked" : "absent"}  ${name}`)
}
