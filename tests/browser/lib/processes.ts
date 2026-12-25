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
