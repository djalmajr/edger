/**
 * Removes every service worker of this origin. With an address of their own
 * for the apps (EDGER_APPS_URL), one that an app registered here before still
 * answers for its pages inside the browser. Neither the console nor the WebIDE
 * has one. What the browser stored stays: the projects of the WebIDE are there.
 */
export async function removeServiceWorkers(): Promise<void> {
  try {
    const registrations =
      (await navigator.serviceWorker?.getRegistrations()) ?? [];
    await Promise.all(registrations.map((entry) => entry.unregister()));
  } catch {
    // A browser that refuses the list has none to remove.
  }
}
