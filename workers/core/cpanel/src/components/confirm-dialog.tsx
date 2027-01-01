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

import { useI18n } from "../lib/i18n";
import { ActionError } from "./live-state";

/**
 * Asks before an action that cannot be undone, or that the visits notice. While the action runs the
 * dialog stays open, so its failure always has a place to be said. Give it the
 * `key` of its target: an error never goes with another one.
 */
export function ConfirmDialog<T>({
  action,
  cancelLabel,
  confirmLabel,
  confirmVariant = "destructive",
  description,
  describeError = (reason) => reason.message,
  onClose,
  onDone,
  pendingLabel = confirmLabel,
  title,
}: {
  action(): Promise<T>;
  cancelLabel: string;
  confirmLabel: string;
  /** "default" for an action that removes nothing. */
  confirmVariant?: "default" | "destructive";
  description: string;
  describeError?(reason: Error): string;
  onClose(): void;
  onDone(result: T): void;
  pendingLabel?: string;
  title: string;
}) {
  const { t } = useI18n();
  const run = useMutation({
    mutationFn: action,
    onSuccess: (result) => {
      onClose();
      onDone(result);
    },
  });
  return (
    <Dialog onOpenChange={(open) => !open && !run.isPending && onClose()} open>
      <DialogContent closeLabel={t("dialog.close")}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <ActionError error={run.error}>
          {run.error && describeError(run.error)}
        </ActionError>
        <DialogFooter>
          <Button disabled={run.isPending} onClick={onClose} variant="outline">
            {cancelLabel}
          </Button>
          <Button
            disabled={run.isPending}
            onClick={() => run.mutate()}
            variant={confirmVariant}
          >
            {run.isPending ? pendingLabel : confirmLabel}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
