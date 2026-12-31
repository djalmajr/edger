"use client";

// Ported from the Dice UI `data-table` registry (data-table.tsx). Deviations,
// each needed by an EdgeR rule (see `labels.tsx` for the text seam):
//  - the toolbar is not brought: the console screens keep their own search
//    inputs, and the registry's date/slider/faceted filters were dropped;
//  - `emptyText` (and `emptyTextOnError`) come from props, as the old
//    `data-grid` took them, and the error notice's fallback comes from the
//    labels;
//  - `onRowClick`, `rowLabel` and the keyboard activation (Enter/Space,
//    focusable row) are the old `data-grid`'s row-opening affordance, which
//    the registry leaves to per-screen cell content;
//  - `fixedLayout` and `elasticColumnIds` are the old grid's column layout:
//    without them the table lays out like a plain `<table>`, as the grids
//    that used no `fixedLayout` did;
//  - the pagination renders only when `paginated` is not turned off (the
//    WebIDE dashboard shows the whole list without page controls);
//  - the loading state says so in the open: the skeleton carries a visible
//    caption (labels.loading), where the registry hid it from the screen —
//    the grids this replaced always showed their loading text (EDG-225).
import { contains } from "@base-ui/utils/shadowDom";
import {
  type Cell,
  type ColumnPinningPosition,
  FlexRender,
  type Header,
  type ReactTable,
  type Row,
  type RowData,
  Subscribe,
  type TableState,
} from "@tanstack/react-table";
import * as React from "react";

import { Button } from "../ui/button";
import { Skeleton } from "../ui/skeleton";
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../ui/table";
import { cn } from "../../lib/utils";

import type { DataTableFeatures } from "../../lib/data-table-features";
import {
  focusDataTableFrame,
  getAriaSort,
  getColumnPinningStyle,
  getColumnSizingStyle,
  getDataTableErrorMessage,
  getVisibleSelectedRows,
  setDataTableFrame,
} from "../../lib/data-table-utils";
import { useDirection } from "./direction";
import { DataTablePagination } from "./data-table-pagination";
import { useDataTableLabels } from "./labels";

const RESULT_STATUS_DELAY_MS = 500;

interface DataTableProps<TData extends RowData>
  extends React.ComponentProps<"div"> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
  actionBar?: React.ReactNode;
  onEscapeKeyDown?: (event: KeyboardEvent) => void;
  stickyHeader?: boolean;
  /** Text of the row shown in place of an empty result. */
  emptyText: React.ReactNode;
  /** Text when the result is empty because nothing loaded; defaults to
   * `emptyText`, like the old grid (whose screens folded both into one). */
  emptyTextOnError?: React.ReactNode;
  /** Row activation of the old grid: the whole row opens, by mouse or
   * keyboard. */
  onRowClick?: (row: TData) => void;
  /** Accessible name of the row when it opens (the old grid's `rowLabel`). */
  rowLabel?: (row: TData) => string;
  onRowKeyDown?: (event: React.KeyboardEvent<HTMLTableRowElement>) => void;
  /** The fixed column layout of the old grid: sizes in px from the column
   * definitions, `auto` for the elastic ones. */
  fixedLayout?: boolean;
  elasticColumnIds?: readonly string[];
  /** False renders no pagination at all. */
  paginated?: boolean;
}

export function DataTable<TData extends RowData>({
  table,
  actionBar,
  onEscapeKeyDown,
  stickyHeader = false,
  children,
  className,
  emptyText,
  emptyTextOnError,
  onRowClick,
  rowLabel,
  onRowKeyDown,
  fixedLayout = false,
  elasticColumnIds,
  paginated = true,
  "aria-label": ariaLabel,
  "aria-labelledby": ariaLabelledBy,
  ...props
}: DataTableProps<TData>) {
  const labels = useDataTableLabels();
  const dir = useDirection();
  const status = table.options.status ?? "idle";
  const onRetry = table.options.onRetry;
  const errorMessage =
    table.options.error === undefined
      ? null
      : getDataTableErrorMessage(table.options.error, labels.errorFallback);

  function onRetryClick() {
    onRetry?.();
    focusDataTableFrame(table);
  }

  function onTableKeyDown(event: React.KeyboardEvent<HTMLDivElement>) {
    const nativeEvent = event.nativeEvent;
    if (event.key !== "Escape" || nativeEvent.defaultPrevented) return;
    if (
      !(event.target instanceof Element) ||
      !contains(event.currentTarget, event.target)
    ) {
      return;
    }

    const selectedRowIds = getVisibleSelectedRows(table).map((row) => row.id);
    if (selectedRowIds.length === 0) return;

    onEscapeKeyDown?.(nativeEvent);
    if (nativeEvent.defaultPrevented) return;

    event.preventDefault();
    table.setRowSelection((prev) => {
      const next = { ...prev };
      for (const rowId of selectedRowIds) delete next[rowId];
      return next;
    });
  }

  return (
    <div
      data-slot="data-grid"
      dir={dir}
      className={cn("flex w-full flex-col gap-2.5 overflow-auto", className)}
      {...props}
    >
      {children}
      {errorMessage !== null ? (
        <DataTableErrorNotice
          message={errorMessage}
          isRetrying={status !== "error"}
          onRetry={onRetry ? onRetryClick : undefined}
          retryText={labels.retry}
        />
      ) : null}
      <div
        ref={(frame) => setDataTableFrame(table, frame)}
        data-slot="data-table-frame"
        tabIndex={-1}
        className={cn(
          "relative isolate rounded-md border outline-none focus-visible:ring-3 focus-visible:ring-ring/50",
          stickyHeader
            ? "min-h-0 scroll-pt-10 overflow-auto [&:has(thead>tr:nth-child(2))]:scroll-pt-20 [&:has(thead>tr:nth-child(3))]:scroll-pt-30 [&>[data-slot=table-container]]:overflow-visible"
            : "overflow-hidden",
        )}
        onKeyDown={onTableKeyDown}
      >
        <DataTableLayout
          table={table}
          fixedLayout={fixedLayout}
          elasticColumnIds={elasticColumnIds}
          aria-label={ariaLabel}
          aria-labelledby={ariaLabelledBy}
          aria-busy={status === "loading" || status === "refreshing"}
        >
          <DataTableHeader
            table={table}
            stickyHeader={stickyHeader}
            fixedLayout={fixedLayout}
          />
          <DataTableBody
            table={table}
            emptyText={emptyText}
            emptyTextOnError={emptyTextOnError ?? emptyText}
            onRowClick={onRowClick}
            rowLabel={rowLabel}
            onRowKeyDown={onRowKeyDown}
            fixedLayout={fixedLayout}
          />
        </DataTableLayout>
      </div>
      <DataTableResultStatus table={table} />
      {/* Deviation from the Dice original: the alert region exists only while
          it has the error to say. An empty `role="alert"` node would be one
          more alert region for the screens, which count the document's alerts
          (the console's `alerts()` collector) to pin their own states. */}
      {status === "error" && errorMessage ? (
        <div role="alert" className="sr-only">{errorMessage}</div>
      ) : null}
      <div className="flex flex-col gap-2.5">
        {paginated ? <DataTablePagination table={table} /> : null}
        {actionBar ? (
          <DataTableActionBar table={table} actionBar={actionBar} />
        ) : null}
      </div>
    </div>
  );
}

interface DataTableLayoutProps<TData extends RowData> extends Pick<
  React.ComponentProps<"table">,
  "aria-label" | "aria-labelledby" | "aria-busy"
> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
  fixedLayout: boolean;
  elasticColumnIds?: readonly string[];
  children: React.ReactNode;
}

function DataTableLayout<TData extends RowData>({
  table,
  fixedLayout,
  elasticColumnIds,
  children,
  ...props
}: DataTableLayoutProps<TData>) {
  return (
    <table.Subscribe selector={selectLayoutState}>
      {() => (
        <Table
          className={cn(fixedLayout && "table-fixed w-full")}
          style={
            fixedLayout
              ? {
                  ...getColumnSizingStyle(table, elasticColumnIds),
                  tableLayout: "fixed",
                }
              : undefined
          }
          {...props}
        >
          {children}
        </Table>
      )}
    </table.Subscribe>
  );
}

interface DataTableHeaderProps<TData extends RowData> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
  stickyHeader: boolean;
  fixedLayout: boolean;
}

function DataTableHeader<TData extends RowData>({
  table,
  stickyHeader,
  fixedLayout,
}: DataTableHeaderProps<TData>) {
  return (
    <table.Subscribe selector={selectHeaderState}>
      {() => (
        <TableHeader
          className={cn(
            stickyHeader &&
              "sticky top-0 z-30 bg-background [&_th]:shadow-[inset_0_-1px_0_var(--border)] [&_tr]:border-b-0",
          )}
        >
          {table.getHeaderGroups().map((headerGroup) => (
            <TableRow key={headerGroup.id} className="group/row">
              {headerGroup.headers.map((header) => (
                <DataTableHeadCell
                  key={header.id}
                  header={header}
                  pinned={header.column.getIsPinned()}
                  fixedLayout={fixedLayout}
                />
              ))}
            </TableRow>
          ))}
        </TableHeader>
      )}
    </table.Subscribe>
  );
}

interface DataTableHeadCellProps<TData extends RowData> {
  header: Header<DataTableFeatures, TData>;
  pinned: ColumnPinningPosition;
  fixedLayout: boolean;
}

function DataTableHeadCell<TData extends RowData>({
  header,
  pinned,
  fixedLayout,
}: DataTableHeadCellProps<TData>) {
  return (
    <Subscribe
      source={header.column.table.atoms.sorting}
      selector={(sorting) => getAriaSort(sorting, header.column.id)}
    >
      {(ariaSort) => (
        <TableHead
          aria-sort={ariaSort}
          colSpan={header.colSpan}
          className={getCellClassName(pinned)}
          style={
            fixedLayout
              ? getColumnPinningStyle(header.column, pinned)
              : undefined
          }
        >
          {header.isPlaceholder ? null : <FlexRender header={header} />}
        </TableHead>
      )}
    </Subscribe>
  );
}

function getCellClassName(pinned: ColumnPinningPosition) {
  return pinned
    ? "overflow-hidden bg-background transition-colors group-hover/row:bg-[color-mix(in_srgb,var(--muted)_50%,var(--background))] group-has-aria-expanded/row:bg-[color-mix(in_srgb,var(--muted)_50%,var(--background))] group-data-[state=selected]/row:bg-muted"
    : "overflow-hidden";
}

interface DataTableBodyProps<TData extends RowData> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
  emptyText: React.ReactNode;
  emptyTextOnError: React.ReactNode;
  onRowClick?: (row: TData) => void;
  rowLabel?: (row: TData) => string;
  onRowKeyDown?: (event: React.KeyboardEvent<HTMLTableRowElement>) => void;
  fixedLayout: boolean;
}

function DataTableBody<TData extends RowData>({
  table,
  emptyText,
  emptyTextOnError,
  onRowClick,
  rowLabel,
  onRowKeyDown,
  fixedLayout,
}: DataTableBodyProps<TData>) {
  const rows = table.getRowModel().rows;
  const status = table.options.status ?? "idle";

  if (status === "loading") {
    return <DataTableSkeletonBody table={table} />;
  }

  const bodyClassName = cn(
    "transition-opacity",
    status === "refreshing" &&
      (table.options.isFetching !== false ||
        table.options.error !== undefined) &&
      "opacity-60 delay-200 starting:opacity-100",
  );

  if (!rows.length) {
    return (
      <Subscribe source={table.atoms.columnVisibility}>
        {() => (
          <TableBody className={bodyClassName}>
            <TableRow>
              <TableCell
                colSpan={table.getVisibleLeafColumns().length || 1}
                className="h-24 text-center text-muted-foreground"
              >
                {status === "error" ? emptyTextOnError : emptyText}
              </TableCell>
            </TableRow>
          </TableBody>
        )}
      </Subscribe>
    );
  }

  return (
    <TableBody
      className={cn(bodyClassName, status === "error" && "opacity-60")}
    >
      {rows.map((row) => (
        <DataTableRow
          key={row.id}
          row={row}
          onRowClick={onRowClick}
          rowLabel={rowLabel}
          onRowKeyDown={onRowKeyDown}
          fixedLayout={fixedLayout}
        />
      ))}
    </TableBody>
  );
}

interface DataTableResultStatusProps<TData extends RowData> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
}

function DataTableResultStatus<TData extends RowData>({
  table,
}: DataTableResultStatusProps<TData>) {
  const labels = useDataTableLabels();
  return (
    <table.Subscribe
      selector={(state) => ({
        pageIndex: state.pagination.pageIndex,
        // The row models recompute with the pagination state, so re-reading
        // the counts in the child is enough for the text to be current.
        version: table.getRowCount(),
      })}
    >
      {({ pageIndex }) => (
        <DataTableResultStatusText
          text={labels.statusText(table, pageIndex)}
          isSettled={(table.options.status ?? "idle") === "idle"}
        />
      )}
    </table.Subscribe>
  );
}

interface DataTableResultStatusTextProps {
  text: string;
  isSettled: boolean;
}

interface ResultStatus {
  text: string;
  isSpoken: boolean;
}

function DataTableResultStatusText({
  text,
  isSettled,
}: DataTableResultStatusTextProps) {
  const [status, setStatus] = React.useState<ResultStatus | null>(
    isSettled ? { text, isSpoken: true } : null,
  );

  React.useEffect(() => {
    if (!isSettled) return;
    const timer = setTimeout(
      () =>
        setStatus((previous) => {
          if (previous === null) return { text, isSpoken: false };
          return previous.text === text ? previous : { text, isSpoken: true };
        }),
      RESULT_STATUS_DELAY_MS,
    );
    return () => clearTimeout(timer);
  }, [text, isSettled]);

  return (
    <div role="status" className="sr-only">
      {status?.isSpoken ? status.text : ""}
    </div>
  );
}

interface DataTableErrorNoticeProps {
  message: string;
  isRetrying: boolean;
  onRetry: (() => void) | undefined;
  retryText: string;
}

function DataTableErrorNotice({
  message,
  isRetrying,
  onRetry,
  retryText,
}: DataTableErrorNoticeProps) {
  return (
    <div
      data-slot="data-table-error"
      className="flex items-center justify-between gap-2 rounded-md border border-destructive/50 px-3 py-2 text-sm text-destructive"
    >
      <p aria-hidden="true">{message}</p>
      {onRetry ? (
        <Button
          variant="outline"
          size="sm"
          disabled={isRetrying}
          onClick={onRetry}
        >
          {retryText}
        </Button>
      ) : null}
    </div>
  );
}

interface DataTableSkeletonBodyProps<TData extends RowData> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
}

function DataTableSkeletonBody<TData extends RowData>({
  table,
}: DataTableSkeletonBodyProps<TData>) {
  const labels = useDataTableLabels();
  return (
    <table.Subscribe selector={selectSkeletonState}>
      {({ pageSize }) => (
        <>
          {/* The caption is the table saying what it is doing, visible and
              not only spoken: the grids this table replaced showed their
              loading text in the body (EDG-225, review F4). It sits OUT of
              the aria-hidden skeleton so it stays in the tree. */}
          <TableCaption className="caption-bottom px-2 py-2 text-center text-sm text-muted-foreground">
            {labels.loading}
          </TableCaption>
          <TableBody aria-hidden="true">
            {Array.from({ length: pageSize }, (_, rowIndex) => (
              <TableRow key={rowIndex}>
                {table.getVisibleLeafColumns().map((column) => (
                  <TableCell key={column.id}>
                    <Skeleton className="h-5 w-full" />
                  </TableCell>
                ))}
              </TableRow>
            ))}
          </TableBody>
        </>
      )}
    </table.Subscribe>
  );
}

interface DataTableActionBarProps<TData extends RowData> {
  table: ReactTable<DataTableFeatures, TData, unknown>;
  actionBar: React.ReactNode;
}

function DataTableActionBar<TData extends RowData>({
  table,
  actionBar,
}: DataTableActionBarProps<TData>) {
  return (
    <table.Subscribe selector={() => getVisibleSelectedRows(table).length > 0}>
      {(hasVisibleSelectedRows) => (hasVisibleSelectedRows ? actionBar : null)}
    </table.Subscribe>
  );
}

interface DataTableRowProps<TData extends RowData> {
  row: Row<DataTableFeatures, TData>;
  onRowClick?: (row: TData) => void;
  rowLabel?: (row: TData) => string;
  onRowKeyDown?: (event: React.KeyboardEvent<HTMLTableRowElement>) => void;
  fixedLayout: boolean;
}

const DataTableRow = React.memo(DataTableRowImpl) as typeof DataTableRowImpl;

function DataTableRowImpl<TData extends RowData>({
  row,
  onRowClick,
  rowLabel,
  onRowKeyDown,
  fixedLayout,
}: DataTableRowProps<TData>) {
  return (
    <Subscribe
      source={row.table.store}
      selector={(state) => ({
        columnOrder: state.columnOrder,
        columnPinning: state.columnPinning,
        columnVisibility: state.columnVisibility,
        isSelected: state.rowSelection[row.id] === true,
      })}
    >
      {({ isSelected }) => {
        const cells = row.getVisibleCells();
        const rowHeaderId = (
          cells.find((cell) => cell.column.accessorFn) ?? cells[0]
        )?.id;

        return (
          <TableRow
            aria-label={rowLabel?.(row.original)}
            className={cn(
              "group/row",
              onRowClick &&
                "cursor-pointer focus-visible:bg-muted focus-visible:outline-none",
            )}
            data-state={isSelected ? "selected" : undefined}
            onClick={() => onRowClick?.(row.original)}
            onKeyDown={(event) => {
              onRowKeyDown?.(event);
              if (!onRowClick || !["Enter", " "].includes(event.key)) return;
              event.preventDefault();
              onRowClick(row.original);
            }}
            tabIndex={onRowClick ? 0 : undefined}
          >
            {cells.map((cell) => (
              <DataTableCell
                key={cell.id}
                cell={cell}
                pinned={cell.column.getIsPinned()}
                isRowHeader={cell.id === rowHeaderId}
                fixedLayout={fixedLayout}
              />
            ))}
          </TableRow>
        );
      }}
    </Subscribe>
  );
}

interface DataTableCellProps<TData extends RowData> {
  cell: Cell<DataTableFeatures, TData>;
  pinned: ColumnPinningPosition;
  isRowHeader: boolean;
  fixedLayout: boolean;
}

const DataTableCell = React.memo(DataTableCellImpl) as typeof DataTableCellImpl;

function DataTableCellImpl<TData extends RowData>({
  cell,
  pinned,
  isRowHeader,
  fixedLayout,
}: DataTableCellProps<TData>) {
  // The width comes from the size custom property the table carries (an
  // elastic column's property is `auto`, so the browser gives it what the
  // fixed columns leave over — the old grid's `elasticColumnIds`).
  const style = fixedLayout
    ? getColumnPinningStyle(cell.column, pinned)
    : undefined;

  if (isRowHeader) {
    return (
      <th
        data-slot="table-cell"
        scope="row"
        className={cn(
          "p-2 text-start align-middle font-normal whitespace-nowrap [&:has([role=checkbox])]:pe-0",
          getCellClassName(pinned),
        )}
        style={style}
      >
        <FlexRender cell={cell} />
      </th>
    );
  }

  return (
    <TableCell className={getCellClassName(pinned)} style={style}>
      <FlexRender cell={cell} />
    </TableCell>
  );
}

function selectLayoutState(state: TableState<DataTableFeatures>) {
  return {
    columnOrder: state.columnOrder,
    columnPinning: state.columnPinning,
    columnSizing: state.columnSizing,
    columnVisibility: state.columnVisibility,
  };
}

function selectSkeletonState(state: TableState<DataTableFeatures>) {
  return {
    columnOrder: state.columnOrder,
    columnVisibility: state.columnVisibility,
    pageSize: state.pagination.pageSize,
  };
}

function selectHeaderState(state: TableState<DataTableFeatures>) {
  return {
    columnOrder: state.columnOrder,
    columnPinning: state.columnPinning,
    columnVisibility: state.columnVisibility,
  };
}
