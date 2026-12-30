import { CheckIcon, CircleAlertIcon } from "@edger/ui/icons/lucide";

import { type AppAddress, workerUrl } from "../lib/api";
import { fill, type TranslationKey, useI18n } from "../lib/i18n";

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

const ANSWERS: Record<string, TranslationKey> = {
  active: "deploy.result.active",
  completed: "deploy.result.completed",
  inactive: "deploy.result.inactive",
  not_configured: "deploy.result.notConfigured",
  passed: "deploy.result.passed",
  scheduled: "deploy.result.scheduled",
};
/** The steps that ran; the others are only named. */
const DONE = new Set(["active", "completed", "passed", "scheduled"]);

export function DeployResult({
  appsUrl,
  installed,
}: {
  appsUrl?: string | null;
  installed: InstalledWorker;
}) {
  const { t } = useI18n();
  const address = workerUrl(installed, appsUrl);
  const steps: [TranslationKey, string][] = [
    ["deploy.result.release", installed.release],
    ["deploy.result.health", installed.health],
    ["deploy.result.activation", installed.activation],
    ["deploy.result.prewarm", installed.prewarm],
  ];
  const isDefault = installed.defaultVersion === installed.version;
  return (
    <div className="grid gap-3 text-sm" role="status">
      <strong>
        {installed.name}@{installed.version}
      </strong>
      <dl className="grid gap-2">
        {steps.map(([label, answer]) => (
          <div className="flex justify-between gap-3 border-b pb-2" key={label}>
            <dt className="text-muted-foreground">{t(label)}</dt>
            <dd className="flex items-center gap-1">
              {DONE.has(answer) && (
                <CheckIcon aria-hidden className="size-4 text-emerald-700" />
              )}
              {/* An answer that this console does not know is shown as it came. */}
              {ANSWERS[answer] ? t(ANSWERS[answer]) : answer}
            </dd>
          </div>
        ))}
        <div className="flex justify-between gap-3 border-b pb-2">
          <dt className="text-muted-foreground">{t("deploy.result.default")}</dt>
          <dd className="font-mono">{installed.defaultVersion || "—"}</dd>
        </div>
        <div className="grid gap-1">
          <dt className="text-muted-foreground">{t("deploy.result.address")}</dt>
          <dd className="font-mono text-xs break-all">{address ?? "—"}</dd>
        </div>
      </dl>
      {installed.staged && <p>{t("deploy.result.staged")}</p>}
      {!isDefault && installed.defaultVersion && (
        <p>
          {fill(t("deploy.result.notDefault"), {
            version: installed.defaultVersion,
          })}
        </p>
      )}
      <EnvFileResult env={installed.env} />
      <RetiredVersions
        retired={installed.retired}
        retireError={installed.retireError}
      />
    </div>
  );
}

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
