import * as React from "react";

import { useI18n } from "../lib/i18n";
import { PERMISSION_GROUPS, permissionEntry, permissionLabel } from "../lib/permissions";

/**
 * The permission boxes of the forms (EDG-221), in their groups, with the code
 * in the `title` of each. What the account already has and is not in `options`
 * is shown, checked and fixed: an edit never drops what nobody sees. One that
 * the console does not know goes in the last group.
 */
export function PermissionChoices({
  disabledFor,
  onChange,
  options,
  value,
}: {
  /** The codes that the person may choose. */
  options: readonly string[];
  /** The codes chosen, in any order; unknown ones are shown too. */
  value: readonly string[];
  onChange(next: string[]): void;
  /** Whether a box cannot be used now. */
  disabledFor?(permission: string, checked: boolean): boolean;
}) {
  const { locale } = useI18n();
  const field = React.useId();
  const known = new Set(options);
  const unknown = value.filter((code) => permissionEntry(code) === undefined);
  return (
    <div className="grid grid-cols-2 gap-x-3 gap-y-2 lg:grid-cols-4">
      {PERMISSION_GROUPS.map((group, groupIndex) => {
        const items = group.items.filter(
          (item) => known.has(item.code) || value.includes(item.code),
        );
        const extraOfGroup = groupIndex === PERMISSION_GROUPS.length - 1 ? unknown : [];
        if (items.length === 0 && extraOfGroup.length === 0) return null;
        const groupId = `${field}-group-${group.id}`;
        return (
          <div aria-labelledby={groupId} key={group.id} role="group">
            <p
              className="text-xs font-medium text-muted-foreground"
              id={groupId}
            >
              {group.name[locale]}
            </p>
            <div className="mt-1 space-y-1">
              {items.map((item) => {
                const checked = value.includes(item.code);
                const disabled =
                  !known.has(item.code) || disabledFor?.(item.code, checked) === true;
                return (
                  <label
                    className={`flex items-start gap-2 text-sm ${
                      disabled ? "opacity-40" : ""
                    }`}
                    key={item.code}
                  >
                    <input
                      checked={checked}
                      className="mt-1 shrink-0"
                      disabled={disabled}
                      onChange={(event) =>
                        onChange(
                          event.target.checked
                            ? [...value.filter((code) => code !== item.code), item.code]
                            : value.filter((code) => code !== item.code),
                        )
                      }
                      title={item.code}
                      type="checkbox"
                    />
                    <span>{item.short[locale]}</span>
                  </label>
                );
              })}
              {extraOfGroup.map((code) => (
                <label
                  className="flex items-start gap-2 text-sm opacity-40"
                  key={code}
                >
                  <input
                    checked
                    className="mt-1 shrink-0"
                    disabled
                    readOnly
                    title={code}
                    type="checkbox"
                  />
                  <span>{permissionLabel(locale, code)}</span>
                </label>
              ))}
            </div>
          </div>
        );
      })}
    </div>
  );
}
