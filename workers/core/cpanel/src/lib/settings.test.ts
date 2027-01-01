import { describe, expect, it } from "vitest";

import { limitDurationWords, putBackOnAir, scheduleInWords } from "./settings";
import type { DeploymentRow, Worker } from "./api";

function words(schedule: string): unknown {
  return scheduleInWords(schedule);
}

describe("scheduleInWords", () => {
  it("says `@every` intervals in the largest whole unit", () => {
    expect(words("@every 30s")).toEqual({
      count: 30,
      one: "appSettings.tasks.everySecond",
      other: "appSettings.tasks.everySeconds",
    });
    expect(words("@every 45")).toEqual({
      count: 45,
      one: "appSettings.tasks.everySecond",
      other: "appSettings.tasks.everySeconds",
    });
    expect(words("@every 5m")).toEqual({
      count: 5,
      one: "appSettings.tasks.everyMinute",
      other: "appSettings.tasks.everyMinutes",
    });
    expect(words("@every 2h")).toEqual({
      count: 2,
      one: "appSettings.tasks.everyHour",
      other: "appSettings.tasks.everyHours",
    });
    // Whole minutes said as minutes, not seconds; whole hours as hours.
    expect(words("@every 120s")).toEqual({
      count: 2,
      one: "appSettings.tasks.everyMinute",
      other: "appSettings.tasks.everyMinutes",
    });
    expect(words("@every 90m")).toEqual({
      count: 90,
      one: "appSettings.tasks.everyMinute",
      other: "appSettings.tasks.everyMinutes",
    });
  });

  it("keeps raw an `@every` the words could not say exactly", () => {
    expect(words("@every 1500ms")).toBeNull(); // under a second of whole ms
    expect(words("@every 0")).toBeNull();
    expect(words("@every 90x")).toBeNull();
    expect(words("@every")).toBeNull();
    expect(words("@daily")).toBeNull(); // not parsed by this file
  });

  it("says a daily time", () => {
    expect(words("0 5 * * *")).toEqual({
      key: "appSettings.tasks.everyDayAt",
      vars: { time: "05:00" },
    });
    expect(words("  15   23  *  *  * ")).toEqual({
      key: "appSettings.tasks.everyDayAt",
      vars: { time: "23:15" },
    });
  });

  it("says one day of the week, by number or by name", () => {
    expect(words("30 6 * * 1")).toEqual({
      key: "appSettings.tasks.everyMonday",
      vars: { time: "06:30" },
    });
    expect(words("0 0 * * 0")).toEqual({
      key: "appSettings.tasks.everySunday",
      vars: { time: "00:00" },
    });
    expect(words("0 12 * * 7")).toEqual({
      key: "appSettings.tasks.everySunday",
      vars: { time: "12:00" },
    });
    expect(words("0 8 * * SAT")).toEqual({
      key: "appSettings.tasks.everySaturday",
      vars: { time: "08:00" },
    });
    expect(words("0 9 * * 1-5")).toEqual({
      key: "appSettings.tasks.everyWeekday",
      vars: { time: "09:00" },
    });
  });

  it("says the plain minute forms", () => {
    expect(words("*/15 * * * *")).toEqual({
      count: 15,
      one: "appSettings.tasks.everyMinute",
      other: "appSettings.tasks.everyMinutes",
    });
    expect(words("7 * * * *")).toEqual({
      key: "appSettings.tasks.everyHourAt",
      vars: { minute: "7" },
    });
  });

  it("keeps raw what is not one of the certain forms", () => {
    expect(words("0 5 * * 1,3")).toBeNull(); // a set of days
    expect(words("0 5 1 * *")).toBeNull(); // a day of the month
    expect(words("*/15 9-17 * * *")).toBeNull(); // a stepped hour
    expect(words("0 5 * * */2")).toBeNull();
    expect(words("5,35 * * * *")).toBeNull();
    // The count starts again at each hour: 0, 7, … 56 and then 0.
    expect(words("*/7 * * * *")).toBeNull();
    expect(words("*/45 * * * *")).toBeNull();
    expect(words("0 25 * * *")).toBeNull(); // out of range
    expect(words("61 0 * * *")).toBeNull();
    expect(words("* * * *")).toBeNull(); // four fields
    expect(words("@every 1s 1s")).toBeNull();
    expect(words("0 5 * * MON-FRI")).toBeNull(); // a range by name
  });

  it("says a max visit time in words", () => {
    expect(limitDurationWords(30_000)).toEqual({
      count: 30,
      one: "appSettings.seconds",
      other: "appSettings.secondsOther",
    });
    expect(limitDurationWords(120_000)).toEqual({
      count: 2,
      one: "appSettings.minutes",
      other: "appSettings.minutesOther",
    });
    expect(limitDurationWords(1_500)).toBeNull();
    expect(limitDurationWords(0)).toBeNull();
  });
});

function row(partial: Partial<DeploymentRow>): DeploymentRow {
  return {
    action: "switched",
    actor: { kind: "root", name: "root" },
    at: "2027-01-01T10:00:00Z",
    default: null,
    id: 1,
    installed: true,
    previousDefault: null,
    version: "1.0.0",
    via: "console",
    ...partial,
  };
}

function worker(version: string, extra: Partial<Worker> = {}): Worker {
  return {
    kind: "fetch",
    name: "shop",
    origin: "user",
    status: "enabled",
    version,
    ...extra,
  };
}

describe("putBackOnAir", () => {
  it("names the version the app went off from", () => {
    expect(
      putBackOnAir(
        [
          row({ default: null, id: 3, previousDefault: "1.0.0" }),
          row({ default: "1.0.0", id: 2, previousDefault: "0.9.0" }),
        ],
        [worker("0.9.0"), worker("1.0.0")],
      ),
    ).toBe("1.0.0");
  });

  it("skips a switch whose version left and takes the older one", () => {
    expect(
      putBackOnAir(
        [
          row({ default: null, id: 5, previousDefault: "2.0.0" }),
          row({ default: null, id: 4, previousDefault: "1.0.0" }),
        ],
        [worker("1.0.0")],
      ),
    ).toBe("1.0.0");
  });

  it("ignores rows that are not a whole-app switch off", () => {
    expect(
      putBackOnAir(
        [
          row({ action: "published", default: null, previousDefault: "1.0.0" }),
          row({ default: "1.0.0", previousDefault: "0.9.0", version: "1.0.0" }),
        ],
        [worker("0.9.0"), worker("1.0.0")],
      ),
    ).toBe("1.0.0"); // the newest installable, not a row
  });

  it("falls back to the newest installable version", () => {
    expect(putBackOnAir([], [worker("0.9.0"), worker("1.0.0"), worker("0.9.5")])).toBe(
      "1.0.0",
    );
    expect(
      putBackOnAir([], [worker("2.0.0", { staged: true }), worker("1.0.0")]),
    ).toBe("1.0.0");
    expect(
      putBackOnAir([], [worker("2.0.0", { visibility: "internal" }), worker("1.0.0")]),
    ).toBe("1.0.0");
    expect(
      putBackOnAir([], [worker("1.0.0", { origin: "core" })]),
    ).toBeNull();
    expect(putBackOnAir([], [])).toBeNull();
  });
});
