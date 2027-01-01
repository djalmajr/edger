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
import { Input } from "@edger/ui/components/ui/input";
import { EyeIcon, EyeOffIcon } from "@edger/ui/icons/lucide";
import { Textarea } from "@edger/ui/components/ui/textarea";
import * as React from "react";

import { useI18n } from "../lib/i18n";
import { ActionError, useForgetRefusal } from "./live-state";

/** Why the server would refuse this name; `undefined` for one that it takes. */
export type NameProblem = (name: string) => string | undefined;

/** Starts the processes again with the change, or leaves it for their next start. */
export function RecycleChoice({
  checked,
  disabled,
  hint,
  label,
  onChange,
}: {
  checked: boolean;
  disabled: boolean;
  /** A second line under the choice, for what "later" means. */
  hint?: string;
  label: string;
  onChange(checked: boolean): void;
}) {
  return (
    <div className="grid gap-1">
      <label className="flex items-start gap-2 text-sm">
        <input
          checked={checked}
          className="mt-0.5 size-4 accent-primary"
          disabled={disabled}
          onChange={(event) => onChange(event.currentTarget.checked)}
          type="checkbox"
        />
        <span>{label}</span>
      </label>
      {hint && <p className="pl-6 text-xs text-muted-foreground">{hint}</p>}
    </div>
  );
}

/**
 * Writes the value of a variable or of a secret. The name is fixed when it is there
 * already. Give it the `key` of its target.
 */
export function ValueDialog<T>({
  canRecycle,
  description,
  initialValue = "",
  masked = false,
  name: fixedName,
  nameProblem,
  onClose,
  onSaved,
  recycleHint,
  recycleLabel,
  required = false,
  save,
  submitLabel,
  title,
}: {
  canRecycle: boolean;
  description: string;
  initialValue?: string;
  /** The value is not readable on the screen. */
  masked?: boolean;
  name?: string;
  nameProblem: NameProblem;
  onClose(): void;
  onSaved(result: T): void;
  /** A second line under the Apply-now choice. */
  recycleHint?: string;
  recycleLabel: string;
  /** An empty value is not a value. */
  required?: boolean;
  save(name: string, value: string, recycle: boolean): Promise<T>;
  /** What the submit button says: adding, changing, or saving. */
  submitLabel?: string;
  title: string;
}) {
  const { t } = useI18n();
  const id = React.useId();
  const valueRef = React.useRef<HTMLTextAreaElement>(null);
  const [name, setName] = React.useState(fixedName ?? "");
  const [value, setValue] = React.useState(initialValue);
  const [recycle, setRecycle] = React.useState(false);
  // A masked value opens hidden; the eye shows it only while it is on.
  const [shown, setShown] = React.useState(false);
  const problem = fixedName === undefined && name ? nameProblem(name) : undefined;
  const saving = useMutation({
    // What was typed does not stay in memory after the dialog closes.
    gcTime: 0,
    mutationFn: () => save(name, value, recycle),
    onSuccess: onSaved,
  });
  useForgetRefusal(saving, [name, value, recycle]);
  const ready = name !== "" && !problem && (!required || value !== "");
  return (
    <Dialog onOpenChange={(open) => !open && !saving.isPending && onClose()} open>
      <DialogContent
        closeLabel={t("dialog.close")}
        initialFocus={fixedName === undefined ? undefined : valueRef}
      >
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <form
          className="grid gap-4"
          onSubmit={(event) => {
            event.preventDefault();
            if (ready && !saving.isPending) saving.mutate();
          }}
        >
          <div className="grid gap-1.5">
            <label className="text-sm font-medium" htmlFor={`${id}-name`}>
              {t("values.name")}
            </label>
            <Input
              aria-describedby={problem ? `${id}-problem` : undefined}
              aria-invalid={problem ? true : undefined}
              autoCapitalize="none"
              autoComplete="off"
              className="font-mono"
              disabled={saving.isPending}
              id={`${id}-name`}
              onChange={(event) => setName(event.target.value)}
              readOnly={fixedName !== undefined}
              spellCheck={false}
              value={name}
            />
            {problem && (
              <p className="text-sm text-destructive" id={`${id}-problem`}>
                {problem}
              </p>
            )}
          </div>
          <div className="grid gap-1.5">
            <div className="flex items-center justify-between">
              <label className="text-sm font-medium" htmlFor={`${id}-value`}>
                {t("values.value")}
              </label>
              {masked && (
                <button
                  aria-pressed={shown}
                  className="flex items-center gap-1.5 text-xs text-muted-foreground hover:text-foreground"
                  onClick={() => setShown((was) => !was)}
                  type="button"
                >
                  {shown ? (
                    <EyeOffIcon className="size-3.5" />
                  ) : (
                    <EyeIcon className="size-3.5" />
                  )}
                  {shown ? t("values.hide") : t("values.show")}
                </button>
              )}
            </div>
            {/* Not a password field, which would lose the lines of a key. */}
            <Textarea
              autoCapitalize="none"
              autoComplete="off"
              className={`max-h-60 font-mono break-all ${masked && !shown ? "[-webkit-text-security:disc]" : ""}`}
              disabled={saving.isPending}
              id={`${id}-value`}
              onChange={(event) => setValue(event.target.value)}
              ref={valueRef}
              spellCheck={false}
              value={value}
            />
          </div>
          {canRecycle && (
            <RecycleChoice
              checked={recycle}
              disabled={saving.isPending}
              hint={recycleHint}
              label={recycleLabel}
              onChange={setRecycle}
            />
          )}
          <ActionError error={saving.error}>{saving.error?.message}</ActionError>
          <DialogFooter>
            <Button
              disabled={saving.isPending}
              onClick={onClose}
              type="button"
              variant="outline"
            >
              {t("values.cancel")}
            </Button>
            <Button disabled={!ready || saving.isPending} type="submit">
              {saving.isPending ? t("values.saving") : (submitLabel ?? t("values.save"))}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
