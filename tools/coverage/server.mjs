// Collector of the server for the sources of coverage.config.json: builds the
// workspace with counters, runs one part of the tests, and leaves in COVERAGE_DIR
// `product.lcov` and the uses of the Admin API.
//
//   node tools/coverage/server.mjs suite             cargo test --workspace
//   node tools/coverage/server.mjs properties        the package tests/properties
//   node tools/coverage/server.mjs group <name>      scripts/real-tests.sh <name>
//   node tools/coverage/server.mjs run <program...>  a program that starts target/debug/edger
//
// The program `edger` that a test starts counts too, even when the test kills it
// with SIGKILL: with `%c` its counters live in the file, and not in its memory
// until it ends. That needs -runtime-counter-relocation in the build. Each process
// has a file of its own (`%p`), so two of them never write over each other.
//
// It needs cargo-llvm-cov and the component llvm-tools of the toolchain.
import { execFileSync } from "node:child_process"
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { dirname, join, resolve } from "node:path"
import { pathToFileURL } from "node:url"
import { linkedTools } from "./external-tools.mjs"
import { operationsOf, readOperations, usesOf } from "./operations.mjs"
import { ofProduct } from "./rust-lcov.mjs"
import { start } from "./start.mjs"

// The same options as scripts/real-tests.sh, so that all the sources share one build.
const BUILD = ["--config", 'profile.dev.package."*".opt-level=1', "--workspace"]
const PROPERTIES = ["--manifest-path", "tests/properties/Cargo.toml"]
export const RELOCATION = "-C llvm-args=-runtime-counter-relocation"
export const COUNTERS = "%p-%c%m.profraw"
const MB = 1024 * 1024

/** The variables that `cargo llvm-cov show-env --sh` prints. */
export function parseShowEnv(text) {
  return Object.fromEntries(
    text.split("\n").filter((line) => line !== "").map((line) => {
      const [, name, quoted, plain] = /^export (\w+)=(?:'([^']*)'|([^\s'"$`\\]*))$/.exec(line) ?? []
      if (name === undefined) throw new Error(`cargo llvm-cov show-env has a line that cannot be read: ${line.slice(0, 40)}`)
      return [name, quoted ?? plain]
    }),
  )
}

/** The records of the product, tests taken out. An empty one is an error: nothing was counted. */
export function productOf(lcov, read) {
  const records = lcov.split("end_of_record\n").filter((record) => /^SF:.*\/crates\/[^/]+\/src\//m.test(record))
  const product = records.length === 0 ? "" : ofProduct(`${records.join("end_of_record\n")}end_of_record\n`, read)
  if (!/^DA:\d+,[1-9]/m.test(product)) throw new Error("no line of the product ran: the counters are of another build, or the tests started nothing")
  return product
}

/** The files of the counters that one run wrote. None is an error. */
export function profilesIn(folder) {
  const names = readdirSync(folder).filter((name) => name.endsWith(".profraw"))
  if (names.length === 0) throw new Error("no process wrote its counters: the build has none, or LLVM_PROFILE_FILE did not reach it")
  return names.map((name) => join(folder, name))
}

const CRATES = "__CARGO_LLVM_COV_RUSTC_WRAPPER_CRATE_NAMES"

/**
 * What the build of `part` needs. cargo-llvm-cov counts the crates of the package
 * in the current folder only, and a program without counters writes nothing, even
 * when the crates it uses have them: so `properties` needs the names of both.
 */
export function shownEnv(part, show) {
  const shown = show(".")
  if (part !== "properties") return shown
  const names = [shown, show("tests/properties")].map((env) => env[CRATES])
  if (names.includes(undefined)) throw new Error(`cargo llvm-cov show-env has no ${CRATES}: look at how this version chooses what it counts`)
  return { ...shown, [CRATES]: names.join(",") }
}

function measuredEnv(part, profiles) {
  const shown = shownEnv(part, (cwd) => parseShowEnv(execFileSync("cargo", ["llvm-cov", "show-env", "--sh"], { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] })))
  const flags = [process.env.RUSTFLAGS, shown.RUSTFLAGS].filter(Boolean)
  // The counters need no debug information, and with it the build has about 70 GB.
  return { ...process.env, ...shown, ...linkedTools(), CARGO_INCREMENTAL: "0", CARGO_PROFILE_DEV_DEBUG: "0", LLVM_PROFILE_FILE: join(profiles, COUNTERS), RUSTFLAGS: [...new Set([...flags, RELOCATION])].join(" ") }
}

function llvmTools() {
  const bin = join(dirname(execFileSync("rustc", ["--print", "target-libdir"], { encoding: "utf8" }).trim()), "bin")
  if (!existsSync(join(bin, "llvm-profdata"))) throw new Error("the toolchain has no llvm-profdata: rustup component add llvm-tools")
  return (name, args) => execFileSync(join(bin, name), args, { encoding: "utf8", maxBuffer: 512 * MB, stdio: ["ignore", "pipe", "inherit"] })
}

async function main([part, ...args]) {
  const dir = process.env.COVERAGE_DIR && resolve(process.env.COVERAGE_DIR)
  const commands = {
    suite: () => ["cargo", "test", ...BUILD, "--no-fail-fast", ...args],
    properties: () => ["cargo", "test", ...PROPERTIES, "--no-fail-fast", ...args],
    group: () => ["bash", "scripts/real-tests.sh", ...args],
    run: () => args,
  }
  if (!dir || !Object.hasOwn(commands, part) || (!["suite", "properties"].includes(part) && args.length === 0)) {
    console.error("usage: node tools/coverage/coverage.mjs run --only <source>; it starts server.mjs suite | properties | group <name> | run <program...>")
    return 2
  }
  const llvm = llvmTools()
  const operations = operationsOf(readOperations())
  // A build tool with counters would leave them with the ones of the tests.
  const [building, running, listed] = ["building", "running", "build.json"].map((name) => join(dir, name))
  mkdirSync(building)
  mkdirSync(running)
  const list = `exec cargo test "$@" --no-run --message-format=json-render-diagnostics > ${JSON.stringify(listed)}`
  const built = await start(["sh", "-c", list, "sh", ...(part === "properties" ? PROPERTIES : BUILD)], { env: measuredEnv(part, building) })
  if (built !== 0) return built
  const programs = [...new Set(readFileSync(listed, "utf8").split("\n").filter((line) => line.startsWith("{")).map((line) => JSON.parse(line).executable).filter(Boolean))]

  const env = { ...measuredEnv(part, running), REAL_TESTS_OUT: join(dir, "real-tests") }
  const status = await start(commands[part](), { env })

  // A failed test does not take away what the others counted: the run says both.
  const profiles = join(dir, "profiles.txt")
  const merged = join(dir, "merged.profdata")
  writeFileSync(profiles, profilesIn(running).join("\n"))
  llvm("llvm-profdata", ["merge", "--sparse", `--input-files=${profiles}`, "-o", merged])
  const whole = llvm("llvm-cov", ["export", "--format=lcov", `--instr-profile=${merged}`, "--ignore-filename-regex=(/registry/|/rustc/|/rustlib/|/target/)", programs[0], ...programs.slice(1).flatMap((program) => ["--object", program])])
  writeFileSync(join(dir, "product.lcov"), productOf(whole, (file) => readFileSync(file, "utf8")))
  const lines = readdirSync(dir).filter((name) => /^operations-\d+\.log$/.test(name)).flatMap((name) => readFileSync(join(dir, name), "utf8").split("\n").filter((line) => line !== ""))
  writeFileSync(join(dir, "surface-operations.jsonl"), usesOf(lines, operations).map((use) => `${use}\n`).join(""))
  // Hundreds of megabytes, which `run` would keep when a test failed.
  for (const folder of [building, running]) rmSync(folder, { recursive: true, force: true })
  rmSync(merged)
  return status
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) process.exitCode = await main(process.argv.slice(2))
