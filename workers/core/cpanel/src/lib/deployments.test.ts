import { describe, expect, it } from "vitest";

import {
  byLine,
  historyLines as join,
  liveBackTo,
  liveChange,
  type ByLabels,
  versionNote,
} from "./deployments";
import type { DeploymentRow } from "./api";

// The join rules of the Deployments screen (EDG-221), tested as they are
// written: one line per publication, the row that took the live version
// live, and the "by" text — all over the parsed rows, never a copy.

const row = (over: Partial<DeploymentRow> & { id: number }): DeploymentRow => ({
  action: "published",
  actor: { kind: "user", name: "ana" },
  at: `2027-01-01T00:0${over.id}:00Z`,
  default: null,
  installed: true,
  note: null,
  previousDefault: null,
  version: "1.0.0",
  via: "console",
  ...over,
});

const labels: ByLabels = {
  actorKey: "key {name}",
  actorOtherKey: "another key",
  actorPerson: "a user",
  api: "API",
  cleanup: "automatic cleanup",
  console: "Console",
  mcp: "MCP",
  template: "by {name}, {way}",
};

// The whole history of an app whose installed versions all have a row.
const historyLines = (options: Partial<Parameters<typeof join>[0]>) =>
  join({ complete: true, installed: [], rows: [], ...options });

describe("historyLines", () => {
  it("gives a line to every installed version, whatever its rows are", () => {
    // Published before the history began, then set as the default and
    // replaced: its only row is a `switched`, so the server does not call it
    // unrecorded, and without a line nobody could go back to it.
    const options = {
      installed: ["1.9.0", "1.10.0", "2.0.0"],
      live: "2.0.0",
      rows: [row({ action: "switched", id: 3, version: "1.9.0" })],
    };
    const lines = historyLines(options);
    expect(lines).toEqual([
      { installed: true, unrecorded: true, version: "1.10.0" },
      { installed: true, unrecorded: true, version: "1.9.0" },
    ]);
    // With an older page to read, its publication may be there.
    expect(
      historyLines({ ...options, complete: false }).map((line) => line.unrecorded),
    ).toEqual([false, false]);
  });

  it("draws one line per version with a publication, newest first", () => {
    const lines = historyLines({
      rows: [
        row({ id: 1, version: "1.0.0" }),
        row({ id: 2, version: "2.0.0" }),
        row({ id: 3, version: "1.0.0" }),
      ],
    });
    expect(lines.map((line) => line.version)).toEqual(["1.0.0", "2.0.0"]);
    // The line carries the NEWEST publication of the version.
    expect(lines[0].entry?.id).toBe(3);
  });

  it("gives one line to a version removed and published again", () => {
    const lines = historyLines({
      rows: [
        row({ action: "removed", id: 1, installed: false, version: "1.0.0" }),
        row({ id: 4, version: "1.0.0" }),
        row({ id: 2, version: "0.9.0" }),
      ],
    });
    expect(lines.map((line) => line.version)).toEqual(["1.0.0", "0.9.0"]);
    expect(lines[0].entry?.id).toBe(4);
  });

  it("joins the rows of two pages by version, newest publication winning", () => {
    // An older page appends rows with older ids: the newer page's row wins.
    const lines = historyLines({
      rows: [
        row({ id: 9, version: "2.0.0" }),
        row({ id: 8, version: "1.0.0" }),
        row({ id: 2, version: "2.0.0" }),
      ],
    });
    expect(lines.map((line) => line.version)).toEqual(["2.0.0", "1.0.0"]);
    expect(lines[0].entry?.id).toBe(9);
  });

  it("never draws a line for switched, removed or version-less rows", () => {
    const lines = historyLines({
      rows: [
        row({ action: "switched", id: 1, version: "1.0.0" }),
        row({ action: "removed", id: 2, version: "1.0.0" }),
        row({ action: "removed", id: 3, version: null }),
      ],
    });
    expect(lines).toEqual([]);
  });

  it("leaves the live version out and puts unrecorded versions last", () => {
    const lines = historyLines({
      live: "3.0.0",
      rows: [row({ id: 5, version: "3.0.0" }), row({ id: 6, version: "2.0.0" })],
      unrecorded: ["0.8.0", "2.0.0", "3.0.0"],
    });
    // 3.0.0 is live: no line, not even from its published row. 2.0.0 has a
    // row already: the unrecorded entry repeats nothing. 0.8.0 comes last.
    expect(lines.map((line) => line.version)).toEqual(["2.0.0", "0.8.0"]);
    expect(lines[1]).toEqual({
      installed: true,
      unrecorded: true,
      version: "0.8.0",
    });
  });

  it("keeps the installed answer of the row", () => {
    const lines = historyLines({
      rows: [row({ id: 1, installed: false, version: "1.0.0" })],
    });
    expect(lines[0].installed).toBe(false);
  });
});

describe("liveChange", () => {
  it("finds the newest row that took the live version in answering", () => {
    const taken = liveChange(
      [
        row({ default: "2.0.0", id: 1, previousDefault: "1.0.0" }),
        row({
          action: "switched",
          default: "2.0.0",
          id: 7,
          previousDefault: "1.5.0",
        }),
        row({ default: "1.0.0", id: 9 }),
      ],
      "2.0.0",
    );
    expect(taken?.id).toBe(7);
  });

  it("ignores a row whose previous default is the live version itself", () => {
    // A switch away and back leaves `default` naming the live version with
    // `previousDefault` equal to it: it did not take it live.
    expect(
      liveChange([row({ default: "2.0.0", id: 1, previousDefault: "2.0.0" })], "2.0.0"),
    ).toBeUndefined();
  });

  it("says nothing without a live version", () => {
    expect(liveChange([row({ default: "2.0.0", id: 1 })], null)).toBeUndefined();
  });
});

describe("liveBackTo", () => {
  const rows = [
    row({ action: "switched", default: "2.0.0", id: 7, previousDefault: "1.0.0" }),
  ];

  it("names the previous default while it is installed", () => {
    expect(liveBackTo(rows, "2.0.0", new Set(["1.0.0", "2.0.0"]))).toBe("1.0.0");
  });

  it("leaves no button when the previous package was removed", () => {
    expect(liveBackTo(rows, "2.0.0", new Set(["2.0.0"]))).toBeUndefined();
  });

  it("leaves no button on a first install, whose previous is null", () => {
    expect(
      liveBackTo(
        [row({ default: "2.0.0", id: 1, previousDefault: null })],
        "2.0.0",
        new Set(["2.0.0"]),
      ),
    ).toBeUndefined();
  });
});

describe("versionNote", () => {
  it("is the one of the newest publication, whatever came after it", () => {
    const rows = [
      row({ action: "switched", id: 9, version: "1.0.0" }),
      row({ id: 2, note: "first", version: "1.0.0" }),
      row({ id: 5, note: "second", version: "1.0.0" }),
      row({ id: 7, note: "another", version: "2.0.0" }),
    ];
    expect(versionNote(rows, "1.0.0")).toBe("second");
    expect(versionNote(rows, "3.0.0")).toBeUndefined();
    expect(versionNote(rows, null)).toBeUndefined();
  });
});

describe("byLine", () => {
  it("names a key the reader may see", () => {
    expect(byLine(labels, row({ actor: { kind: "key", name: "ci" }, id: 1 }))).toBe(
      "by key ci, Console",
    );
  });

  it("says another key when the server hid the name", () => {
    expect(
      byLine(labels, row({ actor: { kind: "key", name: null }, id: 1, via: "api" })),
    ).toBe("by another key, API");
  });

  it("names a person and an MCP run", () => {
    expect(
      byLine(labels, row({ actor: { kind: "user", name: "ana" }, id: 1, via: "mcp" })),
    ).toBe("by ana, MCP");
    expect(
      byLine(labels, row({ actor: { kind: "root", name: "root" }, id: 1 })),
    ).toBe("by root, Console");
  });

  it("says a user when the server hid the person", () => {
    expect(
      byLine(labels, row({ actor: { kind: "user", name: null }, id: 1 })),
    ).toBe("by a user, Console");
  });

  it("shows a channel it does not know as it came", () => {
    expect(byLine(labels, row({ id: 1, via: "future" }))).toBe("by ana, future");
    expect(byLine(labels, row({ id: 1, via: "cleanup" }))).toBe("by ana, automatic cleanup");
  });
});
