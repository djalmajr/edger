// The build of the console with counters: the configuration of the product plus
// one plugin. Only run.mjs uses it, so the console that ships has no counters.
import { fileURLToPath } from "node:url";

import product from "../../../workers/core/cpanel/vite.config.ts";
import { countCoverage } from "./vite-istanbul.mjs";

const root = fileURLToPath(new URL("../../../workers/core/cpanel", import.meta.url));

export default {
  ...product,
  root: `${root}/src`,
  plugins: [countCoverage({ root }), ...product.plugins],
  build: { ...product.build, outDir: process.env.COVERAGE_CONSOLE_OUT },
};
