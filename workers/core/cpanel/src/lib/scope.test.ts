import { describe, expect, it } from "vitest";

import { csv, scopeProblem } from "./scope";

const workers = (value: string) => scopeProblem("workers", value, null);
const namespaces = (value: string) => scopeProblem("namespaces", value, null);

// The entries are the ones of the tests of `edger-core` `scopes.rs`.
describe("scopeProblem", () => {
  it("asks for an entry instead of taking an empty field for every app", () => {
    for (const value of ["", "  ", ",", " , "]) {
      expect(workers(value)).toEqual({ problem: "required" });
      expect(namespaces(value)).toEqual({ problem: "required" });
    }
  });

  it("takes a name, the start of one or a star as a worker", () => {
    for (const entry of [
      "*", "shop", "shop-*", "p.abc_1", "loja-são", "@acme/shop", "@acme/*",
      "@acme/sh*", "@ac*", "@*", "shop, blog",
    ])
      expect(workers(entry), entry).toBeNull();
  });

  it("refuses a worker that matches no app name", () => {
    for (const entry of [
      "my shop", "[unclosed{bad", "**", "*shop", "sh*op", "shop?",
      "^shop$|^blog$", "shop/", "shop/api", "/shop", "@acme", "@/shop",
      "@acme/", "@acme/shop/api", "@acme/shop/*", "@@acme/shop", "shop@1.0.0",
      "shop@*", "a\\b", "a`b",
    ])
      expect(workers(`shop, ${entry}`), entry).toEqual({ entry, problem: "invalid" });
  });

  it("takes only a scope or a star as a namespace", () => {
    for (const entry of ["*", "@acme", "@acme-1"])
      expect(namespaces(entry), entry).toBeNull();
    for (const entry of ["acme", "@", "@acme*", "@*", "@acme/", "@acme/shop", "@ac me", "[acme]"])
      expect(namespaces(entry), entry).toEqual({ entry, problem: "invalid" });
  });

  it("does not refuse what the account already had", () => {
    expect(scopeProblem("workers", "[bad", null, ["[bad"])).toBeNull();
    expect(scopeProblem("workers", "[bad, {worse", null, ["[bad"])).toEqual({
      entry: "{worse",
      problem: "invalid",
    });
  });

  it("refuses what the caller may not grant, compared literally", () => {
    expect(scopeProblem("workers", "shop", ["shop", "blog"])).toBeNull();
    expect(scopeProblem("workers", "anything", ["*"])).toBeNull();
    expect(scopeProblem("workers", "*", ["shop"])).toEqual({ problem: "uncovered" });
    expect(scopeProblem("workers", "shop-api", ["shop-*"])).toEqual({ problem: "uncovered" });
  });
});

describe("csv", () => {
  it("drops the empty entries and the spaces around the others", () => {
    expect(csv(" a, ,b ,")).toEqual(["a", "b"]);
  });
});
