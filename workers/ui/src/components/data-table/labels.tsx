// EdgeR addition to the Dice UI `data-table` port: the registry ships fixed
// English screen text; the shared components must stay translatable for the
// console's three languages, and the `@edger/ui` package has no i18n of its
// own. Every person-visible string the table speaks goes through this
// context; the defaults are Dice's original English, which the WebIDE (an
// English-only app) uses as is, while the console provides all three
// languages from its own dictionary.
import type { RowData, Table } from "@tanstack/react-table";
import * as React from "react";

import type { DataTableFeatures } from "../../lib/data-table-features";
import { getResultStatusText } from "../../lib/data-table-utils";

type ResultStatusFormatter = <TData extends RowData>(
  table: Table<DataTableFeatures, TData>,
  pageIndex: number,
) => string;

interface DataTableLabels {
  /** Skeleton: what the table is doing while the rows arrive. */
  loading: string;
  /** Error notice: retry button. */
  retry: string;
  /** Error notice: shown when the failure carries no message. */
  errorFallback: string;
  firstPage: string;
  previousPage: string;
  nextPage: string;
  lastPage: string;
  rowsPerPage: string;
  /** Pagination: "Page {page} of {pageCount}". */
  page: (page: number, pageCount: number) => string;
  /** Pagination: "N rows selected" with how many are off-screen. */
  rowsSelected: (count: number, hiddenCount: number) => string;
  /** Live region: the row-count announcement of the current result. */
  statusText: ResultStatusFormatter;
}

// Dice's own strings, kept as the default so a table without a provider
// behaves exactly like the registry component.
const defaultLabels: DataTableLabels = {
  loading: "Loading table…",
  retry: "Retry",
  errorFallback: "The rows couldn't be loaded.",
  firstPage: "Go to first page",
  previousPage: "Go to previous page",
  nextPage: "Go to next page",
  lastPage: "Go to last page",
  rowsPerPage: "Rows per page",
  page: (page, pageCount) => `Page ${page} of ${pageCount}`,
  rowsSelected: (count, hiddenCount) =>
    `${count.toLocaleString()} ${count === 1 ? "row" : "rows"} selected${
      hiddenCount > 0
        ? ` (${hiddenCount.toLocaleString()} not shown)`
        : ""
    }.`,
  statusText: getResultStatusText,
};

const DataTableLabelsContext =
  React.createContext<DataTableLabels>(defaultLabels);

function DataTableLabelsProvider({
  labels,
  children,
}: {
  labels: Partial<DataTableLabels>;
  children: React.ReactNode;
}) {
  const value = React.useMemo(
    () => ({ ...defaultLabels, ...labels }),
    // The apps pass a fresh object on every render: spread over the defaults
    // by field so a caller without one stable object never re-renders twice
    // and never loses a field it forgot to translate.
    // eslint-disable-next-line react-hooks/exhaustive-deps -- primitive fields are compared below
    [
      labels.loading,
      labels.retry,
      labels.errorFallback,
      labels.firstPage,
      labels.previousPage,
      labels.nextPage,
      labels.lastPage,
      labels.rowsPerPage,
      labels.page,
      labels.rowsSelected,
      labels.statusText,
    ],
  );
  return (
    <DataTableLabelsContext.Provider value={value}>
      {children}
    </DataTableLabelsContext.Provider>
  );
}

function useDataTableLabels() {
  return React.useContext(DataTableLabelsContext);
}

export {
  DataTableLabelsProvider,
  useDataTableLabels,
  type DataTableLabels,
};
