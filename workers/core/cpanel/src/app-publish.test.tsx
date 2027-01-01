import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// The publish dialog of EDG-221, one test per state: no file, checking,
// checked, refused, foreign, publishing, live, not live, and no answer. The
// app is the REAL one: importing ./main mounts it under a simulated clock.
vi.useFakeTimers({ now: new Date("2026-12-26T12:00:00Z") });

const { act, fireEvent, screen, within } = await import("@testing-library/react");
const { SESSION_KEY } = await import("./lib/api");

const originalFetch = globalThis.fetch;
type Answer = (init?: RequestInit) => Promise<Response> | Response;
// The body of a real Response is read outside the simulated clock.
const json = (body: unknown, status = 200): Answer => () =>
  ({
    json: async () => body,
    ok: status < 400,
    status,
    statusText: "",
    text: async () => JSON.stringify(body),
  }) as Response;
/** An answer that waits for `release`. */
function held(answer: Answer) {
  let release!: () => void;
  const released = new Promise<void>((done) => (release = done));
  return { answer: () => released.then(() => answer()), release: () => release() };
}
const down: Answer = () => Promise.reject(new TypeError("Failed to fetch"));

const worker = (version: string, status = "enabled") => ({
  address: { path: `/shop@${version}` }, kind: "fetch", name: "shop", origin: "user", source: "user", status, version,
});
const good: Record<string, Answer> = {
  "GET /api/admin/login-options": json({ passwordEnabled: true, rootSeeded: true }),
  "GET /api/admin/session": json({
    mustChangePassword: false,
    principal: { isRoot: true, name: "root", role: "admin" },
  }),
  "GET /api/admin/deployments": json({ live: [] }),
  "GET /api/admin/observability/access": json({ apps: [] }),
  "GET /api/admin/workers": json({ workers: [worker("1.0.0"), worker("1.1.0")] }),
  "GET /api/admin/workers/shop/deployments": json({
    defaultVersion: "1.1.0",
    deployments: [],
    name: "shop",
    next: null,
    unrecorded: ["1.0.0"],
  }),
};
let api = { ...good };
const asked: string[] = [];
const seen: { call: string; search: string }[] = [];
globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
  const { pathname, search } = new URL(String(input));
  const call = `${init?.method ?? "GET"} ${pathname}`;
  asked.push(call);
  seen.push({ call, search });
  return (api[call] ?? json({}))(init);
}) as typeof fetch;
const writes = () => asked.filter((call) => !call.startsWith("GET"));
/** The query of the most recent call to the install route. */
const queryOf = (call: string) =>
  [...seen].reverse().find((one) => one.call === call)?.search ?? "?sent=none";

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
await import("./main");

const pass = async (ms: number) => {
  for (let left = ms; left > 0; left -= 50)
    await act(() => vi.advanceTimersByTimeAsync(Math.min(left, 50)));
};
const click = async (element: HTMLElement) => {
  // As a person does: the button that was clicked has the focus.
  element.focus();
  fireEvent.click(element);
  await pass(100);
};
const text = () => document.body.textContent ?? "";
const alerts = () => screen.queryAllByRole("alert").map((alert) => alert.textContent);
const dialog = () => screen.queryByRole("dialog");
const inDialog = (name: string | RegExp) =>
  within(dialog()!).getByRole("button", { name });
const button = (name: string | RegExp) => screen.getByRole("button", { name });

async function open(path: string) {
  history.replaceState(null, "", path);
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(500);
}
async function signIn(token = "root-key") {
  const field = screen.queryByLabelText("Token");
  if (!field) await click(button("Sign in with token"));
  const input = screen.getByLabelText("Token");
  fireEvent.change(input, { target: { value: token } });
  fireEvent.submit(input.closest("form") as HTMLFormElement);
  await pass(500);
}
async function signOut() {
  if (!sessionStorage.getItem(SESSION_KEY)) return;
  api = { ...good, "GET /api/admin/session": json({ message: "unauthorized" }, 401) };
  await pass(8000);
  expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
}

beforeAll(() => ensureAppDom());
beforeEach(async () => {
  await signOut();
  api = { ...good };
  history.replaceState(null, "", "/cpanel/");
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(50);
  await signIn();
  asked.length = 0;
  seen.length = 0;
});
afterAll(async () => {
  await signOut();
  globalThis.fetch = originalFetch;
  vi.useRealTimers();
});

const APP_PAGE = "/cpanel/workers/shop/deployments";
const INSPECT = "POST /api/admin/workers/inspect";
const INSTALL = "POST /api/admin/workers/install";
const PROMOTE = "POST /api/admin/workers/shop/promote";

const accepted = (
  name: string,
  warnings: unknown[] = [],
  currentDefault: string | null = null,
  extra: Record<string, unknown> = {},
) =>
  json({
    adapter: null,
    base: null,
    currentDefault,
    entrypoint: "index.ts",
    expandedBytes: 10,
    files: 2,
    hosts: [],
    kind: "FetchHandler",
    name,
    namespace: null,
    version: "1.0.0",
    visibility: "public",
    warnings,
    ...extra,
  });
const installed = (extra: Record<string, unknown> = {}) =>
  json({
    activation: "active", address: { path: "/shop" }, defaultVersion: "1.0.0",
    health: "not_configured", kind: "fetch",
    name: "shop", origin: "user", prewarm: "not_configured", release: "not_configured",
    retired: [], revision: "1", source: "/x", staged: false, url: "/shop", version: "1.0.0",
    visibility: "public", ...extra,
  });

const choose = async (name: string) => {
  const input = document.querySelector('input[type="file"]') as HTMLInputElement;
  fireEvent.change(input, {
    target: { files: [new File(["x"], name, { type: "application/zip" })] },
  });
  await pass(300);
};
const drop = async (name: string) => {
  fireEvent.drop(dialog()!, {
    dataTransfer: { files: [new File(["x"], name)] },
  });
  await pass(300);
};
/** Opens the dialog from the list of applications. */
const openPublish = async () => {
  await open("/cpanel/workers");
  await click(button("Publish app"));
  expect(dialog()).not.toBeNull();
  expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(true);
};
/** Opens the dialog from the header of the app page. */
const openPublishOnApp = async () => {
  await open(APP_PAGE);
  await click(button("Publish"));
  expect(dialog()).not.toBeNull();
};
const publish = () => click(inDialog("Publish"));
const noteField = () => within(dialog()!).getByLabelText("What changed (optional)") as HTMLInputElement;
const answerOf = (label: string) =>
  within(dialog()!).getByText(label).closest("[data-step]")?.textContent;
/** The footer Close of the answer: the corner X of the dialog carries the same name. */
const closeDialog = async () => {
  await click(within(dialog()!).getAllByRole("button", { name: "Close" })[0]!);
};

describe("the publish dialog before the file", () => {
  it("opens with the package button, the note and nothing to publish", async () => {
    await openPublish();
    expect(
      within(dialog()!).getByText("It goes live as soon as the package passes the check."),
    ).toBeTruthy();
    expect(within(dialog()!).getByText("Package")).toBeTruthy();
    expect(within(dialog()!).getByRole("button", { name: "Choose file" })).toBeTruthy();
    expect(noteField().value).toBe("");
    expect(within(dialog()!).queryByText(/\/200$/)).toBeNull();
  });

  it("closes on Escape and gives the focus back to the button that opened it", async () => {
    await open("/cpanel/workers");
    // While the dialog is open the background is hidden from a11y: the
    // opener has to be found before the dialog opens.
    const opener = button("Publish app");
    await click(opener);
    expect(dialog()).not.toBeNull();
    fireEvent.keyDown(dialog()!, { key: "Escape" });
    await pass(300);
    expect(dialog()).toBeNull();
    expect(document.activeElement).toBe(opener);
  });
});

describe("the publish dialog checks the package first", () => {
  it("keeps Publish disabled while the check runs, then enables it", async () => {
    await openPublish();
    const heldAnswer = held(accepted("heldy"));
    api[INSPECT] = heldAnswer.answer;
    await choose("heldy.zip");
    expect(screen.getByText("Checking the package…")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(true);
    heldAnswer.release();
    await pass(300);
    expect(text()).toContain("heldy.zip");
    expect(text()).toContain("2 files");
    expect(text()).toContain("1.0.0");
    expect(text()).toContain("Address");
    expect(within(dialog()!).getByText("Details")).toBeTruthy();
    expect(
      (within(dialog()!).getByText("Details").closest("details") as HTMLDetailsElement).open,
    ).toBe(false);
    expect(screen.getByRole("button", { name: "Change" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(false);
  });

  it("shows each warning of the check in a box of its own and the missing secrets one line each", async () => {
    await openPublish();
    api[INSPECT] = accepted("warned", [
      { code: "RUNS_RELEASE", message: "the package declares a release command" },
      { code: "MISSING_SECRETS", message: "secrets not in the vault", names: ["API_TOKEN", "DB_URL"] },
    ]);
    await choose("warned.zip");
    expect(screen.getByText("The package declares a release command.")).toBeTruthy();
    expect(screen.getByText("The secret API_TOKEN is missing")).toBeTruthy();
    expect(screen.getByText("The secret DB_URL is missing")).toBeTruthy();
    expect(screen.getAllByRole("button", { name: "Add" })).toHaveLength(2);
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(false);
  });

  it("says how many database changes come with the package, and that a rollback does not undo them", async () => {
    // (EDG-221) databaseChanges arrives only when the package has migrations;
    // without it, or empty, the check says nothing about the database.
    for (const absent of [undefined, []]) {
      await openPublish();
      api[INSPECT] = accepted("plain", [], null, {
        databaseChanges: absent,
      });
      await choose("plain.zip");
      expect(text()).not.toMatch(/database change/i);
      expect(text()).not.toContain("does not undo");
      await closeDialog();
    }

    // One file, and the version goes live: the singular of "when it starts".
    await openPublish();
    api[INSPECT] = accepted("moves", [], "0.9.0", {
      databaseChanges: [{ database: "DB", files: ["0003_add_index.sql"] }],
      warnings: [
        { code: "REPLACES_DEFAULT", message: "", },
      ],
    });
    await choose("moves.zip");
    expect(screen.getByText("1 database change is applied when this version starts.")).toBeTruthy();
    expect(text()).not.toContain("goes live,");
    expect(screen.getByText("Going back to the version before does not undo them.")).toBeTruthy();
    // The files hide behind a details the keyboard opens like any other.
    const files = within(dialog()!).getByText("Files");
    const list = files.closest("details") as HTMLDetailsElement;
    expect(list.open).toBe(false);
    list.open = true;
    expect(screen.getByText("0003_add_index.sql")).toBeTruthy();
    expect(screen.getByText("DB")).toBeTruthy();
    await closeDialog();

    // Three files over two databases and the version does not get the
    // visits: the plural, and the promise of "when it goes live".
    await openPublish();
    api[INSPECT] = accepted("moves", [], null, {
      databaseChanges: [
        { database: "DB", files: ["0001_a.sql", "0002_b.sql"] },
        { database: "OTHER", files: ["0001_c.sql"] },
      ],
    });
    await choose("moves.zip");
    expect(screen.getByText("3 database changes are applied when this version goes live.")).toBeTruthy();
    expect(text()).not.toMatch(/is applied when this version starts./);
  });

  it("takes a file dropped anywhere on the dialog, also in place of another one", async () => {
    await openPublish();
    api[INSPECT] = accepted("shop");
    await drop("first.zip");
    expect(text()).toContain("first.zip");
    await drop("second.zip");
    expect(text()).toContain("second.zip");
    expect(text()).not.toContain("first.zip");
    await drop("notes.txt");
    expect(alerts().join()).toContain(".zip");
    expect(inDialog("Publish").hasAttribute("disabled")).toBe(true);
  });

  it("says the address that the server gives, and every host of the app", async () => {
    await openPublish();
    const address = () =>
      within(dialog()!).getByText("Address").parentElement?.textContent;
    api[INSPECT] = accepted("shop", [], null, { address: { path: "/shop@1.0.0" } });
    await choose("a.zip");
    expect(address()).toBe("Addresslocalhost/shop@1.0.0");
    api[INSPECT] = accepted("shop", [], null, {
      address: { host: "shop.example.com" },
      hosts: ["shop.example.com", "store.example.com"],
    });
    await choose("b.zip");
    expect(address()).toBe("Addressshop.example.com, store.example.com");
    api[INSPECT] = accepted("shop", [], null, { address: null });
    await choose("c.zip");
    expect(address()).toBe("Address—");
  });

  it("says what the package will do, and promises the visits only when it gets them", async () => {
    await openPublish();
    const says = () =>
      document.getElementById(dialog()!.getAttribute("aria-describedby")!)
        ?.textContent;
    const replaces = [{ code: "REPLACES_DEFAULT", message: "" }];
    api[INSPECT] = accepted("shop", replaces, "0.9.0");
    await choose("a.zip");
    expect(says()).toBe(
      "It goes live as soon as the package passes the check. The current version stays, to go back to.",
    );
    api[INSPECT] = accepted("shop", replaces);
    await choose("b.zip");
    expect(says()).toBe("It goes live as soon as the package passes the check.");
    api[INSPECT] = accepted("shop", [], "2.0.0");
    await choose("c.zip");
    expect(says()).toBe("It will be installed, and 2.0.0 keeps answering the visits.");
    api[INSPECT] = accepted("shop", [], null, { visibility: "internal" });
    await choose("d.zip");
    expect(says()).toBe("It will be installed, and no visit reaches it.");
  });

  it("keeps the focus in the dialog when a step takes its controls away", async () => {
    await openPublish();
    const focused = () => document.activeElement?.textContent;
    inDialog("Choose file").focus();
    api[INSPECT] = accepted("shop");
    await choose("shop.zip");
    expect(focused()).toBe("Change");
    inDialog("Publish").focus();
    api[INSTALL] = json({ code: "COLLISION", message: "taken" }, 409);
    await publish();
    expect(focused()).toBe("Close");
    inDialog("Try again").focus();
    await click(inDialog("Try again"));
    expect(focused()).toBe("Change");
    inDialog("Publish").focus();
    api[INSTALL] = installed();
    await publish();
    expect(focused()).toBe("Close");
    // A field where the person is keeps the focus.
    await closeDialog();
    await openPublish();
    noteField().focus();
    await choose("shop.zip");
    expect(document.activeElement).toBe(noteField());
  });

  it("names the default the package replaces in the Version line, without a box", async () => {
    await openPublish();
    api[INSPECT] = accepted(
      "shop",
      [{ code: "REPLACES_DEFAULT", message: "this version becomes the one served" }],
      "0.9.0",
    );
    await choose("shop.zip");
    expect(text()).toContain("1.0.0, in place of 0.9.0");
    expect(text()).not.toContain("This version becomes the one served");
  });

  it("adds the missing secret over the dialog and checks the package again", async () => {
    await openPublish();
    let calls = 0;
    api[INSPECT] = () => {
      calls += 1;
      return calls === 1
        ? accepted("shop", [
            { code: "MISSING_SECRETS", message: "secrets not in the vault", names: ["API_TOKEN"] },
          ])()
        : accepted("shop")();
    };
    await choose("shop.zip");
    fireEvent.change(noteField(), { target: { value: "the first note" } });
    await click(within(dialog()!).getByRole("button", { name: "Add" }));
    const dialogs = screen.getAllByRole("dialog");
    const valueDialog = dialogs[dialogs.length - 1]!;
    expect(within(valueDialog).getByText("Add the secret API_TOKEN")).toBeTruthy();
    fireEvent.change(within(valueDialog).getByLabelText("Value"), {
      target: { value: "s3cret" },
    });
    api["PUT /api/admin/workers/shop/secrets/API_TOKEN"] = json({ name: "API_TOKEN", version: 1 });
    await click(within(valueDialog).getByRole("button", { name: "Save" }));
    await pass(300);
    expect(screen.getAllByRole("dialog")).toHaveLength(1);
    expect(writes()).toContain("PUT /api/admin/workers/shop/secrets/API_TOKEN");
    expect(calls).toBe(2);
    // The note and the file stayed; the secret is answered for and gone.
    expect(noteField().value).toBe("the first note");
    expect(text()).toContain("shop.zip");
    expect(text()).not.toContain("The secret API_TOKEN is missing");
    expect(text()).not.toContain("s3cret");
    expect(api["PUT /api/admin/workers/shop/secrets/API_TOKEN"]).toBeTruthy();
  });

  it("refuses a package of another app on the page of the app", async () => {
    await openPublishOnApp();
    api[INSPECT] = accepted("blog");
    await choose("blog.zip");
    expect(text()).toContain("This package is of blog, not of shop.");
    expect(inDialog("Publish").hasAttribute("disabled")).toBe(true);
  });

  it("shows the server refusal and keeps Publish disabled", async () => {
    await openPublish();
    api[INSPECT] = json({ message: "package is missing the file declared in entrypoint" }, 400);
    await choose("broken.zip");
    expect(text()).toContain("package is missing the file declared in entrypoint");
    expect(text()).toContain("broken.zip");
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(true);
  });

  it("names the file of a refusal that the console makes by itself", async () => {
    await openPublish();
    const big = new File(["x"], "big.zip", { type: "application/zip" });
    Object.defineProperty(big, "size", { value: 64 * 1024 * 1024 + 1 });
    const input = document.querySelector('input[type="file"]') as HTMLInputElement;
    fireEvent.change(input, { target: { files: [big] } });
    await pass(100);
    expect(text()).toContain("big.zip");
    const zone = screen.getByRole("button", { name: /Choose file/ });
    fireEvent.drop(zone, { dataTransfer: { files: [new File(["x"], "notes.txt")] } });
    await pass(100);
    expect(text()).toContain("notes.txt");
    expect(text()).not.toContain("big.zip");
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(true);
  });

  it("ignores a stale answer when the file changes", async () => {
    await openPublish();
    let calls = 0;
    const signals: AbortSignal[] = [];
    const first = held(accepted("firsty"));
    api[INSPECT] = (init) => {
      calls += 1;
      if (init?.signal) signals.push(init.signal);
      return calls === 1 ? first.answer() : Promise.resolve(accepted("secondy")());
    };
    await choose("firsty.zip");
    await choose("secondy.zip");
    expect(signals[0]?.aborted).toBe(true);
    expect(text()).toContain("secondy.zip");
    first.release();
    await pass(300);
    expect(text()).toContain("secondy.zip");
    expect(text()).not.toContain("firsty.zip");
  });

  it("stops the check when the person leaves the page", async () => {
    await openPublish();
    const answer = held(accepted("lefty"));
    let signal: AbortSignal | null | undefined;
    api[INSPECT] = (init) => {
      signal = init?.signal;
      return answer.answer();
    };
    await choose("lefty.zip");
    expect(signal?.aborted).toBe(false);
    await open("/cpanel/logs");
    expect(signal?.aborted).toBe(true);
    answer.release();
    await pass(300);
  });

  it("does not publish the accepted package while another file is read", async () => {
    await openPublish();
    api[INSPECT] = accepted("firsty");
    await choose("firsty.zip");
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(false);
    const slow = new File(["x"], "slow.zip", { type: "application/zip" });
    let read!: () => void;
    slow.arrayBuffer = () => new Promise((done) => (read = () => done(new ArrayBuffer(1))));
    const input = document.querySelector('input[type="file"]') as HTMLInputElement;
    fireEvent.change(input, { target: { files: [slow] } });
    await pass(100);
    expect(text()).not.toContain("firsty.zip");
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(true);
    api[INSPECT] = accepted("slow");
    read();
    await pass(300);
    expect(text()).toContain("slow.zip");
    expect(screen.getByRole("button", { name: "Publish" }).hasAttribute("disabled")).toBe(false);
  });
});

describe("the note of the publish dialog", () => {
  const readyShop = async () => {
    api[INSPECT] = accepted("shop");
    await choose("shop.zip");
  };

  it("turns a pasted line break into a space and cuts at two hundred", async () => {
    await openPublish();
    await readyShop();
    fireEvent.change(noteField(), { target: { value: "fixed redirect" } });
    noteField().setSelectionRange(6, 6);
    fireEvent.paste(noteField(), {
      clipboardData: { getData: () => "the login\r\n " },
    });
    expect(noteField().value).toBe("fixed the login redirect");
    expect(within(dialog()!).queryByText(/\/200$/)).toBeNull();
    fireEvent.change(noteField(), { target: { value: "x".repeat(250) } });
    expect(noteField().value).toBe("x".repeat(200));
    expect(screen.getByText("200/200")).toBeTruthy();
    api[INSTALL] = installed();
    await publish();
    expect(queryOf(INSTALL)).toContain("note=" + "x".repeat(200));
  });

  it("counts characters as the server does, and never sends a half of one", async () => {
    await openPublish();
    await readyShop();
    const face = "\u{1F600}";
    fireEvent.change(noteField(), { target: { value: face.repeat(180) } });
    expect(noteField().value).toBe(face.repeat(180));
    expect(screen.getByText("180/200")).toBeTruthy();
    fireEvent.change(noteField(), { target: { value: `\ud83d${face.repeat(250)}` } });
    expect(noteField().value).toBe(face.repeat(200));
    api[INSTALL] = installed();
    await publish();
    expect(queryOf(INSTALL)).toBe(`?note=${encodeURIComponent(face.repeat(200))}`);
  });

  it("sends nothing when the note is empty and everything when it is not", async () => {
    await openPublish();
    await readyShop();
    fireEvent.change(noteField(), { target: { value: "   " } });
    api[INSTALL] = installed();
    await publish();
    expect(queryOf(INSTALL)).toBe("");
    await closeDialog();
    await openPublish();
    await readyShop();
    fireEvent.change(noteField(), { target: { value: "raised the cap" } });
    api[INSTALL] = installed();
    await publish();
    expect(queryOf(INSTALL)).toBe("?note=raised%20the%20cap");
  });

  it("says the refusal of the note at the field and keeps the package", async () => {
    await openPublish();
    await readyShop();
    fireEvent.change(noteField(), { target: { value: "one\ntwo".replace("\n", " ") + "\u0001" } });
    api[INSTALL] = json(
      { code: "VALIDATION_ERROR", message: "note must be one line, without control or invisible characters" },
      400,
    );
    await publish();
    expect(text()).not.toContain("did not go live");
    expect(alerts()).toContain(
      "note must be one line, without control or invisible characters",
    );
    const described = noteField().getAttribute("aria-describedby");
    expect(described).toBeTruthy();
    expect(document.getElementById(described as string)?.textContent).toBe(
      "note must be one line, without control or invisible characters",
    );
    expect(inDialog("Publish").hasAttribute("disabled")).toBe(false);
    // Fixing the note is enough: the same dialog publishes.
    fireEvent.change(noteField(), { target: { value: "clean note" } });
    api[INSTALL] = installed();
    await publish();
    expect(text()).toContain("1.0.0 is live");
  });
});

describe("the publish dialog while the package goes in", () => {
  it("cannot be closed and says Publishing while the install runs", async () => {
    await openPublish();
    api[INSPECT] = accepted("shop");
    await choose("shop.zip");
    const answer = held(installed());
    api[INSTALL] = answer.answer;
    await publish();
    expect(inDialog("Publishing…").hasAttribute("disabled")).toBe(true);
    expect(inDialog("Cancel").hasAttribute("disabled")).toBe(true);
    fireEvent.keyDown(dialog()!, { key: "Escape" });
    await pass(300);
    expect(dialog()).not.toBeNull();
    // What goes in is what was checked: no other file, no other note.
    expect(inDialog("Change").hasAttribute("disabled")).toBe(true);
    expect(noteField().disabled).toBe(true);
    await drop("other.zip");
    expect(text()).toContain("shop.zip");
    expect(asked.filter((call) => call === INSPECT)).toHaveLength(1);
    answer.release();
    await pass(300);
    expect(text()).toContain("1.0.0 is live");
  });
});

describe("Publish in the header of the app page", () => {
  it("says that the current version stays only when one answers", async () => {
    await openPublishOnApp();
    expect(text()).toContain("The current version stays, to go back to.");
    await click(inDialog("Cancel"));
    api["GET /api/admin/workers"] = json({ workers: [worker("1.0.0", "disabled")] });
    await pass(6000);
    await openPublishOnApp();
    expect(text()).toContain("It goes live as soon as the package passes the check.");
    expect(text()).not.toContain("The current version stays");
  });

  it("is on for the credential that installs and off with the reason on a system app", async () => {
    await signOut();
    api = {
      ...good,
      "GET /api/admin/session": json({
        mustChangePassword: false,
        principal: {
          isRoot: false,
          name: "ops",
          permissions: ["workers:install", "workers:read"],
          role: "operator",
        },
      }),
    };
    await signIn();
    await open(APP_PAGE);
    expect(button("Publish").hasAttribute("disabled")).toBe(false);
    await open("/cpanel/workers/cpanel/deployments");
    // The reason keeps the button reachable: it is off through aria-disabled.
    expect(button("Publish").getAttribute("aria-disabled")).toBe("true");
    const described = button("Publish").getAttribute("aria-describedby");
    expect(described).toBeTruthy();
    expect(document.getElementById(described as string)?.textContent).toBe(
      "Only root publishes system apps.",
    );
  });
});

describe("the answer of a publish", () => {
  const publishShop = async (
    answer: Answer,
    warnings: unknown[] = [],
    currentDefault: string | null = null,
  ) => {
    if (dialog()) await closeDialog();
    await openPublish();
    api[INSPECT] = accepted("shop", warnings, currentDefault);
    await choose("shop.zip");
    api[INSTALL] = answer;
    await publish();
  };

  it("shows the version live, what ran, and where the traffic went", async () => {
    await publishShop(
      installed(),
      [{ code: "REPLACES_DEFAULT", message: "this version becomes the one served" }],
      "0.9.0",
    );
    expect(within(dialog()!).getByRole("heading", { name: "1.0.0 is live" })).toBeTruthy();
    expect(answerOf("Package installed")).toContain("2 files");
    expect(text()).not.toContain("Release command");
    expect(text()).not.toContain("Health check");
    expect(answerOf("Traffic changed")).toContain("0.9.0 stays, to go back to");
    expect(
      within(dialog()!).getAllByRole("button", { name: "Close" }),
    ).toHaveLength(2);
    // The address as a person says it, without the scheme.
    expect(inDialog(/Open/).textContent).toBe("Open localhost/shop");
    expect(within(dialog()!).queryByText("See deployments")).toBeNull();
    expect(within(dialog()!).queryByText("View logs")).toBeNull();
    expect(within(dialog()!).queryByText("Browse files")).toBeNull();
    await closeDialog();
    expect(dialog()).toBeNull();
    // Closing from the list goes to the page of the app.
    expect(location.pathname).toBe(APP_PAGE);
  });

  it("shows the release and health lines only when they ran, and an unknown answer as it came", async () => {
    await publishShop(installed({ health: "passed", release: "completed" }));
    expect(answerOf("Release command")).toContain("Completed");
    expect(answerOf("Health check")).toContain("Passed");
    await publishShop(installed({ health: "skipped" }));
    expect(answerOf("Health check")).toContain("skipped");
  });

  it("says what still answers when the version did not take the default, and what the change disabled", async () => {
    await publishShop(
      installed({
        address: { path: "/shop@1.0.0" },
        defaultVersion: "1.1.0",
        health: "passed",
        release: "completed",
        retired: ["0.8.0", "0.9.0"],
      }),
      [],
      "1.1.0",
    );
    // It is installed, and it is not what the visits get.
    expect(
      within(dialog()!).getByRole("heading", { name: "1.0.0 was installed" }),
    ).toBeTruthy();
    expect(text()).not.toContain("is live");
    expect(text()).toContain("The default version is still 1.1.0.");
    expect(text()).not.toContain("Traffic changed");
    expect(text()).toContain("Older versions disabled: 0.8.0, 0.9.0.");
    await publishShop(installed({ defaultVersion: "1.1.0", retireError: "DEPLOY_IN_PROGRESS" }));
    expect(text()).toContain("The older versions were not disabled (DEPLOY_IN_PROGRESS).");
    // Another default came between the check and the install, and the one that
    // was checked left with the older ones.
    await publishShop(installed({ retired: ["0.9.0"] }), [], "0.9.0");
    expect(text()).toContain("Traffic changed");
    expect(text()).not.toContain("0.9.0 stays");
  });

  it("opens the own host, and only Close when no address leads to the version", async () => {
    await publishShop(installed({ address: { host: "shop.example.com" } }));
    const open = inDialog(/Open/);
    expect(open.textContent).toContain("shop.example.com");
    await closeDialog();
    await publishShop(installed({ address: null }));
    expect(within(dialog()!).queryByRole("button", { name: /Open/ })).toBeNull();
    expect(within(dialog()!).getAllByRole("button", { name: "Close" })).toHaveLength(2);
  });

  it("keeps the checked package when the server refuses the install, and can try again", async () => {
    await publishShop(
      json({ code: "COLLISION", message: "the version is already installed" }, 409),
      [],
      "1.1.0",
    );
    expect(within(dialog()!).getByRole("heading", { name: "1.0.0 did not go live" })).toBeTruthy();
    expect(text()).toContain("The version that was live keeps answering. No visit was affected.");
    expect(alerts()).toContain("the version is already installed");
    await click(inDialog("Try again"));
    expect(text()).toContain("shop.zip");
    expect(within(dialog()!).getByText("Details")).toBeTruthy();
    api[INSTALL] = installed();
    await publish();
    expect(text()).toContain("1.0.0 is live");
  });

  it("says there was no answer, without saying the visits were safe", async () => {
    await publishShop(down, [], "1.1.0");
    expect(
      within(dialog()!).getByRole("heading", {
        name: "It is not known whether 1.0.0 went live",
      }),
    ).toBeTruthy();
    expect(
      text().includes(
        "There was no answer. The version may have been installed: look at the history before trying again.",
      ),
    ).toBe(true);
    expect(text()).not.toContain("keeps answering");
    expect(inDialog("Try again")).toBeTruthy();
    // There may be no app to open: closing leaves the person in the list.
    await closeDialog();
    expect(location.pathname).toBe("/cpanel/workers");
  });

  it("does not say a visit was affected when nothing answered before either", async () => {
    await publishShop(json({ code: "COLLISION", message: "host taken" }, 409));
    expect(text()).toContain("The package changed nothing that is live.");
    expect(text()).not.toContain("keeps answering");
  });

  it("forgets what the last change of default said after a publish", async () => {
    const line = async (version: string) => {
      await pass(500);
      return screen.getByTestId(`deployment-line-${version}`);
    };
    await open(APP_PAGE);
    api[PROMOTE] = json({ defaultVersion: "1.0.0", name: "shop", retired: [], version: "1.0.0" });
    const area = await line("1.0.0");
    await click(within(area).getByRole("button", { name: "Go back to this one" }));
    await click(inDialog("Go back"));
    expect(text()).toContain("shop@1.0.0 is the default version now.");
    await click(button("Publish"));
    api[INSPECT] = accepted("shop", [], "1.0.0");
    await choose("shop.zip");
    api[INSTALL] = installed({ defaultVersion: "2.0.0" });
    await publish();
    await closeDialog();
    expect(text()).not.toContain("is the default version now");
  });
});
