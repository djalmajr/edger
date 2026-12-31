import * as React from "react";

import { Button } from "@edger/ui/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@edger/ui/components/ui/tooltip";

/**
 * A button that is off and says why. It keeps the focus and the pointer, or
 * nobody could reach the reason; the click does nothing. The one component
 * for a disabled action in every table (EDG-227): the reason rides in the
 * tooltip and in the accessible description, so a keyboard user reaches it
 * by Tab and a screen reader announces it with the disabled state.
 */
export function ReasonedButton({
  children,
  className = "",
  reason,
  ...props
}: Omit<React.ComponentProps<typeof Button>, "disabled" | "onClick"> & {
  reason: string;
}) {
  const id = React.useId();
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            {...props}
            aria-describedby={id}
            className={`cursor-not-allowed opacity-50 ${className}`}
            disabled
            focusableWhenDisabled
          />
        }
      >
        {children}
      </TooltipTrigger>
      <span className="sr-only" id={id}>
        {reason}
      </span>
      <TooltipContent>{reason}</TooltipContent>
    </Tooltip>
  );
}
