import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, it, vi } from "vitest";
import { FileDrop, PlanPreview, type PlanRow, planSummary } from "./index";

afterEach(cleanup);

const ROWS: PlanRow[] = [
  { action: "create", target: "staging/web", kind: "app" },
  { action: "update", target: "production/web", kind: "app", changes: ["/spec/env/A"] },
  { action: "unchanged", target: "production/data", kind: "volume" },
  { action: "missing", target: "production/nightly", kind: "job" },
];

describe("PlanPreview", () => {
  it("summarises the plan by what it does", () => {
    expect(planSummary(ROWS)).toEqual([
      { action: "create", count: 1 },
      { action: "update", count: 1 },
      { action: "missing", count: 1 },
      { action: "unchanged", count: 1 },
    ]);
    expect(planSummary([])).toEqual([]);
  });

  it("lists what changes, with an update's changes, and folds what does not", () => {
    render(() => <PlanPreview rows={ROWS} caption="the import" />);
    expect(screen.getByText("staging/web")).toBeTruthy();
    // Once in the Details column, once under the target for a phone (CSS shows one of them).
    expect(screen.getAllByText("/spec/env/A")).toHaveLength(2);
    expect(screen.getByText("Not in the file")).toBeTruthy();
    // Unchanged rows are counted, not listed.
    expect(screen.getByText("1 unchanged")).toBeTruthy();
    expect(screen.queryByText("production/data")).toBeNull();
  });

  it("lists unchanged rows when asked, and says when there is nothing to do", () => {
    render(() => <PlanPreview rows={ROWS} caption="the import" showUnchanged />);
    expect(screen.getByText("production/data")).toBeTruthy();
    cleanup();
    render(() => <PlanPreview rows={[]} caption="the import" />);
    expect(screen.getByText("Nothing to do.")).toBeTruthy();
  });
});

describe("FileDrop", () => {
  it("reads a chosen file as text", async () => {
    const onText = vi.fn();
    render(() => <FileDrop what="a ever-app.json" accept=".json" onText={onText} />);
    const input = screen.getByLabelText(/Drop a ever-app.json here/) as HTMLInputElement;
    const file = new File(['{"version":2}'], "ever-app.json", { type: "application/json" });
    fireEvent.change(input, { target: { files: [file] } });
    await waitFor(() => expect(onText).toHaveBeenCalledWith('{"version":2}', "ever-app.json"));
    expect(screen.getByText("Read ever-app.json")).toBeTruthy();
  });

  it("refuses a file too large to read into the page", async () => {
    const onText = vi.fn();
    const onError = vi.fn();
    render(() => <FileDrop what="a file" onText={onText} onError={onError} />);
    const input = screen.getByLabelText(/Drop a file here/) as HTMLInputElement;
    const big = new File(["x"], "big.json");
    Object.defineProperty(big, "size", { value: 3 * 1024 * 1024 });
    fireEvent.change(input, { target: { files: [big] } });
    await waitFor(() => expect(onError).toHaveBeenCalledWith("big.json is larger than 2 MB."));
    expect(onText).not.toHaveBeenCalled();
  });
});
