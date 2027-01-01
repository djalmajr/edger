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

/** Opens Applications and enters the page of one app (EDG-221): its versions
 * are the cards of the page, and the live card names the version answering. */
export async function openApp(screen: Screen, name: string): Promise<void> {
  await section(screen, "Applications").tap();
  await appLink(screen, name).tap();
  await screen.getByText("Live now").waitFor();
}

/** The name of one app in the list: it opens the page of the app. */
export function appLink(screen: Screen, name: string) {
  return screen.getByRole("link", `Deployments for ${name}`);
}

/** The line of one app in the Applications list: name, status, the version
 * answering and its address, visits in 24h. */
export function appRow(screen: Screen, name: string) {
  return screen.getByRole("row").filter({ has: appLink(screen, name) });
}

/** The area of one version on the page of the app: the card of the version
 * answering, or a line of the history. */
export function versionRow(screen: Screen, version: string) {
  return screen.getByTestId(`deployment-line-${version}`);
}

/** Chooses an item of the "…" menu of one version. */
export async function chooseAction(screen: Screen, version: string, action: string): Promise<void> {
  // The menu of another line stays in the page while it fades out.
  await expect(screen.getByRole("menu")).toHaveCount(0);
  await versionRow(screen, version).getByRole("button", "Worker actions").tap();
  await screen.getByRole("menu").getByRole("menuitem", action).tap();
}

/** The "…" menu of one version, open. */
export async function openActions(screen: Screen, version: string): Promise<void> {
  await expect(screen.getByRole("menu")).toHaveCount(0);
  await versionRow(screen, version).getByRole("button", "Worker actions").tap();
}
