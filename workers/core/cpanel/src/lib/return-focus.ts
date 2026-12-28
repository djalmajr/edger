// The element that opened a dialog, so closing the dialog can put focus
// back on it. Closing a dialog can re-mount the control, so the restore
// re-finds the equivalent control by its accessible name and position.
export type FocusTarget = {
  element: HTMLElement;
  index: number;
  label: string | null;
};

export function captureFocus(element: HTMLElement): FocusTarget {
  const label = element.getAttribute("aria-label");
  const index = label ? buttonsNamed(label).indexOf(element) : 0;
  return { element, index, label };
}

// Compared as text, not in a selector: the name of a key can have quotes.
function buttonsNamed(label: string): HTMLElement[] {
  return [
    ...document.querySelectorAll<HTMLElement>("button[aria-label]"),
  ].filter((button) => button.getAttribute("aria-label") === label);
}

export function restoreFocus(target: FocusTarget | null): void {
  if (!target) return;
  // The dialog unmounts after the close is requested; focus only once the
  // control is back in the document.
  setTimeout(() => {
    let element = target.element.isConnected ? target.element : null;
    if (!element && target.label) {
      element = buttonsNamed(target.label)[target.index] ?? null;
    }
    element?.focus();
  }, 0);
}
