// The join of the recorded rows into what the Deployments screen draws
// (EDG-221), kept out of the component so the rules are testable as they are:
// one line per version, newest publication first, rows of another action never
// drawing a line of their own.
import { fill } from "./i18n";
import { compareSemver, type DeploymentRow } from "./api";

/** One line of the History card. */
export type HistoryLine = {
  /** The newest `published` row of the version: note, time and author. */
  entry?: DeploymentRow;
  /** Whether the version is still in the installation. */
  installed: boolean;
  /** Installed, and its publication is from before the history began. */
  unrecorded: boolean;
  version: string;
};

/**
 * One line for each version that is not the live one, newest publication
 * first (the row id is the order the server recorded). A version removed and
 * published again gets one line, of its newest publication, and the rows of
 * two pages join by version.
 *
 * An installed version always has a line, or nobody could go back to it: one
 * published before the history began may have rows of another action only, so
 * it is not in `unrecorded`. Those lines come last, newest version first, and
 * only say "before the history" when no older page can have the publication.
 */
export function historyLines(options: {
  /** Whether the oldest row is among `rows`. */
  complete: boolean;
  /** The versions that the installation has. */
  installed: readonly string[];
  /** The version answering the visits; it has no line of its own. */
  live?: string | null;
  rows: readonly DeploymentRow[];
  unrecorded?: readonly string[];
}): HistoryLine[] {
  const published = new Map<string, DeploymentRow>();
  for (const row of options.rows) {
    if (row.action !== "published" || row.version === null) continue;
    if (row.version === options.live) continue;
    const known = published.get(row.version);
    if (!known || row.id > known.id) published.set(row.version, row);
  }
  const lines: HistoryLine[] = [...published.values()]
    .sort((left, right) => right.id - left.id)
    .map((entry) => ({
      entry,
      installed: entry.installed,
      unrecorded: false,
      version: entry.version as string,
    }));
  const unrecorded = new Set(options.unrecorded);
  const others = [...new Set([...options.installed, ...unrecorded])]
    .filter((version) => version !== options.live && !published.has(version))
    .sort((left, right) => compareSemver(right, left));
  for (const version of others)
    lines.push({
      installed: true,
      unrecorded: options.complete || unrecorded.has(version),
      version,
    });
  return lines;
}

/** What the newest publication of a version said about it. */
export function versionNote(
  rows: readonly DeploymentRow[],
  version: string | null,
): string | undefined {
  let newest: DeploymentRow | undefined;
  for (const row of rows)
    if (
      row.action === "published" &&
      row.version === version &&
      (!newest || row.id > newest.id)
    )
      newest = row;
  return newest?.note || undefined;
}

/**
 * The row that took `live` into answering: the newest one whose `default` is
 * it and whose `previousDefault` is another version or null — a `published`,
 * a `switched` or an enable that moved the default. It answers when and by
 * whom the live version went live, and names the version to go back to.
 */
export function liveChange(
  rows: readonly DeploymentRow[],
  live?: string | null,
): DeploymentRow | undefined {
  if (!live) return undefined;
  let newest: DeploymentRow | undefined;
  for (const row of rows) {
    if (row.default !== live || row.previousDefault === live) continue;
    if (!newest || row.id > newest.id) newest = row;
  }
  return newest;
}

/**
 * Where the live version could go back to: the `previousDefault` of the row
 * that took it live, when that version is still installed. No row, no
 * previous or a removed package leaves no button.
 */
export function liveBackTo(
  rows: readonly DeploymentRow[],
  live: string | null | undefined,
  installed: ReadonlySet<string>,
): string | undefined {
  const previous = liveChange(rows, live)?.previousDefault;
  return previous !== null && previous !== undefined && installed.has(previous)
    ? previous
    : undefined;
}

/** The translated pieces `byLine` composes, so this stays a pure function. */
export type ByLabels = {
  /** `key {name}`: an API key the reader can name. */
  actorKey: string;
  /** `another key`: a key whose name the server hid from this reader. */
  actorOtherKey: string;
  /** `a user`: a person whose name the server hid from this reader. */
  actorPerson: string;
  api: string;
  /** An old version that left by itself after the change of this person. */
  cleanup: string;
  console: string;
  mcp: string;
  /** `by {name}, {way}`. */
  template: string;
};

/**
 * The author as the history draws it: a named key, "another key" for one the
 * server hid, the person's name, or "a user" for one it hid. Kept out of
 * `byLine` so the list can say "by {name}" without the channel.
 */
export function actorLabel(labels: ByLabels, row: Pick<DeploymentRow, "actor">) {
  return row.actor.kind === "key"
    ? row.actor.name
      ? fill(labels.actorKey, { name: row.actor.name })
      : labels.actorOtherKey
    : row.actor.name ?? labels.actorPerson;
}

/**
 * "by {name}, {way}" of a row, as plain text: names and notes are people's
 * words, never markup. A channel this console does not know shows as it came,
 * as the deploy result does with the answers it does not know.
 */
export function byLine(
  labels: ByLabels,
  row: Pick<DeploymentRow, "actor" | "via">,
): string {
  const way =
    row.via === "console"
      ? labels.console
      : row.via === "mcp"
        ? labels.mcp
        : row.via === "api"
          ? labels.api
          : row.via === "cleanup"
            ? labels.cleanup
            : row.via;
  return fill(labels.template, { name: actorLabel(labels, row), way });
}
