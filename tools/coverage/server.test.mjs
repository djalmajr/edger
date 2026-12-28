// The collector of the server, without the workspace:
//
//   node --test tools/coverage/server.test.mjs
//
// The last tests build a small Rust program with counters. They need rustc and
// the component llvm-tools, and are skipped without them.
import assert from "node:assert/strict"
import { execFileSync, spawn, spawnSync } from "node:child_process"
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { basename, dirname, join } from "node:path"
import { test } from "node:test"
import { loadConfig } from "./config.mjs"
import { notMeasured } from "./all-measured.mjs"
import { linkTools, linkedTools } from "./external-tools.mjs"
import { platformFiles, readDisk, readSurfaces } from "./measure.mjs"
import { runSource } from "./run.mjs"
import { testLines } from "./rust-lcov.mjs"
import { COUNTERS, RELOCATION, parseShowEnv, productOf, profilesIn, shownEnv } from "./server.mjs"

function inFolder(work) {
  const dir = mkdtempSync(join(tmpdir(), "edger-coverage-"))
  const clean = () => rmSync(dir, { recursive: true, force: true })
  try {
    const result = work(dir)
    if (result instanceof Promise) return result.finally(clean)
    clean()
    return result
  } catch (error) {
    clean()
    throw error
  }
}

const SOURCE = "fn product() {\n    a();\n}\n#[cfg(test)]\nmod tests {\n    fn b() {}\n}\n"
const record = (file, ran) => `SF:${file}\nFN:1,product\nFN:6,b\nFNDA:${ran},product\nFNDA:1,b\nDA:1,${ran}\nDA:2,${ran}\nDA:6,1\nend_of_record\n`

test("the programs of the property tests are counted, and not only the crates they use", () => {
  const name = "__CARGO_LLVM_COV_RUSTC_WRAPPER_CRATE_NAMES"
  const show = (cwd) => ({ RUSTC_WRAPPER: cwd, [name]: cwd === "." ? "edger_core" : "grants" })
  assert.deepEqual(shownEnv("properties", show), { RUSTC_WRAPPER: ".", [name]: "edger_core,grants" })
  assert.deepEqual(shownEnv("suite", show), show("."))
  assert.throws(() => shownEnv("properties", () => ({})), /CRATE_NAMES/)
})

test("counts the product, and neither its tests nor other code", () => {
  const lcov = record("/w/crates/a/src/lib.rs", 3) + record("/w/crates/a/tests/a.rs", 3) + record("/home/registry/b/src/lib.rs", 3)
  assert.equal(productOf(lcov, () => SOURCE), "SF:/w/crates/a/src/lib.rs\nFN:1,product\nFNDA:3,product\nDA:1,3\nDA:2,3\nend_of_record\n")
})

test("a measurement where only the tests ran, or nothing, is an error", () => {
  assert.throws(() => productOf(record("/w/crates/a/src/lib.rs", 0), () => SOURCE), /no line of the product ran/)
  assert.throws(() => productOf(record("/w/crates/a/tests/a.rs", 3), () => SOURCE), /no line of the product ran/)
  assert.throws(() => productOf("", () => SOURCE), /no line of the product ran/)
})

test("a run where no process left its counters is an error", () =>
  inFolder((dir) => {
    writeFileSync(join(dir, "other.txt"), "")
    assert.throws(() => profilesIn(dir), /no process wrote its counters/)
    writeFileSync(join(dir, "1-2.profraw"), "")
    assert.deepEqual(profilesIn(dir), [join(dir, "1-2.profraw")])
  }))

test("reads the variables of cargo llvm-cov, and refuses a line it does not know", () => {
  assert.deepEqual(parseShowEnv("export A='x y'\nexport B=1\n"), { A: "x y", B: "1" })
  for (const line of ["export A='x'\\''y'", "A=1", "export A=$(x)"]) assert.throws(() => parseShowEnv(line), /cannot be read/)
})

test("the program that is not set loses its link", () =>
  inFolder((dir) => {
    const folder = join(dir, "tools")
    const program = join(dir, "deno")
    writeFileSync(program, "")
    linkTools({ EDGER_DENO_BIN: program, EDGER_SQLD_BIN: program }, folder)
    assert.deepEqual(Object.keys(linkedTools(folder)), ["EDGER_DENO_BIN", "EDGER_SQLD_BIN"])
    linkTools({ EDGER_DENO_BIN: program }, folder)
    assert.deepEqual(linkedTools(folder), { EDGER_DENO_BIN: program })
    assert.throws(() => linkTools({ EDGER_DENO_BIN: join(dir, "gone") }, folder), /does not name a file/)
    assert.deepEqual(linkedTools(folder), { EDGER_DENO_BIN: program })
  }))

// ---- the configuration of the project ----

const config = loadConfig()
const disk = readDisk(config)
const product = platformFiles(config, disk)

test("a file that only the tests build is in no total, and every other one is", () => {
  const sources = [...disk.files.get("app")].filter((path) => /^crates\/[^/]+\/src\/.*\.rs$/.test(path))
  const onlyTests = new Set()
  for (const path of sources) {
    const text = readFileSync(path, "utf8")
    const lines = text.split("\n")
    for (const [first, last] of testLines(text)) {
      const item = lines.slice(first - 1, last).join("\n")
      const name = /\bmod\s+(\w+)\s*;/.exec(item)?.[1]
      if (name === undefined) continue
      const place = /#\[path\s*=\s*"([^"]+)"\]/.exec(item)?.[1] ?? `${name}.rs`
      onlyTests.add(join(dirname(path), place))
    }
  }
  assert.ok(onlyTests.size > 3)
  for (const path of sources) assert.equal(product.has(`app:${path}`), !onlyTests.has(path), path)
})

test("the hooks of the tests and the record of this measurement are in no total", () => {
  const taken = (path) => {
    const lines = readFileSync(path, "utf8").split("\n")
    return testLines(lines.join("\n")).flatMap(([first, last]) => lines.slice(first - 1, last)).join("\n")
  }
  const pool = taken("crates/edger-worker/src/pool.rs")
  assert.match(pool, /fn hold_section_if_armed/)
  assert.doesNotMatch(pool, /pub fn recycle_worker\b/)
  const admin = taken("crates/edger-orchestrator/src/admin_api.rs")
  assert.match(admin, /fn record\(operation/)
  assert.match(admin, /measured::operation\(&request\)/)
  assert.doesNotMatch(admin, /one_request\(next\.run/)
})

test("each outcome has its own name", () => {
  const { outcomes } = config.surfaces.get("operation")
  const nameOf = (status) => outcomes.filter((outcome) => outcome.test(status)).map((outcome) => outcome.name)
  for (const [status, name] of [["200", "ok"], ["201", "ok"], ["304", "ok"], ["400", "refused"], ["401", "refused"], ["403", "refused"], ["404", "refused"], ["409", "refused"], ["500", "failed"], ["503", "failed"]]) assert.deepEqual(nameOf(status), [name], status)
})

/** A run of one source with another command, whose data goes to a folder of the test. */
const runWith = (dir, name, script) => {
  // Below the project, because the tool refuses to write anywhere else.
  const source = { ...config.sources.get(name), requires: [], command: ["node", "-e", script, "--"] }
  return runSource({ ...config, data: join(config.data, `test-${basename(dir)}`) }, source, { quiet: true }).finally(() => rmSync(join(config.data, `test-${basename(dir)}`), { recursive: true, force: true }))
}

test("a source that collected nothing is a failure, and a zero is not a measurement", () =>
  inFolder(async (dir) => {
    const empty = await runWith(dir, "rust", "")
    assert.match(empty.problems.join("\n"), /collected nothing of server \(Rust\)/)
    assert.match(empty.problems.join("\n"), /recorded nothing of operations/)
    const file = join(process.cwd(), "crates/edger-core/src/principal.rs")
    const write = (ran) => `const fs = require("node:fs"); const d = process.env.COVERAGE_DIR; fs.writeFileSync(d + "/product.lcov", "SF:${file}\\nDA:1,${ran}\\nend_of_record\\n"); fs.writeFileSync(d + "/surface-operations.jsonl", JSON.stringify({ surface: "operation", id: "GET /api/admin/session", outcome: "403" }))`
    assert.match((await runWith(dir, "rust", write(0))).problems.join("\n"), /every counter .* is zero/)
    const good = await runWith(dir, "rust", write(1))
    assert.deepEqual(good.problems, [])
    assert.match(JSON.stringify(good.run.surfaces), /"refused"/)
    assert.doesNotMatch(JSON.stringify(good.run.surfaces), /"ok"/)
  }))

test("a group without its program is absent, and not a failure", async () => {
  const source = { ...config.sources.get("sqld"), requires: ["target/coverage-tools/NOT_THERE"] }
  assert.equal(source.optional, true)
  await assert.rejects(runSource(config, source, { quiet: true }), { constructor: (await import("./run.mjs")).AbsentError })
})

test("the weekly job refuses a source that was skipped, and only it does", () => {
  const measured = (source) => ({ source, state: "measured", problems: [], warnings: ["a page was lost"] })
  const skipped = { source: "sqld", state: "absent", problems: [], warnings: ["EDGER_SQLD_BIN is not here"] }
  assert.deepEqual(notMeasured({ sources: [measured("rust"), measured("sqld")] }, ["rust", "sqld"]), [])
  assert.deepEqual(notMeasured({ sources: [measured("rust"), skipped] }, ["rust", "sqld"]), ["sqld: absent: EDGER_SQLD_BIN is not here"])
  assert.deepEqual(notMeasured({ sources: [measured("rust")] }, ["rust", "sqld"]), ["sqld: it is not in the result of the run"])

  // The same check as the job runs it, over every source of the configuration.
  inFolder((dir) => {
    const file = join(dir, "run.json")
    const check = (sources) => {
      writeFileSync(file, JSON.stringify({ sources }))
      return spawnSync("node", ["tools/coverage/all-measured.mjs", file], { encoding: "utf8" })
    }
    const all = [...config.sources.keys()].map(measured)
    assert.equal(check(all).status, 0)
    const refused = check(all.map((source) => (source.source === "sqld" ? skipped : source)))
    assert.equal(refused.status, 1)
    assert.match(refused.stderr, /^FAIL sqld: absent/)
  })
  const steps = readFileSync(".github/workflows/coverage.yml", "utf8")
  assert.match(steps, /run: node tools\/coverage\/coverage\.mjs run --json >"\$RUNNER_TEMP\/run\.json"\n[\s\S]*run: node tools\/coverage\/all-measured\.mjs "\$RUNNER_TEMP\/run\.json"\n/)
})

test("each group asks for the programs that scripts/real-tests.sh asks for", () => {
  const block = /^TOOLS='\n([\s\S]*?)^'/m.exec(readFileSync("scripts/real-tests.sh", "utf8"))[1]
  const wanted = (group) => ["EDGER_DENO_BIN", ...block.split("\n").map((line) => line.split(/\s+/)).filter(([name]) => name === group).map(([, tool]) => tool)]
  assert.equal(config.sources.get("rust").optional, false)
  for (const group of ["runtime", "sqld", "wasm", "workerd"]) assert.equal(config.sources.get(group).optional, true, group)
  for (const group of ["runtime", "sqld", "wasm", "workerd"]) assert.deepEqual(config.sources.get(group).requires.map((path) => basename(path)).sort(), wanted(group).sort(), group)
})

test("the operations of the list are all in the configuration's surface", () => {
  assert.ok(readSurfaces(config, disk, product, ["operation"]).get("operation").items.size > 40)
})

// ---- a real program with counters ----

const llvm = () => {
  try {
    const bin = join(dirname(execFileSync("rustc", ["--print", "target-libdir"], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim()), "bin")
    return existsSync(join(bin, "llvm-cov")) ? bin : null
  } catch {
    return null
  }
}
const bin = llvm()

const PROGRAM = "fn before_the_kill() -> u32 {\n    std::hint::black_box(7)\n}\nfn never() -> u32 {\n    std::hint::black_box(8)\n}\nfn main() {\n    if std::env::args().count() > 9 {\n        never();\n    }\n    println!(\"{}\", before_the_kill());\n    std::thread::sleep(std::time::Duration::from_secs(60));\n}\n"

/** Starts the program twice, kills both with SIGKILL, and returns what the counters say. */
async function afterKill(dir, pattern) {
  const program = join(dir, "program")
  const counters = join(dir, `counters-${pattern.replace(/\W/g, "")}`)
  mkdirSync(counters)
  for (let n = 0; n < 2; n += 1) {
    const child = spawn(program, { env: { LLVM_PROFILE_FILE: join(counters, pattern) }, stdio: ["ignore", "pipe", "ignore"] })
    const ended = new Promise((done) => child.on("exit", (_, signal) => done(signal)))
    await new Promise((done) => child.stdout.once("data", done))
    child.kill("SIGKILL")
    assert.equal(await ended, "SIGKILL")
  }
  const files = readdirSync(counters).filter((name) => name.endsWith(".profraw")).map((name) => join(counters, name))
  if (files.length === 0) return { files, counts: {} }
  const merged = join(counters, "all.profdata")
  try {
    execFileSync(join(bin, "llvm-profdata"), ["merge", "--sparse", ...files, "-o", merged], { stdio: "pipe" })
  } catch {
    return { files, counts: {} } // An empty file: the process ended before it wrote anything.
  }
  const lcov = execFileSync(join(bin, "llvm-cov"), ["export", "--format=lcov", `--instr-profile=${merged}`, program], { encoding: "utf8" })
  return { files, counts: Object.fromEntries([...lcov.matchAll(/^FNDA:(\d+),.*?(before_the_kill|never)/gm)].map(([, count, name]) => [name, Number(count)])) }
}

test("a process killed with SIGKILL counts, each one in its own file", { skip: bin === null && "no rustc with llvm-tools" }, () =>
  inFolder(async (dir) => {
    writeFileSync(join(dir, "program.rs"), PROGRAM)
    execFileSync("rustc", ["-C", "instrument-coverage", ...RELOCATION.split(" "), "-o", join(dir, "program"), join(dir, "program.rs")], { env: { ...process.env, LLVM_PROFILE_FILE: join(dir, "rustc-%p.profraw") }, stdio: "pipe" })
    const measured = await afterKill(dir, COUNTERS)
    assert.equal(measured.files.length, 2)
    assert.deepEqual(measured.counts, { before_the_kill: 2, never: 0 })
    // The control: without `%c` the counters end with the process.
    assert.deepEqual((await afterKill(dir, "%p-%m.profraw")).counts, {})
  }))

test("the summary puts what was never used in its risk, and keeps the warnings", async () => {
  const { summaryOf } = await import("./summary.mjs")
  const text = summaryOf({
    roots: { app: { commit: "0123456789abcdef", uncommitted: 0 } },
    sources: [{ measuredAt: "2026-01-02T03:04:05Z" }],
    errors: [],
    warnings: ["a page was lost"],
    total: { a: { title: "server", kinds: ["lines"], filesNotMeasured: 0, sources: { rust: { measuredAt: "2026-01-02T03:04:05Z", numbers: { lines: { hit: 1, total: 3 } }, only: { lines: 1 } } }, sum: { lines: { hit: 1, total: 3 } } } },
    notMeasured: [{ what: "environments", reason: "why", items: ["x"] }],
    missing: {
      surfaces: [{ id: "DELETE /api/admin/keys/{id}", used: false, outcomes: ["ok"] }, { id: "GET /api/admin/workers", used: true, outcomes: ["failed"] }],
      functions: [{ file: "crates/a/src/deploy.rs", line: 3, name: "install" }, { file: "crates/a/src/deploy.rs", line: 4, name: "{closure}" }],
    },
  })
  assert.match(text, /- a page was lost/)
  assert.match(text, /\| `rust` \| 2026-01-02 03:04 UTC \| 1 of 3 \(33\.3%\) \| 1 \|/)
  assert.match(text, /1 operations and 1 functions with a name, and 1 without one/)
  assert.match(text, /### Access and secrets \(1\)\n\n- operation `DELETE \/api\/admin\/keys\/\{id\}`\n\n### Deploy and versions \(1\)\n\n- `crates\/a\/src\/deploy\.rs:3` install\n/)
  assert.match(text, /- `GET \/api\/admin\/workers`: never failed/)
})

test("the counters of a page before and after a reload add up, and two builds do not mix", async () => {
  const { addCounters } = await import("../../tests/browser/measured/reload-hook.mjs")
  const page = (hash, n) => ({ "a.ts": { hash, s: { 0: n }, f: { 0: 0 }, b: { 0: [n, 1] } } })
  assert.deepEqual(addCounters(addCounters({}, page("x", 2)), page("x", 3)), { "a.ts": { hash: "x", s: { 0: 5 }, f: { 0: 0 }, b: { 0: [5, 2] } } })
  assert.throws(() => addCounters(addCounters({}, page("x", 2)), page("y", 3)), /two builds/)
})
