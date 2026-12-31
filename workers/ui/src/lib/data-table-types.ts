// Ported from the Dice UI `data-table` registry (types.ts), trimmed to the
// parts the local-mode table uses: the URL-state query types
// (`DataTableQuery`, `DataTableColumnConfig`, the column-id helpers) and the
// action/facet helpers exist only for the controlled-query and faceted-filter
// paths, which we did not bring.
import type { ColumnDef, ColumnFilter, RowData } from "@tanstack/react-table";
import type * as React from "react";

import type { DataTableFeatures } from "./data-table-features";
import type {
  FILTER_OPERATORS,
  FILTER_VARIANTS,
  JOIN_OPERATORS,
} from "./data-table-utils";

// The one column type the apps write: Dice's demos spell
// `ColumnDef<DataTableFeatures, TData>` out at every screen; this alias keeps
// the consumer files readable and pins the feature bundle in one place.
export type DataTableColumnDef<TData extends RowData> = ColumnDef<
  DataTableFeatures,
  TData
>;

export interface ColumnSelectOption {
  label: string;
  value: string;
  count?: number;
  icon?: React.ComponentType<React.ComponentProps<"svg">>;
}

export interface ColumnNumberOptions {
  min?: number;
  max?: number;
  unit?: string;
}

export interface DataTableColumnMeta extends ColumnNumberOptions {
  label?: string;
  icon?: React.ComponentType<React.ComponentProps<"svg">>;
  placeholder?: string;
  variant?: FilterVariant;
  options?: ColumnSelectOption[];
  multiple?: boolean;
}

export type FilterVariant = (typeof FILTER_VARIANTS)[number];
export type FilterOperator = keyof typeof FILTER_OPERATORS;
export type JoinOperator = (typeof JOIN_OPERATORS)[number];

export type DataTableStatus = "idle" | "loading" | "refreshing" | "error";

export interface ColumnFilterItem<
  TColumnId extends string = string,
> extends ColumnFilter {
  id: TColumnId;
  value: string | string[];
  variant: FilterVariant;
  operator: FilterOperator;
  filterId: string;
}

declare module "@tanstack/react-table" {
  interface ColumnFilter extends Partial<
    Pick<ColumnFilterItem, "operator" | "variant" | "filterId">
  > {}
}
