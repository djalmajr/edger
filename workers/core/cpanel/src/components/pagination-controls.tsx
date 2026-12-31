// The pagination row of the workers list on the apps page. That list is hand
// markup with its own page state — it is not a Data Table — so it keeps its
// own controls, moved here from the old `data-grid.tsx` when the grids moved
// to the shared table (EDG-225). The tables that ARE the shared table get
// their pagination from `@edger/ui`.
import { Button } from "@edger/ui/components/ui/button";
import { Combobox } from "@edger/ui/components/ui/combobox";
import {
  ChevronLeftIcon,
  ChevronRightIcon,
  ChevronsLeftIcon,
  ChevronsRightIcon,
} from "@edger/ui/icons/lucide";

import { fill, useI18n } from "../lib/i18n";

const PAGE_SIZE_OPTIONS = [15, 30, 60] as const;

export function PaginationControls({
  canNextPage,
  canPreviousPage,
  onFirstPage,
  onLastPage,
  onNextPage,
  onPageSizeChange,
  onPreviousPage,
  pageCount,
  pageIndex,
  pageSize,
}: {
  canNextPage: boolean;
  canPreviousPage: boolean;
  onFirstPage(): void;
  onLastPage(): void;
  onNextPage(): void;
  onPageSizeChange(value: number): void;
  onPreviousPage(): void;
  pageCount: number;
  pageIndex: number;
  pageSize: number;
}) {
  const { t } = useI18n();
  const labels = {
    firstPage: t("grid.firstPage"),
    lastPage: t("grid.lastPage"),
    nextPage: t("grid.nextPage"),
    pageSummary: fill(t("grid.pageSummary"), {
      count: pageCount,
      page: pageIndex + 1,
    }),
    previousPage: t("grid.previousPage"),
    rowsPerPage: t("grid.rowsPerPage"),
  };
  const sizeOptions = PAGE_SIZE_OPTIONS.map((value) => ({
    label: String(value),
    value: String(value),
  }));
  return (
    <div className="flex w-full flex-wrap items-center justify-end gap-3 overflow-auto p-1 sm:gap-4">
      <div className="font-medium text-sm">{labels.pageSummary}</div>
      <div className="flex items-center gap-2">
        <Button
          aria-label={labels.firstPage}
          className="hidden size-8 lg:inline-flex"
          disabled={!canPreviousPage}
          onClick={onFirstPage}
          size="icon-sm"
          variant="outline"
        >
          <ChevronsLeftIcon />
        </Button>
        <Button
          aria-label={labels.previousPage}
          className="size-8"
          disabled={!canPreviousPage}
          onClick={onPreviousPage}
          size="icon-sm"
          variant="outline"
        >
          <ChevronLeftIcon />
        </Button>
        <Button
          aria-label={labels.nextPage}
          className="size-8"
          disabled={!canNextPage}
          onClick={onNextPage}
          size="icon-sm"
          variant="outline"
        >
          <ChevronRightIcon />
        </Button>
        <Button
          aria-label={labels.lastPage}
          className="hidden size-8 lg:inline-flex"
          disabled={!canNextPage}
          onClick={onLastPage}
          size="icon-sm"
          variant="outline"
        >
          <ChevronsRightIcon />
        </Button>
      </div>
      <Combobox
        aria-label={labels.rowsPerPage}
        contentClassName="w-max! min-w-max! max-w-none!"
        onValueChange={(value) => onPageSizeChange(Number(value))}
        options={sizeOptions}
        searchable={false}
        side="top"
        triggerClassName="h-8 w-fit"
        value={String(pageSize)}
      />
    </div>
  );
}
