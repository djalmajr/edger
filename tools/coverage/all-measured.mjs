// Refuses a run where a source was skipped. Elsewhere a group without its
// program is only absent; the weekly job installs every program, so there a
// `SKIP` is a program that stopped reaching its source.
//
//   node tools/coverage/coverage.mjs run --json > run.json
//   node tools/coverage/all-measured.mjs run.json
import { readFileSync } from "node:fs"
import { pathToFileURL } from "node:url"
import { loadConfig } from "./config.mjs"

/** One line for each source that `run --json` did not measure. `names` are the ones it had to. */
export function notMeasured({ sources }, names) {
  const found = new Map(sources.map((source) => [source.source, source]))
  return names.flatMap((name) => {
    const source = found.get(name)
    if (source === undefined) return [`${name}: it is not in the result of the run`]
    if (source.state === "measured") return []
    return [`${name}: ${source.state}: ${[...source.problems, ...source.warnings].join("; ")}`]
  })
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const names = [...loadConfig().sources.values()].filter((source) => source.command !== null).map((source) => source.name)
  const problems = notMeasured(JSON.parse(readFileSync(process.argv[2], "utf8")), names)
  for (const problem of problems) console.error(`FAIL ${problem}`)
  if (problems.length === 0) console.log(`measured: ${names.join(", ")}`)
  process.exitCode = problems.length === 0 ? 0 : 1
}
