// Number formats shared by the statistic screens. The exact value and its
// abbreviation are two renderings of one number: the card shows the
// abbreviation and keeps the exact value for its tooltip.
export function formatBytes(bytes: number, locale?: string) {
  if (!bytes) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const formatted = new Intl.NumberFormat(locale, {
    maximumFractionDigits: unit === 0 ? 0 : 1,
    minimumFractionDigits: unit === 0 ? 0 : 1,
  }).format(value);
  return `${formatted} ${units[unit]}`;
}

export function formatCount(locale: string | undefined, count: number) {
  return new Intl.NumberFormat(locale).format(count);
}

/** The abbreviated form of a large count: 1234 → "1.2K" (en-US). */
export function formatCompact(locale: string | undefined, count: number) {
  return new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: 1,
  }).format(count);
}

// Local calendar day, as the console reads days: the word "today" only for
// the day the person is living now, "yesterday" only for the one before it.
function dayKey(date: Date): string {
  return `${date.getFullYear()}-${date.getMonth()}-${date.getDate()}`;
}

/**
 * A moment in the console's locale, with the day as a word when the day is
 * today or yesterday: "today, 09:12", "29/12, 18:40". The words come from the
 * caller because they are screen text; the full moment goes to the
 * `formatFull` the line keeps in its tooltip.
 */
export function formatWhen(
  locale: string | undefined,
  at: string | number,
  words: { today: string; tomorrow?: string; yesterday: string },
): string {
  const date = new Date(at);
  const time = new Intl.DateTimeFormat(locale, {
    hour: "2-digit",
    minute: "2-digit",
  }).format(date);
  const now = new Date();
  const yesterday = new Date(now);
  yesterday.setDate(now.getDate() - 1);
  if (dayKey(date) === dayKey(now)) return `${words.today}, ${time}`;
  if (dayKey(date) === dayKey(yesterday)) return `${words.yesterday}, ${time}`;
  const tomorrow = new Date(now);
  tomorrow.setDate(now.getDate() + 1);
  if (words.tomorrow && dayKey(date) === dayKey(tomorrow))
    return `${words.tomorrow}, ${time}`;
  const day = new Intl.DateTimeFormat(locale, {
    ...(date.getFullYear() === now.getFullYear()
      ? {}
      : { year: "numeric" }),
    day: "numeric",
    month: "numeric",
  }).format(date);
  return `${day}, ${time}`;
}

/** The whole moment, for the `title` or `aria-label` of a shortened one. */
export function formatFull(locale: string | undefined, at: string | number) {
  return new Intl.DateTimeFormat(locale, {
    dateStyle: "full",
    timeStyle: "medium",
  }).format(new Date(at));
}
