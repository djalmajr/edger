// The Namespaces and Workers fields of the forms of users and keys. The rule
// of an entry is the one of the server (`edger-core` `scopes.rs`).

export type ScopeKind = "namespaces" | "workers";

export type ScopeProblem =
  | { problem: "required" }
  | { entry: string; problem: "invalid" }
  | { problem: "uncovered" };

export const csv = (value: string) =>
  value
    .split(",")
    .map((entry) => entry.trim())
    .filter(Boolean);

// One segment of the address of an app: `@` begins a version there.
const NAME = String.raw`[^\s\p{Cc}/@*?#%"<>[\]\\^\x60{|}]+`;
const ENTRY: Record<ScopeKind, RegExp> = {
  namespaces: new RegExp(`^(?:\\*|@${NAME})$`, "u"),
  workers: new RegExp(
    `^(?:\\*|(?:@${NAME}/)?${NAME}\\*?|@(?:${NAME}/?)?\\*)$`,
    "u",
  ),
};

// `caller` has the entries of who edits, or null when it may grant any: like
// the server, each entry has to be literally in it. `kept` has the ones that
// the account already had, which an edit may send back.
export function scopeProblem(
  kind: ScopeKind,
  value: string,
  caller: string[] | null,
  kept: string[] = [],
): ScopeProblem | null {
  const entries = csv(value);
  if (entries.length === 0) return { problem: "required" };
  const entry = entries.find(
    (candidate) => !kept.includes(candidate) && !ENTRY[kind].test(candidate),
  );
  if (entry !== undefined) return { entry, problem: "invalid" };
  if (
    caller &&
    !caller.includes("*") &&
    entries.some((candidate) => !caller.includes(candidate))
  )
    return { problem: "uncovered" };
  return null;
}
