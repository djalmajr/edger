import { ensureConsoleUsersDom } from "./console-users.dom";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import type { EnvVariable } from "./worker-env";
import type { AppSecret } from "./worker-secrets";

const { cleanup, render, screen, waitFor, within } = await import(
  "@testing-library/react"
);
const { default: userEvent } = await import("@testing-library/user-event");
const { QueryClient, QueryClientProvider } = await import("@tanstack/react-query");
const { TooltipProvider } = await import("@edger/ui/components/ui/tooltip");
const { I18nProvider } = await import("../lib/i18n");
const { isEnvName, WorkerEnv } = await import("./worker-env");
const { isSecretName, SecretsCard } = await import("./worker-secrets");

const originalFetch = globalThis.fetch;
/** `METHOD path?query body` of each request, but the reads. */
let writes: string[] = [];
let reads = 0;

/** The answers of the server; a number is a refusal with that status. */
function serve(list: unknown, write: unknown = {}) {
  globalThis.fetch = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    const method = init?.method ?? "GET";
    const path = String(url).replace(/^.*\/api\/admin\/workers\//, "");
    if (method === "GET") reads += 1;
    else writes.push(`${method} ${path} ${init?.body ?? ""}`.trim());
    const answer = method === "GET" ? list : write;
    return typeof answer === "number"
      ? Response.json({ message: `refused with ${answer}` }, { status: answer })
      : Response.json(answer);
  }) as typeof fetch;
}

function show(element: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <I18nProvider>
        <TooltipProvider>{element}</TooltipProvider>
      </I18nProvider>
    </QueryClientProvider>,
  );
}

function showEnv(props: Partial<React.ComponentProps<typeof WorkerEnv>> = {}) {
  show(
    <WorkerEnv
      apiKey="k"
      canRecycle
      mutable
      target={{ name: "@acme/shop", version: "1.0.0" }}
      {...props}
    />,
  );
}

function showSecrets(
  props: Partial<React.ComponentProps<typeof SecretsCard>> = {},
) {
  show(<SecretsCard apiKey="k" app="shop" canRecycle mutable {...props} />);
}

const variable = (
  name: string,
  value: string | null,
  source: EnvVariable["source"] = "operator",
  inPackage = source !== "operator",
): EnvVariable => ({ inPackage, name, source, value });

const secret = (name: string, ...versions: number[]): AppSecret => ({
  createdAt: 1_700_000_000,
  name,
  updatedAt: 1_700_000_000 + versions[0],
  version: versions[0],
  versions: versions.map((version) => ({
    createdAt: 1_700_000_000 + version,
    version,
  })),
});

const button = (name: string | RegExp) => screen.getByRole("button", { name });

/** A disabled action of EDG-227: off, focusable, with the reason in the
 * accessible description. Returns after checking all three. */
function disabledWithReason(
  name: string | RegExp,
  reason: string,
  scope: { getByRole: typeof screen.getByRole } = screen,
) {
  const control = scope.getByRole("button", { name });
  expect(control.getAttribute("aria-disabled")).toBe("true");
  expect(control.hasAttribute("disabled")).toBe(false);
  expect(
    document.getElementById(control.getAttribute("aria-describedby")!)
      ?.textContent,
  ).toBe(reason);
}

beforeAll(() => {
  ensureConsoleUsersDom();
  localStorage.setItem("edger.cpanel.locale", "en-US");
});
afterEach(() => {
  cleanup();
  writes = [];
  reads = 0;
});
afterAll(() => {
  globalThis.fetch = originalFetch;
});

describe("the variables of a version", () => {
  const list = {
    variables: [
      variable("API_URL", "https://a.example", "manifest"),
      variable("EMPTY", "", "file"),
      variable("GONE", null, "operator", true),
      variable("MINE", "one"),
    ],
  };

  it("says the value and the source of each one, and what can be done", async () => {
    serve(list);
    showEnv();
    const row = async (name: string) =>
      within((await screen.findByText(name)).closest("tr") as HTMLElement);
    expect((await row("API_URL")).getByText("https://a.example")).toBeTruthy();
    expect((await row("API_URL")).getByText("Manifest")).toBeTruthy();
    expect((await row("EMPTY")).getByText("empty")).toBeTruthy();
    expect((await row("GONE")).getByText("removed")).toBeTruthy();
    // EDG-227: the actions of a row that cannot do them stay on the row,
    // disabled, each with the reason that is true for that row.
    disabledWithReason(
      "Remove GONE",
      "There is no value to remove: this name already went back to the package's.",
    );
    button("Go back to the value of the package for GONE");
    disabledWithReason(
      /value of the package for MINE/,
      "The package does not set this variable, so there is no value to go back to.",
    );
    disabledWithReason(
      /value of the package for API_URL/,
      "The value in use is already the package's: there is nothing to undo.",
    );
    // The disabled undo does nothing on a click, dialog included.
    await userEvent.click(button(/value of the package for API_URL/));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  // (EDG-221) The card carries the search in its header, and only above ten
  // rows; the page variant keeps it always, as the version screen did.
  it("keeps the search off the short cards and on the long one", async () => {
    serve(list);
    showEnv({ note: "Of 1.0.0.", variant: "card" });
    await screen.findByText("MINE");
    expect(screen.queryByLabelText("Search by name")).toBeNull();
    cleanup();
    serve({
      variables: Array.from({ length: 11 }, (_, i) =>
        variable(`NINE_${i}`, "v", "manifest"),
      ).concat(variable("TEN", "v", "manifest")),
    });
    showEnv({ note: "Of 1.0.0.", variant: "card" });
    await screen.findByText("TEN");
    await userEvent.type(screen.getByLabelText("Search by name"), "TEN");
    expect(screen.queryByText("NINE_1")).toBeNull();
    expect(screen.getByText("TEN")).toBeTruthy();
  });

  it("writes a new one, and only with a name that the server takes", async () => {
    serve(list, { variable: "NEW_ONE" });
    showEnv();
    await screen.findByText("MINE");
    await userEvent.click(button("New variable"));
    const name = screen.getByLabelText("Name");
    // The button says what it does: this one adds.
    const save = button("Add") as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    for (const [refused, reason] of [
      ["1A", /do not start with a digit/],
      ["EDGER_X", /are reserved/],
      ["MINE", /already there/],
    ] as const) {
      await userEvent.clear(name);
      await userEvent.type(name, refused);
      expect(screen.getByText(reason)).toBeTruthy();
      expect(save.disabled).toBe(true);
    }
    await userEvent.clear(name);
    await userEvent.type(name, "NEW_ONE");
    await userEvent.type(screen.getByLabelText("Value"), "a b");
    await userEvent.click(save);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(writes).toEqual([
      'PUT %40acme%2Fshop/env/NEW_ONE?version=1.0.0 {"value":"a b"}',
    ]);
    // The screen's notice and the table's row-count live region are both
    // status regions (EDG-225); the assertion is about the notice.
    expect(
      screen
        .getAllByRole("status")
        .find((region) => !region.classList.contains("sr-only"))!
        .textContent,
    ).toContain("start again");
    await waitFor(() => expect(reads).toBe(2));
  });

  it("changes a value now when asked, and an empty value is a value", async () => {
    serve(list, { recycled: 1, variable: "MINE" });
    showEnv();
    await screen.findByText("MINE");
    await userEvent.click(button("Change MINE"));
    const value = screen.getByLabelText("Value") as HTMLTextAreaElement;
    expect(value.value).toBe("one");
    expect((screen.getByLabelText("Name") as HTMLInputElement).readOnly).toBe(true);
    // The name cannot change, so the person starts at the value.
    await waitFor(() => expect(document.activeElement).toBe(value));
    await userEvent.clear(value);
    await userEvent.click(screen.getByLabelText(/^Apply now/));
    await userEvent.click(button("Save"));
    await waitFor(() => expect(writes).toHaveLength(1));
    expect(writes[0]).toBe(
      'PUT %40acme%2Fshop/env/MINE?version=1.0.0&recycle=true {"value":""}',
    );
    await screen.findByText(/takes effect from the next visits/);
  });

  it("asks before it takes one away or forgets a choice", async () => {
    serve(list, { variable: "x" });
    showEnv();
    await screen.findByText("MINE");
    await userEvent.click(button("Remove API_URL"));
    expect(screen.getByText(/The package brings this variable/)).toBeTruthy();
    expect(writes).toEqual([]);
    await userEvent.click(button("Remove"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await userEvent.click(button(/value of the package for GONE/));
    await userEvent.click(button("Use the value of the package"));
    await waitFor(() =>
      expect(writes).toEqual([
        "DELETE %40acme%2Fshop/env/API_URL?version=1.0.0",
        "POST %40acme%2Fshop/env/GONE/restore?version=1.0.0",
      ]),
    );
  });

  it("keeps the dialog and what was written when the server refuses", async () => {
    serve(list, 409);
    showEnv({ canRecycle: false });
    await screen.findByText("MINE");
    await userEvent.click(button("Change MINE"));
    expect(screen.queryByLabelText(/^Apply now/)).toBeNull();
    await userEvent.type(screen.getByLabelText("Value"), "!");
    await userEvent.click(button("Save"));
    await screen.findByText("refused with 409");
    const value = screen.getByLabelText("Value") as HTMLTextAreaElement;
    expect(value.value).toBe("one!");
  });

  it("gives every action to who only reads, disabled, with the reason", async () => {
    serve(list);
    showEnv({ mutable: false });
    await screen.findByText("MINE");
    disabledWithReason("Change MINE", "You can read the variables, but not change them.");
    disabledWithReason("Remove API_URL", "You can read the variables, but not change them.");
    disabledWithReason(
      /value of the package for GONE/,
      "You can read the variables, but not change them.",
    );
    await userEvent.click(screen.getByRole("button", { name: "Change MINE" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    // Creating is not an action of a row: a reader still does not get it.
    expect(screen.queryByRole("button", { name: "New variable" })).toBeNull();
    cleanup();
    serve({ variables: [] });
    showEnv();
    await screen.findByText("This version has no variables.");
    cleanup();
    serve(500);
    showEnv();
    await screen.findByText(/could not be read: refused with 500/);
    expect(screen.queryByText("This version has no variables.")).toBeNull();
  });
});

describe("the secrets of an app", () => {
  const list = [secret("API_KEY", 3, 2, 1), secret("TOKEN", 1)];

  it("writes a value that the screen hides, and says which versions started again", async () => {
    serve(list, {
      recycled: [{ version: "1.0.0" }, { version: "2.0.0" }],
      secret: "API_KEY",
      version: 4,
    });
    showSecrets();
    await screen.findByText("API_KEY");
    await userEvent.click(button("Change API_KEY"));
    const value = screen.getByLabelText("Value") as HTMLTextAreaElement;
    expect(value.value).toBe("");
    expect(value.className).toContain("text-security:disc");
    // The button says what it does: this one changes the secret.
    expect((button("Change") as HTMLButtonElement).disabled).toBe(true);
    await userEvent.type(value, "line one{enter}two");
    // The eye shows what was typed, and hides it again.
    await userEvent.click(button("Show the value"));
    expect(
      (screen.getByLabelText("Value") as HTMLTextAreaElement).className,
    ).not.toContain("text-security:disc");
    await userEvent.click(button("Hide the value"));
    expect(
      (screen.getByLabelText("Value") as HTMLTextAreaElement).className,
    ).toContain("text-security:disc");
    // Apply now starts off and explains what it does.
    const apply = screen.getByLabelText(/^Apply now/) as HTMLInputElement;
    expect(apply.checked).toBe(false);
    expect(screen.getByText(/restart after they finish/)).toBeTruthy();
    await userEvent.click(apply);
    await userEvent.click(button("Change"));
    await screen.findByText(
      "API_KEY is at version 4. Versions of the app started again: 1.0.0, 2.0.0.",
    );
    expect(writes).toEqual([
      'PUT shop/secrets/API_KEY?recycle=true {"value":"line one\\ntwo"}',
    ]);
    expect(document.body.textContent).not.toContain("line one");
  });

  it("shows every version, newest first, and goes back to one the person chooses", async () => {
    serve(list, { secret: "API_KEY", version: 4 });
    showSecrets();
    await screen.findByText("API_KEY");
    await userEvent.click(button("Versions of API_KEY"));
    const dialog = within(screen.getByRole("dialog"));
    // The one in use is marked, the others offer going back to them; the
    // list opens with the newest.
    const rows = dialog.getAllByRole("listitem");
    expect(
      rows.map((row) => row.textContent?.match(/Version \d/)?.[0]),
    ).toEqual(["Version 3", "Version 2", "Version 1"]);
    expect(within(rows[0]!).getByText("In use")).toBeTruthy();
    expect(within(rows[0]!).queryByText("Use this one")).toBeNull();
    const older = within(rows[2]!);
    await userEvent.click(older.getByRole("button", { name: "Use this one" }));
    await waitFor(() =>
      expect(writes).toEqual(["POST shop/secrets/API_KEY/restore?version=1"]),
    );
  });

  it("opens the versions also for the secret with one version, and for who only reads", async () => {
    serve(list);
    showSecrets({ mutable: false });
    await screen.findByText("API_KEY");
    // The clock is never off: reading costs nothing.
    await userEvent.click(button("Versions of TOKEN"));
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.getByText("In use")).toBeTruthy();
    expect(dialog.queryByText("Use this one")).toBeNull();
    await userEvent.click(
      dialog.getAllByRole("button", { name: "Close" })[0]!,
    );
    await userEvent.click(button("Versions of API_KEY"));
    const opened = within(screen.getByRole("dialog"));
    // Two older versions, both with the button off: one is enough to check.
    const buttons = opened.getAllByRole("button", { name: "Use this one" });
    expect(buttons).toHaveLength(2);
    disabledWithReason(
      "Use this one",
      "You can read the secrets, but not change them.",
      within(buttons[0]!.parentElement!),
    );
  });

  it("says where a value of the external vault is", async () => {
    const bound = secret("BOUND_KEY", 2, 1);
    bound.reference = { field: "password", key: "stripe/live", version: 7 };
    serve([bound, secret("PLAIN_KEY", 1)], {});
    showSecrets();
    const row = (await screen.findByText("BOUND_KEY")).closest("tr")!;
    expect(row.textContent).toContain(
      "In the external vault: stripe/live, field password, version 7",
    );
    const plain = screen.getByText("PLAIN_KEY").closest("tr")!;
    expect(plain.textContent).not.toContain("external vault");
  });

  it("keeps the search off the secrets card until the list needs it", async () => {
    serve(Array.from({ length: 11 }, (_, i) => secret(`KEY_${i}`, 1)));
    showSecrets();
    await screen.findByText("KEY_10");
    await userEvent.type(screen.getByLabelText("Search by name"), "KEY_10");
    expect(screen.queryByText("KEY_9")).toBeNull();
    expect(screen.getByText("KEY_10")).toBeTruthy();
  });

  it("gives every writing action to who only reads, disabled, with the reason", async () => {
    serve(list);
    showSecrets({ mutable: false });
    await screen.findByText("API_KEY");
    disabledWithReason("Change API_KEY", "You can read the secrets, but not change them.");
    disabledWithReason("Remove API_KEY", "You can read the secrets, but not change them.");
    await userEvent.click(screen.getByRole("button", { name: "Change API_KEY" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    // Creating is not an action of a row: a reader still does not get it.
    expect(screen.queryByRole("button", { name: "New secret" })).toBeNull();
  });

  it("asks before it deletes, and says what it does to every version", async () => {
    serve(list, 409);
    showSecrets();
    await screen.findByText("TOKEN");
    await userEvent.click(button("Remove TOKEN"));
    expect(
      screen.getByText(
        "Every version of the value is deleted. The app is without it when its processes restart. This cannot be undone.",
      ),
    ).toBeTruthy();
    await userEvent.click(button("Delete secret"));
    await screen.findByText("refused with 409");
    expect(writes).toEqual(["DELETE shop/secrets/TOKEN"]);
  });

  it("does not offer a new secret while the vault cannot be read", async () => {
    serve(503);
    showSecrets();
    await screen.findByText(/could not be read: refused with 503/);
    expect(screen.queryByRole("button", { name: "New secret" })).toBeNull();
    expect(screen.queryByText("This app has no secrets.")).toBeNull();
  });
});

it("the names follow the rules of the server", () => {
  for (const name of ["A", "_a1", "Path", "DENO_ENV", "DENO", "OLD_X", "A".repeat(128)]) {
    expect(isEnvName(name), name).toBe(true);
  }
  for (const name of ["", "1A", "A-B", "É", "edger_x", "deno_dir", "DENO_V8_FLAGS", "LD_PRELOAD", "GCONV_PATH", "A".repeat(129)]) {
    expect(isEnvName(name), name).toBe(false);
  }
  for (const name of ["A", "_1", "A".repeat(64)]) {
    expect(isSecretName(name), name).toBe(true);
  }
  for (const name of ["", "a", "1A", "EDGER_X", "A".repeat(65)]) {
    expect(isSecretName(name), name).toBe(false);
  }
});
