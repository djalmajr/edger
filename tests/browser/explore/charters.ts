import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

import { appPackage, install } from "../lib/apps.ts";
import type { Runtime } from "../lib/journey.ts";
import { newSecret } from "../lib/secrets.ts";
import { zip } from "../lib/zip.ts";

type Accounts = Record<string, { password: string; username: string }>;

type Charter = {
  /** What to explore. The runner takes at most 2000 characters. */
  goal: string;
  /** Puts the start state of the journey in place, and returns the accounts besides root. */
  prepare?(edger: Runtime): Promise<Accounts | void>;
};

/** Where the agent finds the packages to upload, one folder for each journey. The runner refuses a hidden one. */
const PACKAGES = "explore-packages";

/** Writes the packages that the console may be asked to deploy. */
export function writePackages(id: string): void {
  const folder = resolve(import.meta.dirname, "..", PACKAGES, id);
  rmSync(folder, { force: true, recursive: true });
  mkdirSync(folder, { recursive: true });
  const files: Record<string, Buffer> = {
    "blog-1.0.0.zip": appPackage("blog", "1.0.0"),
    "broken-field.zip": zip({
      "index.ts": "",
      "manifest.yaml": 'name: broken\nversion: "1.0.0"\nentrypoint: index.ts\nkind: fetch\nlogPath: sometimes\n',
    }),
    "missing-main-file.zip": zip({
      "manifest.yaml": 'name: hollow\nversion: "1.0.0"\nentrypoint: missing.ts\nkind: fetch\n',
    }),
    "no-app.zip": zip({ "notes.txt": "no app here" }),
    "not-a-zip.zip": Buffer.from("this is only text"),
    "shop-1.0.0.zip": appPackage("shop", "1.0.0"),
    "shop-1.1.0.zip": appPackage("shop", "1.1.0"),
    "shop-2.0.0.zip": appPackage("shop", "2.0.0"),
  };
  for (const [name, content] of Object.entries(files)) writeFileSync(join(folder, name), content);
}

async function twoVersions(edger: Runtime): Promise<void> {
  await install(edger, "shop", "1.0.0");
  await install(edger, "shop", "1.1.0");
}

async function mustWork(edger: Runtime, path: string, body: unknown): Promise<any> {
  const answer = await edger.call(path, { body, key: edger.rootKey, method: "POST" });
  if (answer.status > 299) throw new Error(`${path}: ${answer.status} ${JSON.stringify(answer.body)}`);
  return answer.body;
}

/** The id of the journey in `workers/core/cpanel/e2e/flows/`, and its exploration. */
export const CHARTERS: Record<string, Charter> = {
  "permissions-by-profile": {
    goal: [
      "Each person must see and do only what their profile allows, and a screen must say clearly what is not allowed.",
      "Start as `operator`: the console must ask for a new password before it shows anything; use Explore-Pass-2468 as the new one, after trying a weak one and two that differ.",
      "Then see the menu, the list of apps and the actions of each version, disable and enable shop 1.0.0, and open by address the screens that the menu does not show (/cpanel/keys, /cpanel/users, /cpanel/settings, /cpanel/logs).",
      "Sign out, and use Sign in with token with the account `shopkey`: only the app shop may appear.",
      "Last, as `root`, open Users and API Keys: create a user and a key with few permissions, cancel halfway, leave fields empty, use a name that exists, change the permissions of `operator`, and revoke and delete the new key.",
    ].join(" "),
    async prepare(edger) {
      await twoVersions(edger);
      await install(edger, "blog", "1.0.0");
      const operator = { password: newSecret(), username: "operator-01" };
      await mustWork(edger, "/api/admin/users", {
        ...operator,
        namespaces: ["*"],
        permissions: ["workers:read", "workers:toggle"],
        role: "operator",
        workers: ["*"],
      });
      const { rawKey } = await mustWork(edger, "/api/admin/keys", {
        name: "shop only",
        namespaces: ["*"],
        permissions: ["workers:read", "workers:toggle", "workers:install"],
        workers: ["shop"],
      });
      return { operator, shopkey: { password: rawKey, username: "token" } };
    },
  },
  "sign-in-and-out": {
    goal: [
      "A person must be able to sign in and out, and always understand what happened.",
      "Try the form of Username and Password as `root`: empty fields, a wrong password, a user that does not exist, spaces around the name, Enter instead of the button, and then the right password.",
      "Reload the page, go back and forward, and open a screen by its address: the session must stay.",
      "Log out, then go back in the browser: nothing of the console may show.",
      "Then use Sign in with token with the account `token`: a wrong token, an empty one, the right one; log out and reload.",
      "Change the password of root in Account, with a wrong current password, a weak new one and two that differ, and end with Explore-Pass-2468; sign in with it.",
      "Look at Active sessions, and end another session if there is one. Use the keyboard for part of it, and see where the focus goes.",
    ].join(" "),
  },
  "publish-an-app": {
    goal: [
      `A person must be able to publish an app from a zip, and understand each refusal. The packages are in the folder ${PACKAGES}/publish-an-app: shop-1.0.0.zip, shop-1.1.0.zip, shop-2.0.0.zip and blog-1.0.0.zip are good; no-app.zip, not-a-zip.zip, broken-field.zip and missing-main-file.zip are not.`,
      "In Applications, open Publish app and try each bad package: the dialog must say why, and no app may appear.",
      "Change a bad package for a good one in the same dialog, cancel and open it again, and close it with Escape: nothing of the last try may stay.",
      "Publish shop 1.0.0, then 1.1.0, and see which one answers the visits. Publish shop 1.1.0 again: the console must say that it exists, and what the options do.",
      "Open the app, see its files, and look at the list, at the search and at the details of an app after each step.",
    ].join(" "),
  },
  "switch-the-default-version": {
    goal: [
      "A person must be able to choose which version of an app answers its address, and see it at once.",
      "In Applications, open shop: see which version is live now. Go back to the other one, and check the address of the app without a version (/shop/), which answers with the version, and the one with a version (/shop@1.0.0/).",
      `Publish ${PACKAGES}/switch-the-default-version/shop-2.0.0.zip and see what happens with the older versions: which one answers, which ones stay on the page with their actions.`,
      "Go back to an older version, also to one that is Disabled; go back twice; delete the version that answers, after cancelling it once.",
      "The list, the details of the app and the address must always say the same. Reload in the middle, and look at the texts of each confirmation.",
    ].join(" "),
    prepare: twoVersions,
  },
  "disable-and-enable-a-version": {
    goal: [
      "A person must be able to turn a version off and on, and always know what answers.",
      "In Applications, open shop and disable the version that answers the visits: see what /shop/, /shop@1.1.0/ and /shop@1.0.0/ answer, and what the list says.",
      "Enable it again. Disable all the versions, and look at the list, the details, Overview and the address of the app. Enable the older one first.",
      "Delete a disabled version: cancel once, then confirm. Delete the only version of the app blog.",
      "Look at the filters and the search of the list with disabled versions, at which actions each state offers, and at Open this version when nothing answers. Reload in the middle: the state must stay.",
    ].join(" "),
    async prepare(edger) {
      await twoVersions(edger);
      await install(edger, "blog", "1.0.0");
    },
  },
  "read-logs-and-metrics": {
    goal: [
      "A person must be able to find out what failed in an app, and trust the numbers.",
      "The app shop had three good visits and one that failed, on /fail; the app blog had none. Visit /shop/ and /shop/fail again to make more.",
      "Open the logs of shop from its actions: find the failure, read its details, close them with the button and with Escape, filter by level, search for a path, for a text that does not exist and for special characters, and clear it.",
      "Open the Observability of shop and compare Requests and Errors with the visits; do the same for blog, which has none.",
      "Open the Observability and the Logs of the menu, which are for all the apps, and Overview: the numbers of the same thing must agree.",
      "Change the period, pause and refresh when the screen offers it, and look for a number, a unit or a date that is wrong or that nobody would understand.",
    ].join(" "),
    async prepare(edger) {
      await install(edger, "shop", "1.0.0");
      await install(edger, "blog", "1.0.0");
      for (const path of ["/shop/", "/shop/", "/shop/", "/shop/fail"]) await edger.call(path);
    },
  },
};
