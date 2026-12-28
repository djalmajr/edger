import { ensureConsoleUsersDom } from "../components/console-users.dom";
import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { captureFocus, restoreFocus } from "./return-focus";

const button = (label: string) => {
  const element = document.createElement("button");
  element.setAttribute("aria-label", label);
  document.body.append(element);
  return element;
};

describe("return focus", () => {
  beforeAll(ensureConsoleUsersDom);
  afterEach(() => document.body.replaceChildren());

  it("finds the same control again, also with quotes in its name", async () => {
    const label = `Edit the "main" key`;
    button(label);
    const opener = button(label);
    const target = captureFocus(opener);
    opener.remove();
    const again = button(label);
    restoreFocus(target);
    await new Promise((resolve) => setTimeout(resolve, 5));
    expect(document.activeElement).toBe(again);
  });
});
