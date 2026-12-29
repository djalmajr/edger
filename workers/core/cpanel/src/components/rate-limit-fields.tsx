import { Input } from "@edger/ui/components/ui/input";
import { Label } from "@edger/ui/components/ui/label";

import { useI18n } from "../lib/i18n";
import { MAX_KEY_RATE, readRateLimit, type RateLimitText } from "../lib/rate-limit";

/** The limit of use of a key, the same in the forms that create and edit it. */
export function RateLimitFields({
  disabled,
  onChange,
  value,
}: {
  disabled?: boolean;
  onChange(value: RateLimitText): void;
  value: RateLimitText;
}) {
  const { t } = useI18n();
  const wrong = readRateLimit(value) === undefined;
  return (
    <div className="space-y-1.5">
      <div className="grid grid-cols-2 gap-3">
        {(["perMinute", "burst"] as const).map((field) => (
          <div className="space-y-1.5" key={field}>
            <Label htmlFor={`key-rate-${field}`}>{t(`keys.rate.${field}`)}</Label>
            <Input
              aria-describedby={wrong ? "key-rate-error" : "key-rate-help"}
              aria-invalid={wrong}
              disabled={disabled}
              id={`key-rate-${field}`}
              inputMode="numeric"
              onChange={(event) => onChange({ ...value, [field]: event.target.value })}
              value={value[field]}
            />
          </div>
        ))}
      </div>
      {wrong ? (
        <p className="text-xs text-destructive" id="key-rate-error">
          {t("keys.rate.error").replace("{max}", String(MAX_KEY_RATE))}
        </p>
      ) : (
        <p className="text-xs text-muted-foreground" id="key-rate-help">
          {t("keys.rate.help")}
        </p>
      )}
    </div>
  );
}
