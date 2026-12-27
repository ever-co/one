// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import axe from "axe-core";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  type Column,
  DataTable,
  DensityToggle,
  density,
  FilterChips,
  nextSort,
  parseSort,
  sortParam,
  sortRows,
} from "./index";

// axe's first run in a busy test process takes seconds.
vi.setConfig({ testTimeout: 30_000 });

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

interface Op {
  id: string;
  name: string;
  started: number;
  step?: string;
}

const ROWS: Op[] = [
  { id: "a", name: "web 10", started: 3, step: "Build" },
  { id: "b", name: "web 9", started: 1 },
  { id: "c", name: "API", started: 2, step: "Rollout" },
];

const COLUMNS: Column<Op>[] = [
  {
    id: "name",
    header: "Operation",
    cell: (r) => <a href={`#${r.id}`}>{r.name}</a>,
    sortBy: (r) => r.name,
  },
  { id: "step", header: "Step", cell: (r) => r.step ?? "—", sortBy: (r) => r.step },
  {
    id: "started",
    header: "Started",
    cell: (r) => String(r.started),
    sortBy: (r) => r.started,
    sortFirst: "desc",
    align: "right",
  },
];

const names = () =>
  screen
    .getAllByRole("row")
    .slice(1)
    .map((row) => within(row).getByRole("link").textContent);

describe("sorting helpers", () => {
  it("reads and writes the sort of the address", () => {
    expect(parseSort("started:desc")).toEqual({ column: "started", dir: "desc" });
    expect(parseSort("name")).toEqual({ column: "name", dir: "asc" });
    expect(parseSort("")).toBeNull();
    expect(sortParam({ column: "name", dir: "asc" })).toBe("name:asc");
    expect(sortParam(null)).toBeUndefined();
  });

  it("cycles a header: its first direction, the other, then the incoming order", () => {
    expect(nextSort(null, "name")).toEqual({ column: "name", dir: "asc" });
    expect(nextSort({ column: "name", dir: "asc" }, "name")).toEqual({
      column: "name",
      dir: "desc",
    });
    expect(nextSort({ column: "name", dir: "desc" }, "name")).toBeNull();
    expect(nextSort({ column: "name", dir: "asc" }, "started", "desc")).toEqual({
      column: "started",
      dir: "desc",
    });
  });

  it("sorts numbers as numbers, text naturally, and empty values last either way", () => {
    expect(sortRows(ROWS, (r) => r.name, "asc").map((r) => r.id)).toEqual(["c", "b", "a"]);
    expect(sortRows(ROWS, (r) => r.started, "desc").map((r) => r.id)).toEqual(["a", "c", "b"]);
    expect(sortRows(ROWS, (r) => r.step, "asc").map((r) => r.id)).toEqual(["a", "c", "b"]);
    expect(sortRows(ROWS, (r) => r.step, "desc").map((r) => r.id)).toEqual(["c", "a", "b"]);
    expect(sortRows(ROWS, undefined, "asc")).toBe(ROWS);
  });
});

describe("DataTable", () => {
  it("sorts by a header, says so in aria-sort, and returns to the incoming order", () => {
    render(() => <DataTable rows={ROWS} columns={COLUMNS} caption="Operations" />);
    expect(names()).toEqual(["web 10", "web 9", "API"]);
    const header = screen.getByRole("columnheader", { name: /Operation/ });
    expect(header.getAttribute("aria-sort")).toBe("none");
    fireEvent.click(within(header).getByRole("button"));
    expect(header.getAttribute("aria-sort")).toBe("ascending");
    expect(names()).toEqual(["API", "web 9", "web 10"]);
    fireEvent.click(within(header).getByRole("button"));
    expect(header.getAttribute("aria-sort")).toBe("descending");
    fireEvent.click(within(header).getByRole("button"));
    expect(names()).toEqual(["web 10", "web 9", "API"]);
    // A date column starts with the newest.
    fireEvent.click(screen.getByRole("button", { name: /Started/ }));
    expect(names()).toEqual(["web 10", "API", "web 9"]);
  });

  it("hands a controlled sort to the page, and notes a sort of a partial list", () => {
    const onSortChange = vi.fn();
    render(() => (
      <DataTable
        rows={ROWS}
        columns={COLUMNS}
        caption="Operations"
        sort={{ column: "started", dir: "desc" }}
        onSortChange={onSortChange}
        partial
      />
    ));
    expect(names()).toEqual(["web 10", "API", "web 9"]);
    fireEvent.click(screen.getByRole("button", { name: /Started/ }));
    expect(onSortChange).toHaveBeenCalledWith({ column: "started", dir: "asc" });
    expect(screen.getByText(/Sorted within the 3 loaded/)).toBeTruthy();
  });

  it("opens a row on a click, but not when the click is on a link or the menu", () => {
    const onRowClick = vi.fn();
    const cancel = vi.fn();
    render(() => (
      <DataTable
        rows={ROWS}
        columns={COLUMNS}
        caption="Operations"
        onRowClick={onRowClick}
        rowName={(r) => r.name}
        rowMenu={(r) => (r.id === "b" ? [] : [{ label: "Cancel", onSelect: cancel }])}
      />
    ));
    fireEvent.click(screen.getAllByRole("cell")[1] as HTMLElement);
    expect(onRowClick).toHaveBeenCalledWith(ROWS[0]);
    onRowClick.mockClear();
    fireEvent.click(screen.getByRole("link", { name: "API" }));
    fireEvent.click(screen.getByRole("button", { name: "Actions for API" }));
    expect(onRowClick).not.toHaveBeenCalled();
    // A row without actions has no menu button.
    expect(screen.queryByRole("button", { name: "Actions for web 9" })).toBeNull();
  });

  it("does not open the row when an item of its menu is chosen", async () => {
    const onRowClick = vi.fn();
    const cancel = vi.fn();
    render(() => (
      <DataTable
        rows={ROWS}
        columns={COLUMNS}
        caption="Operations"
        onRowClick={onRowClick}
        rowName={(r) => r.name}
        rowMenu={() => [{ label: "Cancel", onSelect: cancel }]}
      />
    ));
    const trigger = screen.getByRole("button", { name: "Actions for API" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "Enter" });
    const item = await screen.findByRole("menuitem", { name: "Cancel" });
    fireEvent.pointerDown(item, { pointerType: "mouse" });
    fireEvent.pointerUp(item, { pointerType: "mouse" });
    fireEvent.click(item);
    await waitFor(() => expect(cancel).toHaveBeenCalled());
    expect(onRowClick).not.toHaveBeenCalled();
  });

  it("keeps a keyed row's elements when its data is read again", () => {
    const [rows, setRows] = createSignal(ROWS);
    render(() => (
      <DataTable
        rows={rows()}
        columns={COLUMNS}
        caption="Operations"
        rowKey={(r) => r.id}
        rowName={(r) => r.id}
        rowMenu={() => [{ label: "Cancel", onSelect: () => {} }]}
      />
    ));
    const before = screen.getByRole("button", { name: "Actions for c" });
    // A re-read: new objects, one value changed.
    setRows(ROWS.map((r) => ({ ...r, step: r.id === "c" ? "Verify" : r.step })));
    expect(screen.getByRole("button", { name: "Actions for c" })).toBe(before);
    expect(screen.getByText("Verify")).toBeTruthy();
  });

  it("shows a card per row under 640 px, with a sort select", () => {
    vi.stubGlobal(
      "matchMedia",
      vi.fn(() => ({
        matches: false,
        addEventListener: () => {},
        removeEventListener: () => {},
      })),
    );
    render(() => <DataTable rows={ROWS} columns={COLUMNS} caption="Operations" />);
    expect(screen.queryByRole("table")).toBeNull();
    const list = screen.getByRole("list", { name: "Operations" });
    expect(within(list).getAllByRole("listitem")).toHaveLength(3);
    expect(within(list).getAllByText("Started")).toHaveLength(3);
    const select = screen.getByLabelText("Sort by") as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "name:asc" } });
    expect(
      within(list)
        .getAllByRole("link")
        .map((a) => a.textContent),
    ).toEqual(["API", "web 9", "web 10"]);
  });

  it("is free of axe violations, with a menu and sortable headers", async () => {
    const { container } = render(() => (
      <main>
        <h1>Operations</h1>
        <DataTable
          rows={ROWS}
          columns={COLUMNS}
          caption="Operations"
          rowName={(r) => r.name}
          rowMenu={() => [{ label: "Cancel", onSelect: () => {} }]}
        />
      </main>
    ));
    const result = await axe.run(container, { rules: { "color-contrast": { enabled: false } } });
    expect(result.violations.map((v) => v.id)).toEqual([]);
  });
});

describe("FilterChips and DensityToggle", () => {
  it("removes one filter or all of them", () => {
    const onRemove = vi.fn();
    const onClear = vi.fn();
    render(() => (
      <FilterChips
        chips={[
          { id: "status", label: "Status: Running" },
          { id: "kind", label: "Kind: Rollout" },
        ]}
        onRemove={onRemove}
        onClear={onClear}
      />
    ));
    fireEvent.click(screen.getByRole("button", { name: "Remove the filter Kind: Rollout" }));
    expect(onRemove).toHaveBeenCalledWith("kind");
    fireEvent.click(screen.getByRole("button", { name: "Clear all" }));
    expect(onClear).toHaveBeenCalled();
  });

  it("shows nothing without filters", () => {
    const { container } = render(() => <FilterChips chips={[]} onRemove={() => {}} />);
    expect(container.textContent).toBe("");
  });

  it("toggles compact rows for every table", () => {
    render(() => <DensityToggle />);
    const toggle = screen.getByRole("button", { name: "Compact rows" });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(toggle);
    expect(density()).toBe("compact");
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(toggle);
    expect(density()).toBe("comfortable");
  });
});
