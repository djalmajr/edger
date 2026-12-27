// Starts a program for a collector. When the collector is stopped, everything the
// program started stops too: cargo and the test runner have programs of their own.
import { spawn } from "node:child_process"

let child = null
let stopped = false
for (const signal of ["SIGINT", "SIGTERM"])
  process.on(signal, () => {
    stopped = true
    if (child === null) process.exit(143)
    process.kill(-child.pid, signal)
  })

/** Waits for the end and returns the exit code. A stopped collector ends here. */
export async function start([program, ...args], options = {}) {
  const code = await new Promise((done, fail) => {
    // A group of its own, with one number for all that it starts.
    child = spawn(program, args, { stdio: "inherit", ...options, detached: true })
    child.on("error", fail)
    child.on("exit", (status) => done(status ?? 143))
  })
  child = null
  if (stopped) process.exit(code || 143)
  return code
}
