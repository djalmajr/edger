import { CircleAlertIcon } from "@edger/ui/icons/lucide";

import { type AppAddress } from "../lib/api";
import { fill, useI18n } from "../lib/i18n";

// The parts of an install answer that other screens show. The publish dialog
// (EDG-221) draws the live state itself; the files screen and the version
// menu reuse what the server did with the `.env` and with the versions that
// the default change turned off.

/** What the server did with the `.env` of a package or of an upload. */
export type ImportedEnv = {
  ignored: string[];
  imported: string[];
  kept: string[];
};

/** What the server says that it did with an accepted package. */
export type InstalledWorker = {
  activation: string;
  address?: AppAddress | null;
  defaultVersion: string;
  env?: ImportedEnv;
  health: string;
  name: string;
  origin: string;
  prewarm: string;
  release: string;
  retired?: string[];
  retireError?: string;
  staged: boolean;
  version: string;
};

export function EnvFileResult({ env }: { env?: ImportedEnv }) {
  const { t } = useI18n();
  if (!env) return null;
  return (
    <div className="grid gap-1 text-sm break-words">
      {(["imported", "kept", "ignored"] as const).map(
        (what) =>
          env[what].length > 0 && (
            <p key={what}>
              {fill(t(`env.${what}`), { names: env[what].join(", ") })}
            </p>
          ),
      )}
    </div>
  );
}

/** The versions that EdgeR turned off because the default changed (EDG-98). */
export function RetiredVersions({
  retired = [],
  retireError,
}: {
  retired?: string[];
  retireError?: string;
}) {
  const { t } = useI18n();
  if (retireError)
    return (
      <p className="flex items-start gap-2">
        <CircleAlertIcon aria-hidden className="mt-0.5 size-4 shrink-0" />
        {fill(t("workers.retired.failed"), { code: retireError })}
      </p>
    );
  if (retired.length === 0) return null;
  return (
    <p>{fill(t("workers.retired"), { versions: retired.join(", ") })}</p>
  );
}
