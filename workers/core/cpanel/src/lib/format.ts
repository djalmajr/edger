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
