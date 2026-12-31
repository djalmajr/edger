import type {
  ColumnOrderState,
  ColumnVisibilityState,
  ReactTable,
  RowData,
  Updater,
} from "@tanstack/react-table";

import { Button } from "@edger/ui/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuTrigger,
} from "@edger/ui/components/ui/dropdown-menu";
import {
  ArrowLeftIcon,
  ArrowRightIcon,
  SettingsIcon,
} from "@edger/ui/icons/lucide";
import type { DataTableFeatures } from "@edger/ui/lib/data-table-features";
import * as React from "react";

import { useI18n } from "../lib/i18n";

// Appliance-style local preference: each table persists its column choices
// under its own key (keys/users never share the choice). Only the booleans
// and ids of the table's own columns ever reach the storage — no row data.
// EDG-225 grew the payload from the plain visibility map to
// `{ visibility, order }` (the view menu also moves columns); a value written
// by an older console still reads, as the same key and the same booleans.
const COLUMN_VISIBILITY_PREFIX = "edger.cpanel.columns.";

export function columnVisibilityStorageKey(table: "keys" | "users"): string {
  return `${COLUMN_VISIBILITY_PREFIX}${table}`;
}

// The storage is local but user-editable (devtools, other apps on the origin):
// accept only plain objects, only ids this table actually has, and only
// boolean flags. Everything else is dropped, never thrown away with the page.
export function sanitizeVisibility(
  raw: unknown,
  knownIds: ReadonlySet<string>,
): ColumnVisibilityState {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return {};
  const clean: ColumnVisibilityState = {};
  for (const [id, value] of Object.entries(raw as Record<string, unknown>)) {
    if (knownIds.has(id) && typeof value === "boolean") {
      clean[id] = value;
    }
  }
  return clean;
}

// A stored order is only meaningful against the columns the table has today:
// unknown ids fall, new columns join at the end (in definition order), and a
// half-list is still a list — the table places what it is not told otherwise.
export function sanitizeOrder(
  raw: unknown,
  knownIds: ReadonlySet<string>,
): string[] {
  if (!Array.isArray(raw)) return [];
  const seen = new Set<string>();
  const order: string[] = [];
  for (const item of raw) {
    if (typeof item === "string" && knownIds.has(item) && !seen.has(item)) {
      seen.add(item);
      order.push(item);
    }
  }
  return order;
}

interface StoredColumns {
  visibility: ColumnVisibilityState;
  order: string[];
}

function isStoredColumns(raw: unknown): raw is {
  visibility: unknown;
  order: unknown;
} {
  return (
    typeof raw === "object" &&
    raw !== null &&
    !Array.isArray(raw) &&
    !Object.values(raw).some((value) => typeof value === "boolean")
  );
}

// The localStorage getter itself can throw (blocked storage, private
// contexts): every access happens inside the try, never in a guard.
export function readStoredColumns(
  storageKey: string,
  knownIds: ReadonlySet<string>,
  fallback: ColumnVisibilityState,
): StoredColumns {
  try {
    if (typeof window === "undefined") return { visibility: fallback, order: [] };
    const raw = window.localStorage.getItem(storageKey);
    if (!raw) return { visibility: fallback, order: [] };
    const parsed: unknown = JSON.parse(raw);
    // An older console wrote the bare visibility map. Either way the stored
    // slice sits OVER the defaults, as it did before the order entered the
    // picture: a map that names only some columns must not re-show a column
    // the defaults hide.
    if (!isStoredColumns(parsed)) {
      return {
        visibility: {
          ...fallback,
          ...sanitizeVisibility(parsed, knownIds),
        },
        order: [],
      };
    }
    return {
      visibility: {
        ...fallback,
        ...sanitizeVisibility(parsed.visibility, knownIds),
      },
      order: sanitizeOrder(parsed.order, knownIds),
    };
  } catch {
    // blocked storage, invalid JSON or unavailable storage: fall back to the
    // defaults
    return { visibility: fallback, order: [] };
  }
}

export function writeStoredColumns(
  storageKey: string,
  visibility: ColumnVisibilityState,
  order: string[],
): void {
  try {
    if (typeof window === "undefined") return;
    window.localStorage.setItem(storageKey, JSON.stringify({ visibility, order }));
  } catch {
    // blocked, full or unavailable storage: the preference simply does not
    // persist
  }
}

export function useColumnVisibility(options: {
  columnIds: readonly string[];
  defaultVisibility?: ColumnVisibilityState;
  storageKey: string;
}) {
  const { columnIds, defaultVisibility = {}, storageKey } = options;
  const knownIds = React.useMemo(() => new Set(columnIds), [columnIds]);
  const stored = React.useMemo(
    () => readStoredColumns(storageKey, knownIds, defaultVisibility),
    // Read once: the state below is the source from then on.
    // eslint-disable-next-line react-hooks/exhaustive-deps -- one read per key
    [storageKey, knownIds],
  );
  const [columnVisibility, setColumnVisibility] = React.useState<
    ColumnVisibilityState
  >(stored.visibility);
  const [columnOrder, setStoredColumnOrder] =
    React.useState<ColumnOrderState>(stored.order);
  const onColumnVisibilityChange = React.useCallback(
    (updater: Updater<ColumnVisibilityState>) => {
      setColumnVisibility((previous) =>
        typeof updater === "function" ? updater(previous) : updater,
      );
    },
    [],
  );
  const setColumnOrder = React.useCallback((next: ColumnOrderState) => {
    setStoredColumnOrder(next);
  }, []);
  React.useEffect(() => {
    writeStoredColumns(
      storageKey,
      sanitizeVisibility(columnVisibility, knownIds),
      sanitizeOrder(columnOrder, knownIds),
    );
  }, [columnVisibility, columnOrder, knownIds, storageKey]);
  return {
    columnState: { columnVisibility, columnOrder } as {
      columnVisibility: ColumnVisibilityState;
      columnOrder: ColumnOrderState;
    },
    columnVisibility,
    onColumnVisibilityChange,
    columnOrder,
    setColumnOrder,
  };
}

export function ColumnVisibilityMenu<TData extends RowData>({
  columns,
  columnOrder,
  onColumnOrderChange,
  table,
}: {
  columns: ReadonlyArray<{ id: string; label: string }>;
  columnOrder: ColumnOrderState;
  onColumnOrderChange: (order: ColumnOrderState) => void;
  table: ReactTable<DataTableFeatures, TData, unknown>;
}) {
  const { t } = useI18n();
  const ids = columns.map(({ id }) => id);
  // The menu shows the live order: the stored prefix (cleaned by the hook),
  // then every column the prefix does not name, in definition order.
  const orderedIds = [
    ...columnOrder.filter((id) => ids.includes(id)),
    ...ids.filter((id) => !columnOrder.includes(id)),
  ];
  const move = (id: string, step: -1 | 1) => {
    const index = orderedIds.indexOf(id);
    const target = index + step;
    if (index < 0 || target < 0 || target >= orderedIds.length) return;
    const next = [...orderedIds];
    const [moved] = next.splice(index, 1);
    next.splice(target, 0, moved!);
    onColumnOrderChange(next);
  };
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            aria-label={t("grid.columns.aria")}
            className="h-8 font-normal"
            variant="outline"
          />
        }
      >
        <SettingsIcon />
        {t("grid.columns")}
      </DropdownMenuTrigger>
      <DropdownMenuContent aria-label={t("grid.columns")} className="min-w-44">
        <DropdownMenuGroup>
          {orderedIds.map((id, index) => {
            const column = table.getColumn(id);
            const label = columns.find((c) => c.id === id)?.label ?? id;
            if (!column) return null;
            return (
              <DropdownMenuCheckboxItem
                checked={column.getIsVisible()}
                closeOnClick={false}
                key={id}
                onCheckedChange={(next) => column.toggleVisibility(next)}
              >
                <span className="flex-1">{label}</span>
                {/* The order of an appliance table is a choice too: one
                    button per direction, dead at the ends. The item never
                    closes on these clicks, so a sequence of moves works. */}
                <span className="ms-2 flex items-center gap-0.5">
                  <Button
                    aria-label={t("grid.moveColumnLeft")}
                    className="size-6 p-0"
                    disabled={index === 0}
                    onClick={(event) => {
                      event.stopPropagation();
                      move(id, -1);
                    }}
                    variant="ghost"
                  >
                    <ArrowLeftIcon />
                  </Button>
                  <Button
                    aria-label={t("grid.moveColumnRight")}
                    className="size-6 p-0"
                    disabled={index === orderedIds.length - 1}
                    onClick={(event) => {
                      event.stopPropagation();
                      move(id, 1);
                    }}
                    variant="ghost"
                  >
                    <ArrowRightIcon />
                  </Button>
                </span>
              </DropdownMenuCheckboxItem>
            );
          })}
        </DropdownMenuGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
