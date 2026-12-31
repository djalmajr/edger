// The behaviors the shared Data Table owes every screen (EDG-225), tested
// through the console's seam so the labels and the locale come the way the
// screens get them: a page the data left behind clamps to the last one, a
// one-page table shows no page controls yet still announces its row count,
// and a failed refresh keeps the rows on screen under its notice.
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { afterAll, afterEach, describe, expect, it } from "vitest";

import { I18nProvider } from "../lib/i18n";
// The bun-only union mocks (icon barrel + dropdown-menu): inert under the
// vite-backed runner, needed where the files run under `bun test`.
import "./bun-ui-mocks";
import { DataGrid, useDataTable } from "./data-table";
import type { DataTableColumnDef } from "./data-table";

if (!("happyDOM" in globalThis)) {
  GlobalRegistrator.register({ url: "http://localhost/cpanel/" });
}
localStorage.setItem("edger.cpanel.locale", "en-US");

// Loaded after the registration: `screen` binds to the document on import.
const { act, cleanup, render, screen, waitFor } = await import(
  "@testing-library/react"
);

interface Row {
  name: string;
}

const columns: DataTableColumnDef<Row>[] = [
  {
    accessorKey: "name",
    header: ({ column }) => column.columnDef.meta?.label ?? "Name",
    meta: { label: "Name" },
  },
];

function rows(count: number, prefix = "row"): Row[] {
  return Array.from({ length: count }, (_, index) => ({
    name: `${prefix}-${String(index + 1).padStart(2, "0")}`,
  }));
}

// A handle so the test can drive the table the way a screen's query would.
let handle: ReturnType<typeof useDataTable<Row>>["table"] | undefined;

function Grid({
  data,
  error,
}: {
  data: Row[] | undefined;
  error?: unknown;
}) {
  const { table } = useDataTable<Row>({
    columns,
    data,
    error,
    initialState: {
      pagination: { pageIndex: 0, pageSize: 15 },
    },
  });
  handle = table;
  return <DataGrid emptyText="Nothing here" table={table} />;
}

function App({ data, error }: { data: Row[] | undefined; error?: unknown }) {
  return (
    <I18nProvider>
      <Grid data={data} error={error} />
    </I18nProvider>
  );
}

afterAll(() => {
  localStorage.removeItem("edger.cpanel.locale");
});

describe("the shared table of the console seam", () => {
  afterEach(() => cleanup());

  it("takes a page the rows left behind back to the last one", async () => {
    const { rerender } = render(<App data={rows(40)} />);
    await screen.findByText("row-01");
    act(() => handle!.setPageIndex(2));
    expect(handle!.state.pagination.pageIndex).toBe(2);

    // The live data shrinks under the page: the table lands on the last
    // page it can still show, not on an empty one.
    rerender(<App data={rows(10)} />);
    await waitFor(() =>
      expect(handle!.state.pagination.pageIndex).toBe(0),
    );
    expect(screen.getByText("row-01")).toBeTruthy();
  });

  it("shows no page controls for one page and still announces the count", async () => {
    const { rerender } = render(<App data={rows(4)} />);
    await screen.findByText("row-01");
    // One page: the controls are not rendered at all.
    expect(screen.queryByText(/per page/i)).toBeNull();
    expect(screen.queryByRole("button", { name: "Next page" })).toBeNull();

    // The count region says nothing on the first load; a change reaches it.
    rerender(<App data={rows(6)} />);
    expect(await screen.findByText("6 results")).toBeTruthy();
  });

  it("keeps the rows on screen when the refresh fails", async () => {
    const { rerender } = render(<App data={rows(4)} />);
    await screen.findByText("row-01");
    rerender(<App data={rows(4)} error={new Error("read failed")} />);
    // The rows stay — the refresh failed, the data did not go away…
    expect(screen.getByText("row-01")).toBeTruthy();
    // …under the notice and the screen-reader alert.
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(screen.getAllByText("read failed").length).toBeGreaterThan(0);
  });
});