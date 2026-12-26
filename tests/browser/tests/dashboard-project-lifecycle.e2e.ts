import { expect } from "e2e";

import { journey } from "../lib/journey.ts";
import { createProject, edit, editor, openWebIde, page, PROJECT } from "../lib/webide.ts";

const test = journey("dashboard-project-lifecycle");

test("dashboard-project-lifecycle: a copy made before the list is read again has the last edit", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("edited"));

  // The dashboard reads the projects again when it opens. That read is held
  // back, so the list on the screen is the one from before the edit.
  await browser.evaluate(() => {
    const held = window as unknown as { release(): void; waiting: number };
    const read = Object.getOwnPropertyDescriptor(IDBRequest.prototype, "onsuccess")!;
    const original = IDBObjectStore.prototype.getAll;
    const gate = new Promise<void>((done) => (held.release = done));
    held.waiting = 0;
    IDBObjectStore.prototype.getAll = function (...args) {
      const request = original.apply(this, args);
      Object.defineProperty(request, "onsuccess", {
        set(listener: (event: Event) => void) {
          held.waiting += 1;
          read.set!.call(request, (event: Event) => void gate.then(() => listener.call(request, event)));
        },
      });
      return request;
    };
    return true;
  });
  const held = () => browser.evaluate(() => (window as unknown as { waiting: number }).waiting);

  await test.step("13. Duplicate right after coming back copies the project as it is now", async () => {
    await screen.getByRole("button", { name: "Dashboard", exact: true }).tap();
    await expect.poll(held).toBe(1);
    await screen.getByRole("button", { name: `Duplicate ${PROJECT}`, exact: true }).tap();
    await browser.evaluate(() => {
      (window as unknown as { release(): void }).release();
      return true;
    });
    const copy = screen.getByText(`${PROJECT}-copy`, { exact: true });
    await copy.waitFor();
    await copy.tap();
    await expect(editor(screen, "index.html")).toHaveValue(page("edited"));
  });
});
