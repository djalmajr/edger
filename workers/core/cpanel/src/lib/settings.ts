// (EDG-221) The pure rules of the Settings tab of an app: the schedule of a
// cron job said in words (only the forms this file is certain about — the
// rest stays raw), the duration of a limit, and the version to put back on
// the air after the whole app went off, read from the deployment history.
import { compareSemver, type DeploymentRow, type Worker } from "./api";
import type { TranslationKey } from "./i18n";

/**
 * A schedule said in words: one key with variables, or a counted form
 * (`count` picks `one` or `other` through `Intl.PluralRules`). Absent means
 * the schedule is not one of the certain forms: show it raw.
 */
export type ScheduleWords =
  | { key: TranslationKey; vars?: Record<string, string> }
  | { count: number; one: TranslationKey; other: TranslationKey };

const WEEKDAY_KEYS: TranslationKey[] = [
  "appSettings.tasks.everySunday",
  "appSettings.tasks.everyMonday",
  "appSettings.tasks.everyTuesday",
  "appSettings.tasks.everyWednesday",
  "appSettings.tasks.everyThursday",
  "appSettings.tasks.everyFriday",
  "appSettings.tasks.everySaturday",
];

const WEEKDAY_NAMES: Record<string, number> = {
  SUN: 0,
  MON: 1,
  TUE: 2,
  WED: 3,
  THU: 4,
  FRI: 5,
  SAT: 6,
};

const EVERY_UNITS: Record<string, number> = {
  ms: 1,
  s: 1_000,
  m: 60_000,
  h: 3_600_000,
};

/**
 * The words of one cron schedule, for the Scheduled tasks card. A form gets
 * words only when they say the same thing the server's parser will do:
 * `@every` with a whole interval, `* * * *` positions in the plain five-field
 * forms this file names. Everything else answers `null`, and the card shows
 * the expression the manifest holds.
 */
export function scheduleInWords(schedule: string): ScheduleWords | null {
  const text = schedule.trim().replace(/\s+/g, " ");
  if (text.startsWith("@every ")) return everyWords(text.slice("@every ".length));
  const parts = text.split(" ");
  if (parts.length !== 5) return null;
  const [minute, hour, dayOfMonth, month, dayOfWeek] = parts;
  // A set day of month or month interacts with the day of week; not certain.
  if (dayOfMonth !== "*" || month !== "*") return null;
  const everyMinute = stepOf(minute);
  if (hour === "*" && dayOfWeek === "*") {
    if (everyMinute !== null)
      return {
        count: everyMinute,
        one: "appSettings.tasks.everyMinute",
        other: "appSettings.tasks.everyMinutes",
      };
    const at = singleOf(minute, 0, 59);
    if (at !== null)
      return {
        key: "appSettings.tasks.everyHourAt",
        vars: { minute: String(at) },
      };
    return null;
  }
  if (hour === "*") return null;
  const atMinute = singleOf(minute, 0, 59);
  const atHour = singleOf(hour, 0, 23);
  if (atMinute === null || atHour === null) return null;
  const time = `${two(atHour)}:${two(atMinute)}`;
  if (dayOfWeek === "*")
    return { key: "appSettings.tasks.everyDayAt", vars: { time } };
  if (dayOfWeek === "1-5")
    return { key: "appSettings.tasks.everyWeekday", vars: { time } };
  const day = weekDayOf(dayOfWeek);
  if (day !== null)
    return { key: WEEKDAY_KEYS[day], vars: { time } };
  return null;
}

/** The interval of `@every`, said in the largest whole unit that fits. */
function everyWords(rest: string): ScheduleWords | null {
  const match = /^(\d+)(ms|s|m|h)?$/.exec(rest);
  if (!match) return null;
  const value = Number(match[1]);
  if (!Number.isSafeInteger(value)) return null;
  const ms = value * EVERY_UNITS[match[2] ?? "s"];
  // The server refuses an interval under a second; show such a raw text.
  if (ms < 1_000) return null;
  if (ms % 3_600_000 === 0)
    return {
      count: ms / 3_600_000,
      one: "appSettings.tasks.everyHour",
      other: "appSettings.tasks.everyHours",
    };
  if (ms % 60_000 === 0)
    return {
      count: ms / 60_000,
      one: "appSettings.tasks.everyMinute",
      other: "appSettings.tasks.everyMinutes",
    };
  if (ms % 1_000 === 0)
    return {
      count: ms / 1_000,
      one: "appSettings.tasks.everySecond",
      other: "appSettings.tasks.everySeconds",
    };
  return null;
}

/** A step field (`asterisk-slash-N`) of the minute field, with a real N. */
function stepOf(text: string): number | null {
  if (!text.startsWith("*/")) return null;
  const step = singleOf(text.slice(2), 1, 59);
  // The count starts again at each hour: `*/7` is not every 7 minutes.
  return step !== null && 60 % step === 0 ? step : null;
}

/** A plain number of the field, inside the range. */
function singleOf(text: string, min: number, max: number): number | null {
  if (!/^\d+$/.test(text)) return null;
  const value = Number(text);
  return value >= min && value <= max ? value : null;
}

/** One day of the week field: a number 0..7 (7 is Sunday) or its name. */
function weekDayOf(text: string): number | null {
  if (/^[0-7]$/.test(text)) return Number(text) % 7;
  const named = WEEKDAY_NAMES[text.toUpperCase()];
  return named === undefined ? null : named;
}

function two(value: number): string {
  return String(value).padStart(2, "0");
}

/**
 * The duration of a version's max visit time, for the General card: the
 * largest whole unit, or the raw milliseconds when nothing whole fits.
 */
export function limitDurationWords(
  timeoutMs: number,
): { count: number; one: TranslationKey; other: TranslationKey } | null {
  if (timeoutMs % 60_000 === 0 && timeoutMs > 0)
    return {
      count: timeoutMs / 60_000,
      one: "appSettings.minutes",
      other: "appSettings.minutesOther",
    };
  if (timeoutMs % 1_000 === 0 && timeoutMs > 0)
    return {
      count: timeoutMs / 1_000,
      one: "appSettings.seconds",
      other: "appSettings.secondsOther",
    };
  return null;
}

/**
 * The version the "put back on the air" button brings back: the one the
 * whole app went off from — the newest `switched` row that left nothing
 * answering (`default: null`) whose `previousDefault` is still installed and
 * could serve — or, when the history says nothing usable, the newest
 * installable version. `rows` arrive newest first, as the history pages them.
 */
export function putBackOnAir(
  rows: DeploymentRow[],
  workers: Worker[],
): string | null {
  const candidates = workers.filter(
    (worker) =>
      worker.origin === "user" &&
      worker.staged !== true &&
      worker.visibility !== "internal",
  );
  for (const row of rows) {
    if (row.action !== "switched" || row.default !== null) continue;
    const from = row.previousDefault;
    if (from && candidates.some((worker) => worker.version === from))
      return from;
  }
  let newest: string | undefined;
  for (const worker of candidates)
    if (newest === undefined || compareSemver(worker.version, newest) > 0)
      newest = worker.version;
  return newest ?? null;
}
