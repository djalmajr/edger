import * as React from "react";
import { useMutation } from "@tanstack/react-query";
import { Button } from "@edger/ui/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@edger/ui/components/ui/dialog";

import { apiJson, type ApiKey, type CreatedKey } from "../lib/api";
import { useI18n } from "../lib/i18n";
import { ActionError } from "./live-state";

const GRACES = [
  { key: "keys.rotate.hour", seconds: 3600 },
  { key: "keys.rotate.day", seconds: 86_400 },
  { key: "keys.rotate.week", seconds: 604_800 },
  { key: "keys.rotate.now", seconds: 0 },
] as const;

/** A new secret for a key that is in use, with time to change who uses it. */
export function RotateKeyDialog({
  apiKey,
  keyInfo,
  onClose,
  onRotated,
}: {
  apiKey: string;
  keyInfo: ApiKey;
  onClose(): void;
  onRotated(rotated: CreatedKey): void;
}) {
  const { t } = useI18n();
  const [grace, setGrace] = React.useState<number>(86_400);
  const rotate = useMutation({
    // The answer has a secret: the cache of the mutations drops it at once
    // when the dialog closes, and not after its five minutes.
    gcTime: 0,
    mutationFn: () =>
      apiJson<CreatedKey>(apiKey, `/api/admin/keys/${keyInfo.id}/rotate`, {
        body: JSON.stringify({ graceSeconds: grace }),
        headers: { "content-type": "application/json" },
        method: "POST",
      }),
    onSuccess: onRotated,
  });
  return (
    <Dialog onOpenChange={(open) => !open && !rotate.isPending && onClose()} open>
      <DialogContent closeLabel={t("dialog.close")}>
        <DialogHeader>
          <DialogTitle>{t("keys.rotate.title")}</DialogTitle>
          <DialogDescription>
            {t("keys.rotate.description").replace("{name}", () => keyInfo.name)}
          </DialogDescription>
        </DialogHeader>
        <fieldset className="space-y-1.5" disabled={rotate.isPending}>
          <legend className="text-sm font-medium">{t("keys.rotate.grace")}</legend>
          <div className="flex flex-wrap gap-1.5">
            {GRACES.map(({ key, seconds }) => (
              <Button
                aria-pressed={grace === seconds}
                key={key}
                onClick={() => setGrace(seconds)}
                size="sm"
                type="button"
                variant={grace === seconds ? "default" : "outline"}
              >
                {t(key)}
              </Button>
            ))}
          </div>
          {grace === 0 && (
            <p className="text-xs text-muted-foreground">{t("keys.rotate.nowHelp")}</p>
          )}
        </fieldset>
        <ActionError error={rotate.error}>
          {rotate.error &&
            t("keys.rotate.error").replace("{reason}", () => rotate.error.message)}
        </ActionError>
        <DialogFooter>
          <Button disabled={rotate.isPending} onClick={onClose} variant="outline">
            {t("keys.cancel")}
          </Button>
          <Button disabled={rotate.isPending} onClick={() => rotate.mutate()}>
            {t("keys.rotate.confirm")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
