// The summary of a measurement, in Markdown: the numbers, what was not measured
// and what no test used, the riskier parts first. Commit it in coverage-records/.
//
//   node tools/coverage/summary.mjs > coverage-records/summary.md
import { pathToFileURL } from "node:url"
import { loadConfig } from "./config.mjs"
import { buildReport } from "./report.mjs"

// What a defect in the code would cost. The first pattern that takes a file, or
// the path of an operation, wins; the last one takes the rest.
export const RISKS = [
  ["Access and secrets", /^crates.*(?:console_auth|(?:^|\/)auth\.rs|oidc|principal|security|app_secrets|egress|guard_env|key_?hosts)|\/api\/admin\/(?:keys|users|sessions?|login|logout|me)\b|\/secrets\b|tenant_identity|\/api\/admin\/settings/],
  ["Data and state of the apps", /sqld|sqlite|managed_database|leadership|handover|state_file|routing_policy|routing-policy|state\/export|\/database\b|workerd\/data/],
  ["Deploy and versions", /deploy|manifest|version_dir|precompress|\/api\/admin\/workers/],
  ["Execution of the apps", /edger-isolation|edger-worker|pipeline|sse_|cron|\/bin\//],
  ["Console", /^workers\//],
  ["The rest", /(?:)/],
]
const riskOf = (text) => RISKS.find(([, pattern]) => pattern.test(text))[0]

const minute = (when) => (when ? `${when.slice(0, 16).replace("T", " ")} UTC` : "never")
const cell = ({ hit, total }, partial) => (hit === null ? "not measured" : total === 0 ? "-" : `${hit} of ${total}${partial ? "" : ` (${(Math.floor((hit / total) * 1000) / 10).toFixed(1)}%)`}`)
const row = (cells) => `| ${cells.join(" | ")} |`

export function summaryOf(result) {
  const { commit, uncommitted } = Object.values(result.roots)[0]
  const dates = result.sources.map((source) => source.measuredAt).filter(Boolean).sort()
  const out = [
    "# Measured coverage",
    "",
    "Written by `node tools/coverage/summary.mjs`; do not edit it. What the numbers mean, and what they do not prove: `planning/edger/docs/coverage.md`.",
    "",
    `Commit \`${commit?.slice(0, 12) ?? "none"}\`${uncommitted > 0 ? `, with ${uncommitted} files not committed` : ""}. Measured from ${minute(dates[0])} to ${minute(dates.at(-1))}.`,
  ]
  const notes = [...result.errors.map(({ file, message }) => `${file}: ${message}`), ...result.warnings]
  if (notes.length > 0) out.push("", "What the report warns about:", "", ...notes.map((note) => `- ${note}`))
  for (const section of Object.values(result.total)) {
    if (Object.keys(section.sources).length === 0) continue
    // The LCOV of Rust has no branches.
    const kinds = section.kinds.filter((kind) => (section.sum[kind]?.total ?? 0) > 0)
    const partial = section.filesNotMeasured > 0
    out.push("", `## ${section.title}`, "", row(["Source", "Measured", ...kinds, ...kinds.map((kind) => `only it: ${kind}`)]), row(Array(2 + 2 * kinds.length).fill("---")))
    for (const [name, source] of Object.entries(section.sources)) out.push(row([`\`${name}\``, minute(source.measuredAt), ...kinds.map((kind) => cell(source.numbers[kind], partial)), ...kinds.map((kind) => String(source.only[kind] ?? "-"))]))
    out.push(row(["**all**", "", ...kinds.map((kind) => `**${cell(section.sum[kind], partial)}**`), ...kinds.map(() => "")]))
    if (partial) out.push("", `${section.filesNotMeasured} files have no data and are in no total.`)
  }
  out.push("", "## Not measured", "", ...result.notMeasured.map(({ what, reason, items }) => `- ${what}, ${items.length > 3 ? `${items.length} files` : items.map((item) => `\`${item}\``).join(", ")}: ${reason}.`))
  const { surfaces, functions } = result.missing
  const unused = surfaces.filter((item) => !item.used)
  const never = functions.filter(({ name }) => !/^\{closure\}$|^\(/.test(name))
  out.push("", "## Never used", "", `${unused.length} operations and ${never.length} functions with a name, and ${functions.length - never.length} without one.`)
  for (const [risk] of RISKS) {
    const lines = [
      ...unused.filter(({ id }) => riskOf(id) === risk).map(({ id }) => `- operation \`${id}\``),
      ...never.filter(({ file }) => riskOf(file) === risk).map(({ file, line, name }) => `- \`${file}:${line}\` ${name}`),
    ]
    if (lines.length > 0) out.push("", `### ${risk} (${lines.length})`, "", ...lines)
  }
  const outcomes = surfaces.filter((item) => item.used)
  if (outcomes.length > 0) out.push("", "## Operations that never ended in some way", "", ...outcomes.map(({ id, outcomes: missing }) => `- \`${id}\`: never ${missing.join(", never ")}`))
  return `${out.join("\n")}\n`
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) process.stdout.write(summaryOf(buildReport(loadConfig(), { missing: true })))
