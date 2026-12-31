"use client";

// Ported from the Dice UI `data-table` registry
// (data-table-pagination.tsx). Deviations, each needed by an EdgeR rule:
//  - every string comes from the labels context, not fixed English;
//  - a table whose result fits one page shows no page controls (the old
//    EdgeR grids only ever had them when there was more than one page), but
//    the row-count live region of the table still announces the result;
//  - the "N rows selected" status only appears when rows are actually
//    selected: EdgeR's tables have no selection column today.
//  - the icons are EdgeR's lucide barrel, not the registry's placeholder.
import type { ReactTable, RowData } from "@tanstack/react-table";

import { Button } from "../ui/button";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "../ui/select";
import {
  ChevronLeftIcon,
  ChevronRightIcon,
  ChevronsLeftIcon,
  ChevronsRightIcon,
} from "../../icons/lucide";
import { cn } from "../../lib/utils";
import * as React from "react";

import type { DataTableFeatures } from "../../lib/data-table-features";
import {
  DEFAULT_PAGE_SIZE_OPTIONS,
  focusDataTableFrame,
  getVisibleSelectedRows,
} from "../../lib/data-table-utils";
import { useDirection } from "./direction";
import { useDataTableLabels } from "./labels";

interface DataTablePaginationProps<TData extends RowData>
  extends React.ComponentProps<"div"> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
}

export function DataTablePagination<TData extends RowData>({
  table,
  className,
  ...props
}: DataTablePaginationProps<TData>) {
  return (
    <table.Subscribe
      selector={(state) => ({
        pageIndex: state.pagination.pageIndex,
        pageSize: state.pagination.pageSize,
        selectedRowCount: table.getSelectedRowIds().length,
        visibleSelectedRowCount: getVisibleSelectedRows(table).length,
      })}
    >
      {({ pageIndex, pageSize, selectedRowCount, visibleSelectedRowCount }) => (
        <DataTablePaginationContent
          table={table}
          pageIndex={pageIndex}
          pageSize={pageSize}
          selectedRowCount={selectedRowCount}
          visibleSelectedRowCount={visibleSelectedRowCount}
          pageSizeOptions={
            table.options.pageSizeOptions ?? DEFAULT_PAGE_SIZE_OPTIONS
          }
          className={className}
          {...props}
        />
      )}
    </table.Subscribe>
  );
}

interface DataTablePaginationContentProps<TData extends RowData>
  extends React.ComponentProps<"div"> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
  pageIndex: number;
  pageSize: number;
  selectedRowCount: number;
  visibleSelectedRowCount: number;
  pageSizeOptions: readonly number[];
}

function DataTablePaginationContent<TData extends RowData>({
  table,
  pageIndex,
  pageSize,
  selectedRowCount,
  visibleSelectedRowCount,
  pageSizeOptions,
  className,
  ...props
}: DataTablePaginationContentProps<TData>) {
  const labels = useDataTableLabels();
  const pageSizeLabelId = React.useId();
  const pagerRef = React.useRef<HTMLDivElement>(null);
  React.useLayoutEffect(() => {
    if (pagerRef.current?.querySelector(":focus:disabled")) {
      focusDataTableFrame(table);
    }
  });

  const sizeOptions = pageSizeOptions.includes(pageSize)
    ? pageSizeOptions
    : [...pageSizeOptions, pageSize].sort((a, b) => a - b);
  const knownPageCount = table.getPageCount();
  const pageCount = Math.max(knownPageCount, 1);
  const isLoading = table.options.status === "loading";
  const canPreviousPage = !isLoading && table.getCanPreviousPage();
  const canNextPage =
    !isLoading &&
    table.getCanNextPage() &&
    (knownPageCount >= 0 || table.getRowModel().rows.length > 0);
  const canLastPage = canNextPage && knownPageCount >= 0;
  const dir = useDirection();

  // One page is the whole result: the controls would only sit there. During
  // the first load the page count is not known yet, so they stay.
  const status = table.options.status ?? "idle";
  if (
    !isLoading &&
    (status === "idle" || status === "error") &&
    knownPageCount <= 1
  ) {
    return null;
  }

  const hiddenSelectedRowCount = selectedRowCount - visibleSelectedRowCount;

  return (
    <div
      data-slot="data-table-pagination"
      className={cn(
        "flex w-full flex-col-reverse items-center justify-between gap-4 overflow-auto p-1 sm:flex-row sm:gap-8",
        className,
      )}
      {...props}
    >
      {selectedRowCount > 0 ? (
        <div
          role="status"
          className="flex-1 text-sm whitespace-nowrap text-muted-foreground"
        >
          {labels.rowsSelected(selectedRowCount, hiddenSelectedRowCount)}
        </div>
      ) : (
        <div className="flex-1" />
      )}
      <div className="flex flex-col-reverse items-center gap-4 sm:flex-row sm:gap-6 lg:gap-8">
        <div className="flex items-center gap-2">
          <p
            id={pageSizeLabelId}
            className="text-sm font-medium whitespace-nowrap"
          >
            {labels.rowsPerPage}
          </p>
          <Select
            disabled={isLoading}
            value={`${pageSize}`}
            onValueChange={(value) => {
              if (value == null) return;
              table.setPageSize(Number(value));
            }}
          >
            <SelectTrigger aria-labelledby={pageSizeLabelId} className="w-18">
              <SelectValue placeholder={pageSize} />
            </SelectTrigger>
            <SelectContent side="top" dir={dir}>
              <SelectGroup>
                {sizeOptions.map((size) => (
                  <SelectItem key={size} value={`${size}`}>
                    {size}
                  </SelectItem>
                ))}
              </SelectGroup>
            </SelectContent>
          </Select>
        </div>
        <div className="flex items-center justify-center text-sm font-medium">
          {labels.page(pageIndex + 1, pageCount)}
        </div>
        <div ref={pagerRef} className="flex items-center gap-2">
          <Button
            aria-label={labels.firstPage}
            variant="outline"
            size="icon"
            className="hidden lg:flex"
            onClick={() => table.setPageIndex(0)}
            disabled={!canPreviousPage}
          >
            <ChevronsLeftIcon className="rtl:rotate-180" />
          </Button>
          <Button
            aria-label={labels.previousPage}
            variant="outline"
            size="icon"
            onClick={() => table.previousPage()}
            disabled={!canPreviousPage}
          >
            <ChevronLeftIcon className="rtl:rotate-180" />
          </Button>
          <Button
            aria-label={labels.nextPage}
            variant="outline"
            size="icon"
            onClick={() => table.nextPage()}
            disabled={!canNextPage}
          >
            <ChevronRightIcon className="rtl:rotate-180" />
          </Button>
          <Button
            aria-label={labels.lastPage}
            variant="outline"
            size="icon"
            className="hidden lg:flex"
            onClick={() => table.setPageIndex(pageCount - 1)}
            disabled={!canLastPage}
          >
            <ChevronsRightIcon className="rtl:rotate-180" />
          </Button>
        </div>
      </div>
    </div>
  );
}
