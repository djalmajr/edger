// Ported from the Dice UI `data-table` registry (data-table-utils.ts).
// Kept: the filtering engine's helpers, the sorting/aria helpers, the column
// sizing styles and the frame focus. Removed, with the parts that used them
// (the toolbar's date/slider/faceted filters and the URL state): the operator
// option tables, the filter-value editor helpers (`coerceFilterValue`,
// `getSelectFilterValue`, `getIsValidFilterValue`), the date pickers' labels,
// the slider bounds (`getRangeFilterBounds`, `@base-ui/utils/clamp`), the
// keyboard-shortcut targets and the column-id/number/select option readers.
import type {
  Column,
  ColumnFilter,
  RowData,
  SortingState,
  Table,
} from "@tanstack/react-table";
import type * as React from "react";

import type { DataTableFeatures } from "./data-table-features";
import type {
  ColumnFilterItem,
  DataTableColumnMeta,
  FilterOperator,
  FilterVariant,
} from "./data-table-types";

export const FILTER_VARIANTS = [
  "text",
  "number",
  "date",
  "boolean",
  "select",
] as const;

export const FILTER_OPERATORS = {
  iLike: "ilike",
  notILike: "not.ilike",
  eq: "eq",
  ne: "neq",
  inArray: "in",
  notInArray: "not.in",
  isEmpty: "is.empty",
  isNotEmpty: "not.is.empty",
  lt: "lt",
  lte: "lte",
  gt: "gt",
  gte: "gte",
  isBetween: "between",
} as const;

export const JOIN_OPERATORS = ["and", "or"] as const;

// Dice defaults to 10 rows; EdgeR's grids have always offered 15/30/60, and
// the old `data-grid` page-size options are kept so every screen's default
// page is the one it had before the port.
export const DEFAULT_PAGE_SIZE_OPTIONS = [15, 30, 60] as const;
export const DEFAULT_PAGE_SIZE = DEFAULT_PAGE_SIZE_OPTIONS[0];

const CALENDAR_DATE_PATTERN = /^(\d{4})-(\d{2})-(\d{2})$/;

export function getFilterVariant(
  meta: DataTableColumnMeta | undefined,
): FilterVariant {
  const variant = meta?.variant;
  return FILTER_VARIANTS.find((item) => item === variant) ?? "text";
}

export function getPlainFilterOperator(
  variant: FilterVariant,
  isList: boolean,
): FilterOperator {
  if (variant === "select") return "inArray";
  if (isList && (variant === "number" || variant === "date")) {
    return "isBetween";
  }
  return variant === "text" ? "iLike" : "eq";
}

export function getIsValuelessOperator(operator: FilterOperator) {
  return operator === "isEmpty" || operator === "isNotEmpty";
}

export function stringifyFilterValue(value: unknown): string {
  if (value == null) return "";
  if (value instanceof Date) return value.toISOString();
  if (typeof value === "object") return JSON.stringify(value);
  // oxlint-disable-next-line typescript/no-unnecessary-type-assertion -- narrows `unknown` for no-base-to-string
  return String(value as string | number | boolean | bigint);
}

export function getPlainFilterId(columnId: string) {
  return `${columnId}-filter`;
}

export function getIsPlainFilter(filter: ColumnFilterItem) {
  return (
    filter.operator ===
    getPlainFilterOperator(filter.variant, Array.isArray(filter.value))
  );
}

export function createPlainFilter<TColumnId extends string>(
  id: TColumnId,
  variant: FilterVariant,
  value: unknown,
): ColumnFilterItem<TColumnId> | null {
  if (value === undefined || value === null || value === "") return null;

  if (variant === "boolean" && Array.isArray(value)) {
    if (value.length !== 1) return null;
    return createPlainFilter(id, variant, value[0]);
  }

  const operator = getPlainFilterOperator(variant, Array.isArray(value));
  const filterId = getPlainFilterId(id);
  const stringify = getFilterValueStringifier(variant);

  if (operator === "inArray" || operator === "isBetween") {
    const values = normalizeFilterValues(
      variant,
      operator,
      (Array.isArray(value) ? value : [value]).map(stringify),
    );
    if (values.every((item) => item === "")) return null;
    return { id, variant, operator, value: values, filterId };
  }

  if (Array.isArray(value)) return null;

  return { id, variant, operator, value: stringify(value), filterId };
}

export function normalizeColumnFilter(
  filter: ColumnFilter,
  variant: FilterVariant,
): ColumnFilterItem {
  const filterId = filter.filterId ?? getPlainFilterId(filter.id);

  if (filter.operator) {
    const filterVariant = filter.variant ?? variant;
    const stringify = getFilterValueStringifier(filterVariant);

    return {
      id: filter.id,
      variant: filterVariant,
      operator: filter.operator,
      value: Array.isArray(filter.value)
        ? normalizeFilterValues(
            filterVariant,
            filter.operator,
            filter.value.map(stringify),
          )
        : stringify(filter.value),
      filterId,
    };
  }

  const item = createPlainFilter(filter.id, variant, filter.value);
  if (item) return { ...item, filterId };

  return {
    id: filter.id,
    variant,
    operator: getPlainFilterOperator(variant, false),
    value: variant === "select" ? [] : "",
    filterId,
  };
}

export function getPlainFilterValue(filter: ColumnFilterItem): unknown {
  const { variant, value } = filter;

  if (variant === "select") {
    return Array.isArray(value) ? value : [value];
  }

  if (variant === "number") {
    return Array.isArray(value)
      ? value.map((item) => (item === "" ? undefined : Number(item)))
      : value;
  }

  if (variant === "date") {
    return Array.isArray(value)
      ? value.map((item) => parseFilterDate(item)?.getTime())
      : parseFilterDate(value)?.getTime();
  }

  if (variant === "boolean") return [value];

  return value;
}

// The feature's `setColumnFilters` turns every filter into a
// `ColumnFilterItem` on the way in, so the state only holds items.
export function asFilterItems(filters: ColumnFilter[]) {
  return filters as ColumnFilterItem[];
}

export function getIsActiveFilter(filter: ColumnFilterItem) {
  return (
    getIsValuelessOperator(filter.operator) ||
    (Array.isArray(filter.value)
      ? filter.value.some((value) => value !== "")
      : filter.value !== "")
  );
}

export function getActiveFilters<TFilterItem extends ColumnFilterItem>(
  filters: TFilterItem[],
): TFilterItem[] {
  return filters.filter(getIsActiveFilter);
}

export function getActiveFiltersKey(filters: ColumnFilterItem[]) {
  return JSON.stringify(
    getActiveFilters(filters)
      .map((filter) =>
        JSON.stringify([filter.id, filter.operator, filter.value]),
      )
      .sort(),
  );
}

export function parseFilterDate(value: unknown): Date | undefined {
  if (value instanceof Date) return getValidDate(value);
  if (typeof value === "number") return getValidDate(new Date(value));
  if (typeof value !== "string" || value.trim() === "") return undefined;

  const text = value.trim();
  const match = CALENDAR_DATE_PATTERN.exec(text);
  if (match) {
    const [, year, month, day] = match.map(Number);
    if (year === undefined || month === undefined || day === undefined) {
      return undefined;
    }
    const date = new Date(year, month - 1, day);
    return date.getFullYear() === year &&
      date.getMonth() === month - 1 &&
      date.getDate() === day
      ? date
      : undefined;
  }

  const numeric = Number(text);
  return getValidDate(new Date(Number.isNaN(numeric) ? text : numeric));
}

export function formatFilterDate(date: Date) {
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${date.getFullYear()}-${month}-${day}`;
}

function getValidDate(date: Date) {
  return Number.isNaN(date.getTime()) ? undefined : date;
}

function normalizeFilterValues(
  variant: FilterVariant,
  operator: FilterOperator,
  values: string[],
) {
  if (operator !== "isBetween") return values;

  if (variant === "date") {
    const [start = "", end = ""] = values;
    const startTime = parseFilterDate(start)?.getTime();
    const endTime = parseFilterDate(end)?.getTime();
    return startTime !== undefined &&
      endTime !== undefined &&
      startTime > endTime
      ? [end, start]
      : [start, end];
  }

  if (variant !== "number") return values;

  const [start = "", end = ""] = values.map((value) => {
    const trimmed = value.trim();
    return trimmed === "" || Number.isNaN(Number(trimmed)) ? "" : trimmed;
  });

  return start !== "" && end !== "" && Number(start) > Number(end)
    ? [end, start]
    : [start, end];
}

function getFilterValueStringifier(variant: FilterVariant) {
  return variant === "date" ? stringifyFilterDate : stringifyFilterValue;
}

function stringifyFilterDate(value: unknown) {
  const date = parseFilterDate(value);
  return date ? formatFilterDate(date) : "";
}

export function getAriaSort(
  sorting: SortingState,
  columnId: string,
): React.AriaAttributes["aria-sort"] {
  const sort = sorting[0];
  if (sort?.id !== columnId) return undefined;
  return sort.desc ? "descending" : "ascending";
}

export function getVisibleSelectedRows<TData extends RowData>(
  table: Table<DataTableFeatures, TData>,
) {
  return table.getRowModel().rows.filter((row) => row.getIsSelected());
}

export function getResultStatusText<TData extends RowData>(
  table: Table<DataTableFeatures, TData>,
  pageIndex: number,
) {
  const pageCount = table.getPageCount();
  const pageNumber = formatCount(pageIndex + 1);
  const rowCount =
    table.options.rowCount ??
    (!table.options.manualPagination || (pageCount >= 0 && pageCount <= 1)
      ? table.getRowCount()
      : null);
  if (rowCount === 0 || pageCount === 0) return "No results";
  if (pageCount < 0) {
    if (rowCount !== null) {
      return `${pluralize(rowCount, "result")}, page ${pageNumber}`;
    }
    return table.getRowCount() === 0 ? "No results" : `Page ${pageNumber}`;
  }
  const page = `${pageNumber} of ${formatCount(pageCount)}`;
  if (rowCount === null) return `Page ${page}`;
  if (pageCount <= 1) return pluralize(rowCount, "result");
  return `${pluralize(rowCount, "result")}, page ${page}`;
}

// Dice's fixed sentence is the fallback; the apps pass their own translated
// one (`fallbackText`), so the notice is never English-only in a translated
// console.
export function getDataTableErrorMessage(error: unknown, fallbackText: string) {
  if (error instanceof Error && error.message) return error.message;
  if (typeof error === "string" && error) return error;
  return fallbackText;
}

export function getColumnPinningStyle<TData extends RowData>(
  column: Column<DataTableFeatures, TData>,
  isPinned = column.getIsPinned(),
): React.CSSProperties {
  return {
    insetInlineStart:
      isPinned === "start"
        ? `var(${getColumnVar(column.id, "offset")})`
        : undefined,
    insetInlineEnd:
      isPinned === "end"
        ? `var(${getColumnVar(column.id, "offset")})`
        : undefined,
    position: isPinned ? "sticky" : "relative",
    width: `var(${getColumnVar(column.id, "size")})`,
    zIndex: isPinned ? 20 : undefined,
  };
}

// `elasticColumnIds` is an EdgeR addition (the old grid's elastic columns):
// those columns get `auto` as the width variable, so the browser gives them
// what the table width leaves over. The minimum width keeps counting them at
// their nominal size, exactly as the old `data-grid` did.
export function getColumnSizingStyle<TData extends RowData>(
  table: Table<DataTableFeatures, TData>,
  elasticColumnIds?: readonly string[],
): React.CSSProperties {
  const isElastic = (columnId: string) =>
    elasticColumnIds?.includes(columnId) === true;
  const style: Record<string, string> = {
    minWidth: `${table
      .getVisibleLeafColumns()
      .reduce((sum, column) => sum + column.getSize(), 0)}px`,
  };

  for (const header of table.getFlatHeaders()) {
    style[getColumnVar(header.column.id, "size")] = isElastic(header.column.id)
      ? "auto"
      : `${header.getSize()}px`;
  }

  for (const { column } of table.getLeafHeaders()) {
    const isPinned = column.getIsPinned();
    if (!isPinned) continue;

    const offset =
      isPinned === "start" ? column.getStart("start") : column.getAfter("end");
    style[getColumnVar(column.id, "offset")] = `${offset}px`;
  }

  return style;
}

// The size/offset custom properties `getColumnSizingStyle` sets on the table;
// the header and cell renderers read them for their own width, so an elastic
// column (whose property is `auto`) needs no special case at the cell.
export function getColumnSizeVar(columnId: string) {
  return getColumnVar(columnId, "size");
}

function getColumnVar(columnId: string, property: "size" | "offset") {
  const name = columnId.replace(
    /[^a-zA-Z0-9-]/g,
    (char) => `_${char.codePointAt(0)?.toString(16)}_`,
  );
  return `--column-${name}-${property}`;
}

function pluralize(count: number, noun: string) {
  return `${formatCount(count)} ${noun}${count === 1 ? "" : "s"}`;
}

function formatCount(count: number) {
  return count.toLocaleString("en-US");
}

const dataTableFrames = new WeakMap<object, HTMLElement>();

export function setDataTableFrame(table: object, frame: HTMLElement | null) {
  if (frame) dataTableFrames.set(table, frame);
  else dataTableFrames.delete(table);
}

export function focusDataTableFrame(table: object) {
  dataTableFrames.get(table)?.focus({ preventScroll: true });
}
