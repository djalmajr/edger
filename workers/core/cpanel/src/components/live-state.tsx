import { CircleAlertIcon } from "@edger/ui/icons/lucide";

import { useI18n } from "../lib/i18n";

// The text only changes with the time of the last good read, so a screen
// reader announces it once and not at every failed attempt.
export function StaleNotice({ since }: { since: number | undefined }) {
  const { locale, t } = useI18n();
  if (since === undefined) return null;
  return (
    <p className="flex items-center gap-2 text-sm" role="alert">
      <CircleAlertIcon className="size-4 shrink-0 text-amber-600" />
      {t("live.stale").replace(
        "{time}",
        new Date(since).toLocaleString(locale),
      )}
    </p>
  );
}

/** The whole screen of a credential that lacks its permission. */
export function MissingPermission({ permission }: { permission: string }) {
  const { t } = useI18n();
  return (
    <p className="text-sm text-muted-foreground">
      {t("access.missing").replace("{permission}", permission)}
    </p>
  );
}

/** Why there is nothing to show yet; equal messages appear once. */
export function LoadError({
  messages,
}: {
  messages: Array<string | undefined>;
}) {
  const known = [...new Set(messages.filter(Boolean))];
  if (known.length === 0) return null;
  return (
    <p className="text-sm text-destructive" role="alert">
      {known.join(" · ")}
    </p>
  );
}
