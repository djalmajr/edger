import { expect, type TestFixtures } from "e2e";

import type { Runtime } from "./journey.ts";

type App = TestFixtures["app"];
type Screen = TestFixtures["screen"];

export const CONSOLE_PATH = "/cpanel/";

/** Fills the token form. The sign-in page must be open. */
export async function submitToken(screen: Screen, token: string): Promise<void> {
  const field = screen.getByLabel("Token");
  if (!(await field.isVisible())) await screen.getByRole("button", "Sign in with token").tap();
  await field.fill(token);
  await tokenSubmit(screen).tap();
}

// Two forms of the page have a button "Sign in"; this one shares its form
// with the token field.
function tokenSubmit(screen: Screen) {
  return screen.getByRole("button", "Sign in").nth(1);
}

/** The sidebar entry of a section. */
export function section(screen: Screen, name: string) {
  return screen.getByRole("button", name);
}

/** Opens the console and signs in with a token: the root key or an API key. */
export async function signIn(app: App, screen: Screen, edger: Runtime, token: string): Promise<void> {
  await app.open(edger.url + CONSOLE_PATH);
  await submitToken(screen, token);
  await screen.getByRole("button", "Account").waitFor();
}

/** Opens Workers and expands one app. Its versions are then the only table of the page. */
export async function openApp(screen: Screen, name: string): Promise<void> {
  await section(screen, "Workers").tap();
  await appHeader(screen, name).tap();
  await screen.getByRole("table").waitFor();
}

/** The button that expands the versions of an app in Workers. */
export function appHeader(screen: Screen, name: string) {
  return screen.getByRole("button", new RegExp(`^${name}\\b`));
}

/** The line of an app in Workers: its name, kind, number of versions and default version. It is one group with and without the entry link. */
export function appRow(screen: Screen, name: string) {
  return screen.getByRole("group", name);
}

/** The row of one version in the table of the expanded app. */
export function versionRow(screen: Screen, version: string) {
  return screen.getByRole("table").getByRole("row").filter({ has: screen.getByText(version) });
}

/** Chooses an item of the "…" menu of one version. */
export async function chooseAction(screen: Screen, version: string, action: string): Promise<void> {
  // The menu of another row stays in the page while it fades out.
  await expect(screen.getByRole("menu")).toHaveCount(0);
  await versionRow(screen, version).getByRole("button", "Worker actions").tap();
  await screen.getByRole("menu").getByRole("menuitem", action).tap();
}
