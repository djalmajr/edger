// The console's seam to the shared Data Table of `@edger/ui` (EDG-225).
// The screens keep the old `data-grid.tsx` surface — `DataGrid` with its
// `emptyText` / row-opening props, `DataGridColumnHeader`, the page size
// defaults — and this file is the only place that knows the table's person
// -visible text: every string the table speaks or announces comes from the
// console dictionary in the three languages, over Dice's English defaults.
import { DataTable } from "@edger/ui/components/data-table/data-table";
import { DataTableColumnHeader } from "@edger/ui/components/data-table/data-table-column-header";
import {
  DataTableLabelsProvider,
  type DataTableLabels,
} from "@edger/ui/components/data-table/labels";
import { useDataTable } from "@edger/ui/hooks/use-data-table";
import type { DataTableFeatures } from "@edger/ui/lib/data-table-features";
import type { DataTableColumnDef } from "@edger/ui/lib/data-table-types";
import {
  DEFAULT_PAGE_SIZE,
  DEFAULT_PAGE_SIZE_OPTIONS,
} from "@edger/ui/lib/data-table-utils";
import type { ReactTable, RowData } from "@tanstack/react-table";
import * as React from "react";

import { fill, useI18n } from "../lib/i18n";

export { useDataTable };
export type { DataTableColumnDef };
export { DataTableColumnHeader as DataGridColumnHeader };
export { DEFAULT_PAGE_SIZE, DEFAULT_PAGE_SIZE_OPTIONS };

/** The table handle the screens pass back to `DataGrid`; v9's table object
 * with the console's feature bundle. */
type DataTableHandle<TData extends RowData> = ReactTable<
  DataTableFeatures,
  TData,
  unknown
>;

/** The content of a card whose table goes from side to side: the table gives its
 * frame to the card, and everything else keeps the space of a card. */
export const TABLE_CARD_CONTENT =
  "space-y-3 px-0 [&>:not([data-slot=data-grid])]:px-4 [&>:not([data-slot=data-grid])]:pt-3 [&>:not([data-slot=data-grid]):last-child]:pb-3 [&_[data-slot=data-table-frame]]:rounded-none [&_[data-slot=data-table-frame]]:border-0 [&_[data-slot=data-grid]]:gap-0 [&_[data-slot=data-table-pagination]]:border-t [&_[data-slot=data-table-pagination]]:px-4 [&_[data-slot=data-table-pagination]]:py-3 [&_td:first-child]:pl-4 [&_td:last-child]:pr-4 [&_th:first-child]:pl-4 [&_th:last-child]:pr-4";

interface DataGridProps<TData extends RowData> {
  /** Column that absorbs the leftover width under `fixedLayout` (old grid). */
  elasticColumnId?: string;
  elasticColumnIds?: readonly string[];
  emptyText: React.ReactNode;
  /** Text when the result is empty because the read failed; defaults to
   * `emptyText`, as the old grid folded both into one. */
  emptyTextOnError?: React.ReactNode;
  fixedLayout?: boolean;
  onRowClick?: (row: TData) => void;
  rowLabel?: (row: TData) => string;
  table: DataTableHandle<TData>;
  /** False renders no pagination at all. */
  paginated?: boolean;
}

export function DataGrid<TData extends RowData>({
  elasticColumnId,
  elasticColumnIds,
  ...props
}: DataGridProps<TData>) {
  const labels = useDataTableLabels();
  return (
    <DataTableLabelsProvider labels={labels}>
      <DataTable
        {...props}
        elasticColumnIds={
          elasticColumnIds ?? (elasticColumnId ? [elasticColumnId] : undefined)
        }
      />
    </DataTableLabelsProvider>
  );
}

// Built with the locale as the only source: the provider memoizes per field,
// so a fresh object each render re-renders nothing that a locale change does
// not need.
function useDataTableLabels(): DataTableLabels {
  const { locale, plural, t } = useI18n();
  return React.useMemo(
    () => ({
      loading: t("grid.loading"),
      retry: t("live.retry"),
      errorFallback: t("grid.errorFallback"),
      firstPage: t("grid.firstPage"),
      previousPage: t("grid.previousPage"),
      nextPage: t("grid.nextPage"),
      lastPage: t("grid.lastPage"),
      rowsPerPage: t("grid.rowsPerPage"),
      page: (page, pageCount) =>
        fill(t("grid.pageSummary"), { count: pageCount, page }),
      rowsSelected: (count, hiddenCount) =>
        plural(count, "grid.selectedOne", "grid.selectedOther") +
        (hiddenCount > 0
          ? ` (${fill(t("grid.selectedHidden"), { count: hiddenCount })})`
          : ""),
      // Dice's `getResultStatusText` in the console's words: the count reads
      // as the screen's own plural, and only the reachable variants of the
      // local table (the row count and page count are always known).
      statusText: (table, pageIndex) => {
        const rowCount = table.getRowCount();
        const pageCount = table.getPageCount();
        if (rowCount === 0 || pageCount === 0) return t("grid.statusNone");
        const results = plural(
          rowCount,
          "grid.countOne",
          "grid.countOther",
        );
        if (pageCount <= 1) return results;
        return fill(t("grid.statusPage"), {
          pages: new Intl.NumberFormat(locale).format(pageCount),
          page: new Intl.NumberFormat(locale).format(pageIndex + 1),
          results,
        });
      },
    }),
    // `t` and `plural` are recreated with the locale by the provider.
    // eslint-disable-next-line react-hooks/exhaustive-deps -- locale is the input
    [locale],
  );
}
