import { web } from "@e2e-dev/web";
import { defineConfig } from "e2e";

export default defineConfig({
  projectId: "edger-browser-tests",
  targets: [
    {
      name: "web",
      engine: web({ locale: "en-US", viewport: { width: 1440, height: 900 } }),
      // Each test opens the address of its own EdgeR (see lib/journey.ts).
      app: { url: "http://127.0.0.1" },
    },
  ],
  actionTimeout: 15_000,
  assertionTimeout: 15_000,
  // Above the time EdgeR takes at most to stop.
  cleanupTimeout: 50_000,
  reporters: ["list", "junit"],
  // A test that passes only on the second try hides a defect.
  retries: 0,
  // One browser and one EdgeR at a time.
  workers: 1,
});
