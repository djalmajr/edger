import { readdirSync, readFileSync } from "node:fs";

/** A process, told apart from a later one with the same PID by its start time. */
export type ProcessId = { pid: number; startTime: string };

// `comm` can hold spaces and parentheses, so the fields start after the last ")".
function stat(pid: number): { parent: number; startTime: string; state: string } | undefined {
  try {
    const text = readFileSync(`/proc/${pid}/stat`, "utf8");
    const fields = text.slice(text.lastIndexOf(")") + 2).split(" ");
    return { state: fields[0]!, parent: Number(fields[1]), startTime: fields[19]! };
  } catch {
    return undefined; // It ended between the listing and the read.
  }
}

/** The process that has this PID now. */
export function identify(pid: number): ProcessId | undefined {
  const info = stat(pid);
  return info && { pid, startTime: info.startTime };
}

/** Every live process below `root` in the process tree (Linux). */
export function descendants(root: number): ProcessId[] {
  const children = new Map<number, ProcessId[]>();
  for (const entry of readdirSync("/proc")) {
    if (!/^\d+$/.test(entry)) continue;
    const pid = Number(entry);
    const info = stat(pid);
    if (!info) continue;
    const siblings = children.get(info.parent) ?? [];
    siblings.push({ pid, startTime: info.startTime });
    children.set(info.parent, siblings);
  }
  const found: ProcessId[] = [];
  const queue = [root];
  for (let pid = queue.shift(); pid !== undefined; pid = queue.shift()) {
    for (const child of children.get(pid) ?? []) {
      found.push(child);
      queue.push(child.pid);
    }
  }
  return found;
}

export function isAlive(process: ProcessId): boolean {
  const info = stat(process.pid);
  return info !== undefined && info.startTime === process.startTime && info.state !== "Z";
}

/**
 * The same as `descendants`, but for one process and not for whatever has its
 * PID: a process that ended has none.
 */
export function descendantsOf(process: ProcessId): ProcessId[] {
  const found = descendants(process.pid);
  // Checked after the read: alive now, it was alive while its children were listed.
  return isAlive(process) ? found : [];
}

/**
 * Every live process started with this environment variable. It also finds the
 * ones whose parent ended, which `descendants` cannot see.
 */
export function startedWith(name: string, value: string): ProcessId[] {
  const found: ProcessId[] = [];
  for (const entry of readdirSync("/proc")) {
    if (!/^\d+$/.test(entry)) continue;
    const process = identify(Number(entry));
    if (!process) continue;
    try {
      const variables = readFileSync(`/proc/${entry}/environ`, "utf8").split("\0");
      if (variables.includes(`${name}=${value}`) && isAlive(process)) found.push(process);
    } catch {
      // It ended, or it belongs to another user.
    }
  }
  return found;
}

/** SIGKILL, unless the process ended: its PID can belong to another program now. */
export function end(target: ProcessId): void {
  if (!isAlive(target)) return;
  try {
    process.kill(target.pid, "SIGKILL");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ESRCH") throw error;
  }
}
