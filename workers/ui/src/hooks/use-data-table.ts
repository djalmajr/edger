// Ported from the Dice UI `data-table` registry (use-data-table.ts), trimmed
// to the local mode EdgeR uses: the whole controlled-query machinery
// (`queryState`, `PendingQuery`, the debounce/settle timers, `mode: "server"`)
// exists only for URL-state tables fed by `data-table-config` and
// `data-table-parsers`, which we did not bring — every EdgeR screen filters
// and sorts on data it already has. Kept from the original: the status
// computation (loading / refreshing / error), the local rule that a sort or
// filter change returns to the first page (it lives in the filtering feature's
// own state updaters), and the layout effect that clamps a stale page to the
// last one when rows disappear under the current page. A partial controlled
// `state` (Dice's own controlled-query branch uses it the same way) flows
// through to `useTable`, which is how the console's persisted column choices
// stay React state owned by `column-visibility.tsx`.
import {
  type RowData,
  type TableOptions,
  type TableState,
  useTable,
} from "@tanstack/react-table";
import * as React from "react";

import type { DataTableFeatures } from "../lib/data-table-features";
import { dataTableFeatures } from "../lib/data-table-features";
import type { DataTableStatus } from "../lib/data-table-types";
import { DEFAULT_PAGE_SIZE_OPTIONS } from "../lib/data-table-utils";

const EMPTY_ROWS: never[] = [];

type ManagedTableOption =
  | "data"
  | "features"
  | "initialState"
  | "enableGlobalFilter"
  | "pageSizeOptions"
  | "manualFiltering"
  | "manualPagination"
  | "autoResetPageIndex"
  | "manualSorting"
  | "pageCount"
  | "rowCount"
  | "status"
  | "isFetching"
  | "error"
  | "onRetry";

interface UseDataTableProps<TData extends RowData>
  extends Omit<TableOptions<DataTableFeatures, TData>, ManagedTableOption> {
  data: readonly TData[] | undefined;
  /** A read in flight (`useQuery().isFetching`). It keeps an error quiet
   * while it retries; over settled rows it changes no DOM, because a console
   * that polls touches nothing on an equal answer. */
  isFetching?: boolean;
  error?: unknown;
  onRetry?: () => void;
  enableGlobalFilter?: boolean;
  pageSizeOptions?: readonly number[];
  initialState?: Partial<TableState<DataTableFeatures>>;
}

function useDataTable<TData extends RowData>({
  data,
  isFetching: isFetchingProp = false,
  error,
  onRetry,
  columns,
  initialState,
  enableGlobalFilter = false,
  pageSizeOptions = DEFAULT_PAGE_SIZE_OPTIONS,
  ...props
}: UseDataTableProps<TData>) {
  const hasError = error !== undefined && error !== null;
  const status = getDataTableStatus({
    hasData: data !== undefined,
    isFetching: isFetchingProp,
    hasError,
  });

  const table = useTable(
    {
      ...props,
      data: data ?? EMPTY_ROWS,
      features: dataTableFeatures,
      columns,
      enableGlobalFilter,
      pageSizeOptions,
      initialState,
      status,
      isFetching: isFetchingProp,
      error: hasError ? error : undefined,
      onRetry,
      // `autoResetPageIndex` would also reset the page when `data` changes.
      autoResetPageIndex: false,
    },
    selectTableState,
  );

  React.useLayoutEffect(() => {
    if (data === undefined || isFetchingProp) return;
    const lastPageIndex = Math.max(table.getPageCount() - 1, 0);
    if (table.state.pagination.pageIndex <= lastPageIndex) return;
    table.setPageIndex(lastPageIndex);
  });

  return { table };
}

interface DataTableStatusInput {
  hasData: boolean;
  isFetching: boolean;
  hasError: boolean;
}

function getDataTableStatus({
  hasData,
  isFetching,
  hasError,
}: DataTableStatusInput): DataTableStatus {
  if (hasError && !isFetching) return "error";
  if (!hasData) return "loading";
  // Deviation from the registry: a background refetch over settled rows does
  // NOT report `refreshing`. EdgeR consoles re-read every 5 s, and the app
  // contract (app-live-states) is that an equal answer changes no DOM — the
  // fade and `aria-busy` of the refreshing state would touch the table on
  // every poll; staleness is said by the screen's own notice. A refetch that
  // FAILS still goes to `error`: settled rows stay, faded, with the alert.
  return "idle";
}

function selectTableState(state: TableState<DataTableFeatures>) {
  return {
    columnFilters: state.columnFilters,
    globalFilter: state.globalFilter,
    joinOperator: state.joinOperator,
    pagination: state.pagination,
    sorting: state.sorting,
  };
}

export { useDataTable, type UseDataTableProps };
