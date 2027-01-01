// @vitest-environment happy-dom
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";

import { I18nProvider } from "../lib/i18n";
import { PermissionChoices } from "./permission-choices";

afterEach(cleanup);

function box(name: string, group: string): HTMLInputElement {
  return within(screen.getByRole("group", { name: group })).getByRole("checkbox", { name });
}

it("shows what the account has and the person may not give, without changing it", async () => {
  const onChange = vi.fn();
  render(
    <I18nProvider>
      <PermissionChoices
        onChange={onChange}
        options={["workers:read", "workers:install"]}
        value={["files:read", "workers:read", "*"]}
      />
    </I18nProvider>,
  );
  // In its own group and by its name, not by its code.
  const held = box("View files", "Files");
  expect([held.checked, held.disabled, held.title]).toEqual([true, true, "files:read"]);
  const all = box("All", "Other");
  expect([all.checked, all.disabled, all.title]).toEqual([true, true, "*"]);
  // What nobody has and the person may not give has no box, nor its group.
  expect(screen.queryByRole("group", { name: "Secrets" })).toBeNull();
  expect(screen.queryByRole("checkbox", { name: "Change files" })).toBeNull();

  const user = userEvent.setup();
  await user.click(held);
  expect(onChange).not.toHaveBeenCalled();
  await user.click(box("Publish", "Applications"));
  expect(onChange).toHaveBeenLastCalledWith([
    "files:read",
    "workers:read",
    "*",
    "workers:install",
  ]);
  await user.click(box("View", "Applications"));
  expect(onChange).toHaveBeenLastCalledWith(["files:read", "*"]);
});
