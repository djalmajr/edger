// The behaviors the shared Data Table owes every screen (EDG-225), tested
// through the console's seam so the labels and the locale come the way the
// screens get them: a page the data left behind clamps to the last one, a
// result the smallest page size holds shows no page controls yet still
// announces its row count, a result bigger than it keeps the controls even
// on one page, and a failed refresh keeps the rows on screen under its
// notice.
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
    // The result fits the smallest size on offer: the controls are not
    // rendered at all.
    expect(screen.queryByText(/per page/i)).toBeNull();
    expect(screen.queryByRole("button", { name: "Next page" })).toBeNull();

    // The count region says nothing on the first load; a change reaches it.
    rerender(<App data={rows(6)} />);
    expect(await screen.findByText("6 results")).toBeTruthy();
  });

  it("shows the controls from the row the smallest size cannot hold", async () => {
    // The boundary is the smallest size on offer (15), not "more than one
    // page right now" (EDG-225, review F1).
    const { rerender } = render(<App data={rows(15)} />);
    await screen.findByText("row-15");
    expect(screen.queryByText("Rows per page")).toBeNull();

    rerender(<App data={rows(16)} />);
    expect(await screen.findByText("Rows per page")).toBeTruthy();
  });

  it("keeps the controls on a one-page result the chosen size only makes", async () => {
    render(<App data={rows(20)} />);
    await screen.findByText("row-01");
    // 20 rows at 15: two pages, the controls are on.
    const next = screen.getByRole("button", { name: "Next page" });
    expect(screen.getByText("Rows per page")).toBeTruthy();
    expect((next as HTMLButtonElement).disabled).toBe(false);

    // 30 per page: one page now, and hiding the footer would strand the
    // choice — the size selector is the only way back to 15. The controls
    // stay, the page buttons sit disabled.
    act(() => handle!.setPageSize(30));
    expect(screen.getByText("Rows per page")).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: "Next page" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);

    // Back to 15 through the control that stayed: the next page is real
    // again.
    act(() => handle!.setPageSize(15));
    expect(
      (screen.getByRole("button", { name: "Next page" }) as HTMLButtonElement)
        .disabled,
    ).toBe(false);
  });

  it("says in the open what the skeleton is waiting for", async () => {
    const { rerender } = render(<App data={undefined} />);
    // The loading text is visible, not only spoken: the grids this table
    // replaced always showed it, and the screen's own name for the rows may
    // replace the generic one (EDG-225, review F4).
    const caption = await screen.findByText("Loading table…");
    expect(caption.classList.contains("sr-only")).toBe(false);
    // Once the rows arrive it is gone, and with them the skeleton.
    rerender(<App data={rows(4)} />);
    await screen.findByText("row-01");
    expect(screen.queryByText("Loading table…")).toBeNull();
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