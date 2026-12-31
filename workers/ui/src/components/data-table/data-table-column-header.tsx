"use client";

// Ported from the Dice UI `data-table` registry
// (data-table-column-header.tsx). One deviation, and a real one: the registry
// triggers sorting from a dropdown menu; EdgeR's grids sort from a click on
// the header itself — the contract every EdgeR screen test pins (click asc,
// click desc), and one the DOM test runners cannot exercise through a
// base-ui menu (recorded with the other happy-dom limits). The trigger keeps
// the registry's label handling and direction-aware chevron; hiding a column,
// which the registry menu also offers, belongs to the console's own columns
// menu here, so no menu is mounted at the header. The button's size and gap,
// though, are the old `data-grid` header's (Button `size="sm"`: `gap-1`,
// `px-2.5`, `text-[0.8rem]`, `size-3.5` icon, `-ml-2` pull): the registry's
// own `gap-1.5`/`size-4` made the icon and the space around it wide enough to
// cut "Namespaces" at 1280 px, and no header may be cut at the width of its
// column (EDG-225).
import {
  type Column,
  type RowData,
  type SortDirection,
  type SortingState,
  Subscribe,
} from "@tanstack/react-table";
import * as React from "react";

import {
  ChevronDownIcon,
  ChevronsUpDown,
  ChevronUpIcon,
} from "../../icons/lucide";
import { cn } from "../../lib/utils";

import type { DataTableFeatures } from "../../lib/data-table-features";
import { getColumnLabel } from "../../lib/column-label";

interface DataTableColumnHeaderProps<TData extends RowData, TValue>
  extends React.ComponentProps<"button"> {
  column: Column<DataTableFeatures, TData, TValue>;
  label?: string;
}

export function DataTableColumnHeader<TData extends RowData, TValue>({
  column,
  label = getColumnLabel(column),
  className,
  ...props
}: DataTableColumnHeaderProps<TData, TValue>) {
  if (!column.getCanSort()) {
    return (
      <div title={label} className={cn("truncate", className)}>
        {label}
      </div>
    );
  }

  return (
    <Subscribe
      source={column.table.store}
      selector={(state) => ({
        sortDirection: getSortDirection(state.sorting, column.id),
      })}
    >
      {({ sortDirection }) => (
        <button
          className={cn(
            "-ms-2 flex h-8 max-w-[calc(100%+(--spacing(2)))] min-w-0 items-center gap-1 rounded-md px-2.5 py-1.5 text-[0.8rem] hover:bg-accent focus:ring-1 focus:ring-ring focus:outline-none rtl:flex-row-reverse [&_svg]:size-3.5 [&_svg]:shrink-0 [&_svg]:text-muted-foreground",
            className,
          )}
          onClick={() => column.toggleSorting(sortDirection === "asc")}
          title={label}
          type="button"
          {...props}
        >
          <bdi className="truncate">{label}</bdi>
          {sortDirection === "desc" ? (
            <ChevronDownIcon />
          ) : sortDirection === "asc" ? (
            <ChevronUpIcon />
          ) : (
            <ChevronsUpDown />
          )}
        </button>
      )}
    </Subscribe>
  );
}

function getSortDirection(
  sorting: SortingState,
  columnId: string,
): SortDirection | "none" {
  const sort = sorting.find((sort) => sort.id === columnId);
  if (!sort) return "none";
  return sort.desc ? "desc" : "asc";
}
