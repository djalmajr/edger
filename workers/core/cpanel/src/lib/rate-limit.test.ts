import { describe, expect, it } from "vitest";

import { rateLimitText, readRateLimit, sameRateLimit } from "./rate-limit";

describe("readRateLimit", () => {
  it("reads both numbers, and a minute alone as its own burst", () => {
    expect(readRateLimit({ burst: "10", perMinute: " 60 " })).toEqual({ burst: 10, perMinute: 60 });
    expect(readRateLimit({ burst: "", perMinute: "60" })).toEqual({ burst: 60, perMinute: 60 });
    expect(readRateLimit(rateLimitText({ burst: 3, perMinute: 1 }))).toEqual({ burst: 3, perMinute: 1 });
  });

  it("tells no limit from one that cannot be sent", () => {
    expect(readRateLimit(rateLimitText(null))).toBeNull();
    expect(readRateLimit({ burst: " ", perMinute: "" })).toBeNull();
    for (const [perMinute, burst] of [["", "5"], ["0", ""], ["60001", ""], ["1.5", ""], ["-1", ""], ["1e3", ""], ["60", "0"], ["x", ""]]) {
      expect(readRateLimit({ burst: burst!, perMinute: perMinute! })).toBeUndefined();
    }
  });
});

describe("sameRateLimit", () => {
  it("takes absent and null for the same", () => {
    expect(sameRateLimit(undefined, null)).toBe(true);
    expect(sameRateLimit({ burst: 1, perMinute: 1 }, null)).toBe(false);
    expect(sameRateLimit({ burst: 1, perMinute: 1 }, { burst: 2, perMinute: 1 })).toBe(false);
    expect(sameRateLimit({ burst: 1, perMinute: 1 }, { burst: 1, perMinute: 1 })).toBe(true);
  });
});
