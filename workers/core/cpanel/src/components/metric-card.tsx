import type * as React from "react";

import { Card, CardContent } from "@edger/ui/components/ui/card";
import { Skeleton } from "@edger/ui/components/ui/skeleton";

export function MetricCard({
  description,
  icon: Icon,
  label,
  value,
  valueTitle,
}: {
  description?: string;
  icon: React.ComponentType<{ className?: string }>;
  label: string;
  /** Without it the card shows that the value is not known yet. */
  value?: string;
  /** The exact value behind an abbreviated one: the tooltip says it. */
  valueTitle?: string;
}) {
  return (
    <Card aria-label={label} role="group">
      <CardContent className="p-4">
        <div className="flex items-center gap-2 text-sm text-muted-foreground">
          <Icon className="size-4" />
          {label}
        </div>
        {value === undefined ? (
          <Skeleton className="mt-3 h-8 w-20" />
        ) : (
          <strong
            className="mt-3 block truncate font-heading text-2xl font-semibold"
            title={valueTitle}
          >
            {value}
            {/* The exact value behind an abbreviated one: the tooltip says
                it to the mouse, this text says it to the keyboard and to a
                screen reader. */}
            {valueTitle && valueTitle !== value && (
              <span className="sr-only">{" — "}{valueTitle}</span>
            )}
          </strong>
        )}
        {description !== undefined && (
          <p className="mt-1 text-xs text-muted-foreground">{description}</p>
        )}
      </CardContent>
    </Card>
  );
}
