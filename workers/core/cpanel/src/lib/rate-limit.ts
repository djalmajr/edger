import type { KeyRateLimit } from "./api";

export const MAX_KEY_RATE = 60_000;

/** What the two fields of a form say; blank is not zero. */
export type RateLimitText = { burst: string; perMinute: string };

export const NO_RATE_LIMIT: RateLimitText = { burst: "", perMinute: "" };

export function rateLimitText(limit: KeyRateLimit | null | undefined): RateLimitText {
  return limit
    ? { burst: String(limit.burst), perMinute: String(limit.perMinute) }
    : NO_RATE_LIMIT;
}

function rate(text: string) {
  const value = Number(text.trim());
  return /^\d+$/.test(text.trim()) && value >= 1 && value <= MAX_KEY_RATE ? value : undefined;
}

/**
 * The limit of the form: `null` with both fields blank, `undefined` when it
 * cannot be sent. Without a burst, it is the same as in a minute.
 */
export function readRateLimit({ burst, perMinute }: RateLimitText): KeyRateLimit | null | undefined {
  if (!burst.trim() && !perMinute.trim()) return null;
  const each = rate(perMinute);
  const together = burst.trim() ? rate(burst) : each;
  return each && together ? { burst: together, perMinute: each } : undefined;
}

export function sameRateLimit(
  a: KeyRateLimit | null | undefined,
  b: KeyRateLimit | null | undefined,
) {
  return a?.burst === b?.burst && a?.perMinute === b?.perMinute;
}
