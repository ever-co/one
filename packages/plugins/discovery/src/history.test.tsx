import "./test/stub";

import { cleanup, render, screen, within } from "@solidjs/testing-library";
import { afterEach, describe, expect, it } from "vitest";
import { PlaceHistory } from "./history";
import { requesterWords, type Scan, scanCounts, scanState } from "./model";
import { NO_STRING, RLO } from "./test/hostile";
import { calls, routes } from "./test/stub";

const scan = (over: Partial<Scan> & Record<string, unknown>): Scan =>
  ({
    id: "scn_1",
    source_kind: "fixture",
    source_id: "demo-server",
    requested_by: "schedule",
    started_at: "2026-11-13T10:00:00Z",
    finished_at: "2026-11-13T10:00:02Z",
    status: "ok",
    error: null,
    items: 17,
    found: 0,
    changed: 0,
    gone: 0,
    back: 0,
    first_scan: false,
    truncated: false,
    ...over,
  }) as Scan;

const PATH = "GET /v1/discovery/scans?source=fixture%3Ademo-server&limit=30";

afterEach(() => {
  cleanup();
  routes.delete(PATH);
  calls.length = 0;
});

describe("a place's scans in words", () => {
  it("says what each found, changed or lost, and who asked", () => {
    expect(scanCounts(scan({ first_scan: true }))).toBe("The first look, 17 items");
    expect(scanCounts(scan({ found: 2, gone: 1 }))).toBe("17 items, 2 new, 1 gone");
    expect(scanCounts(scan({}))).toBe("17 items, nothing changed");
    expect(
      scanCounts(scan({ status: "failed", error: { reason: "source_offline", detail: null } })),
    ).toMatch(/^Failed: the place cannot be reached now/);
    expect(scanState("partial")).toEqual({ tone: "warning", label: "Partly done" });
    const person = (id: string) => (id === "acc_1" ? "Ana" : id);
    expect(requesterWords("schedule", person)).toBe("On schedule");
    expect(requesterWords("connect", person)).toBe("When its agent linked");
    expect(requesterWords("change", person)).toBe("When something changed there");
    expect(requesterWords("acc_1", person)).toBe("By Ana");
    // Data of any shape is text: counts that are not numbers count as none.
    expect(scanCounts(scan({ items: NO_STRING as never, found: "5" as never }))).toBe(
      "0 items, nothing changed",
    );
    expect(scanState(NO_STRING).label).toBe('{"toString":0}');
  });
});

describe("the History tab", () => {
  it("lists the place's scans, newest first, with their state", async () => {
    routes.set(PATH, {
      scans: [
        scan({ id: "scn_3", found: 1, requested_by: "acc_1" }),
        scan({ id: "scn_2", status: "partial", changed: 2 }),
        scan({ id: "scn_1", first_scan: true, requested_by: "connect" }),
      ],
      next: null,
    });
    render(() => (
      <PlaceHistory
        place={{ kind: "fixture", id: "demo-server" }}
        topics={() => []}
        members={[{ account_id: "acc_1", name: "Ana", email: "ana@example.com" }]}
      />
    ));
    const list = await screen.findByRole("list", { name: "Scans" });
    const rows = within(list).getAllByRole("listitem");
    expect(rows.map((r) => r.dataset.scan)).toEqual(["scn_3", "scn_2", "scn_1"]);
    expect(rows[0]?.textContent).toContain("17 items, 1 new");
    // The signed-in member (once the session is read) or the member by name.
    expect(rows[0]?.textContent).toMatch(/By (you|Ana)/);
    expect(rows[1]?.textContent).toContain("Partly done");
    expect(rows[2]?.textContent).toContain("When its agent linked");
  });

  it("draws a hostile answer as text, and says when there is none", async () => {
    routes.set(PATH, {
      scans: [
        scan({ id: `scn${RLO}x`, requested_by: NO_STRING as string, status: NO_STRING as string }),
        null,
        5,
      ],
      next: null,
    });
    const { container } = render(() => (
      <PlaceHistory place={{ kind: "fixture", id: "demo-server" }} topics={() => []} members={[]} />
    ));
    await screen.findByRole("list", { name: "Scans" });
    expect(container.textContent).not.toContain(RLO);
    expect(container.textContent).not.toContain("[native code]");
    expect(container.querySelectorAll("li")).toHaveLength(1);
    cleanup();
    routes.set(PATH, { scans: [], next: null });
    render(() => (
      <PlaceHistory place={{ kind: "fixture", id: "demo-server" }} topics={() => []} members={[]} />
    ));
    expect(await screen.findByText("Not scanned yet")).toBeTruthy();
  });
});
