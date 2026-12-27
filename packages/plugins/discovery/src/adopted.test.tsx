import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, describe, expect, it } from "vitest";
import { AdoptedList } from "./adopted";
import type { Adoption, Kind, Place } from "./model";
import fixture from "./test/small-server.json";
import { Answer, calls, routes, signedIn } from "./test/stub";

const kinds = fixture.kinds as Kind[];
const place = fixture.place as unknown as Place;

/** An adoption whose name came with spaces at both ends (a name typed with them, say). */
const spaced: Adoption = {
  id: "adp_1",
  item: "dsi_1",
  source_kind: "fixture",
  source_id: "demo-server",
  key: "stack:shop",
  resource: null,
  name: "  edge proxy ",
  project: null,
  environment: null,
  verbs: ["status"],
  effect: "none",
  includes: ["container:shop-app-1"],
  adopted_by: "acc_1",
  adopted_at: "2026-11-13T11:05:00Z",
  active: true,
  released_at: null,
  released_by: null,
};

function show(canAdopt: boolean, onReleased: () => void = () => {}) {
  const history = createMemoryHistory();
  history.set({ value: "/discovery" });
  return render(() => (
    <MemoryRouter history={history}>
      <Route
        path="/discovery"
        component={() => (
          <AdoptedList
            adoptions={[spaced]}
            places={[place]}
            kinds={kinds}
            members={[]}
            canAdopt={canAdopt}
            adoptReason="Adopting and releasing need the discovery:adopt permission."
            onReleased={onReleased}
          />
        )}
      />
    </MemoryRouter>
  ));
}

afterEach(() => {
  cleanup();
  routes.delete("DELETE /v1/discovery/adoptions/adp_1");
  calls.length = 0;
});

describe("releasing an adoption", () => {
  it("asks for the name typed, trimmed, says nothing on the server changes, then releases", async () => {
    routes.set("GET /v1/auth/me", signedIn(["discovery:read", "discovery:adopt"]));
    await refreshSession();
    routes.set(
      "DELETE /v1/discovery/adoptions/adp_1",
      new Answer(200, { ...spaced, active: false }),
    );
    let released = false;
    show(true, () => {
      released = true;
    });
    const row = (await screen.findAllByText("edge proxy"))[0]?.closest("tr") as HTMLElement;
    expect(row.textContent).toContain("Stack, with 1 container");
    fireEvent.click(within(row).getByRole("button", { name: "Release edge proxy" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByRole("heading", { name: "Release edge proxy?" })).toBeTruthy();
    expect(dialog.textContent).toContain(
      "Nothing on the server changes; Ever One stops managing it.",
    );
    const confirm = within(dialog).getByRole("button", { name: "Release" }) as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    // The kit compares the trimmed typing with the trimmed name: against the untrimmed one it would
    // never be equal.
    fireEvent.input(within(dialog).getByRole("textbox"), { target: { value: "edge proxy" } });
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fireEvent.click(confirm);
    await waitFor(() => expect(released).toBe(true));
    expect(calls.filter((c) => c.method === "DELETE").map((c) => c.path)).toEqual([
      "/v1/discovery/adoptions/adp_1",
    ]);
  });

  it("keeps the button disabled with the reason without discovery:adopt", async () => {
    show(false);
    const row = (await screen.findAllByText("edge proxy"))[0]?.closest("tr") as HTMLElement;
    const button = within(row).getByRole("button", { name: "Release edge proxy" });
    expect((button as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText(/need the discovery:adopt permission/)).toBeTruthy();
  });
});
