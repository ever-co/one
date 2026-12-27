import "./test/stub";

import { cleanup, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, describe, expect, it } from "vitest";
import { FoundList } from "./found-list";
import { ItemPanel } from "./item-panel";
import type { Item, Kind } from "./model";
import { hostileItems, item, RLO, throwingItem } from "./test/hostile";
import fixture from "./test/small-server.json";
import { routes } from "./test/stub";

const kinds = fixture.kinds as Kind[];
const good = fixture.items as Item[];

afterEach(() => cleanup());

function list(items: Item[]) {
  return render(() => (
    <FoundList
      place={{ kind: "fixture", id: "demo-server", name: "Demo server" }}
      items={items}
      kinds={kinds}
      adoptions={[]}
      selected={new Set()}
      onToggle={() => {}}
      canAdopt
      adoptReason=""
      onOpen={() => {}}
    />
  ));
}

describe("the list with data from a hostile place", () => {
  it("draws every hostile item as text, and every other item as before", () => {
    // Unguarded, the first of these would throw while drawing and blank the whole list.
    const { container } = list([...good, ...hostileItems()]);
    const names = [...container.querySelectorAll("[data-row-opener]")].map((b) => b.textContent);
    for (const i of good) expect(names).toContain(i.name);
    expect(names).toContain("*:22");
    expect(names).toContain("container:noname");
    expect(names).toContain("evilgnp.exe");
    expect(container.textContent).not.toContain(RLO);
    expect(container.textContent).not.toContain("[native code]");
    expect(container.textContent).toContain('{"toString":0}→80');
    expect(container.textContent).toContain("May be reachable from the internet");
    // Never a variable's value, whatever shape it came in.
    expect(container.textContent).not.toContain("sentinel-value-1234");
    // Names and other words from the place sit in their own direction box.
    const rlo = [...container.querySelectorAll("[data-row-opener]")].find(
      (b) => b.textContent === "evilgnp.exe",
    );
    expect(rlo?.querySelector("bdi")).toBeTruthy();
    expect(container.querySelector("[data-could-not-show]")).toBeNull();
  });

  it("shows an item that cannot be drawn as such, with its key, and keeps the rest", () => {
    const { container } = list([...good, throwingItem()]);
    const fallback = container.querySelector("[data-could-not-show]");
    expect(fallback?.textContent).toBe("This item could not be shown container:broken");
    const names = [...container.querySelectorAll("[data-row-opener]")].map((b) => b.textContent);
    expect(names).toHaveLength(good.length);
    for (const i of good) expect(names).toContain(i.name);
  });
});

describe("the item panel with data from a hostile place", () => {
  const panel = (shown: Item, items: Item[], history: unknown[] = []) => {
    routes.set(`GET /v1/discovery/items/${shown.id}`, { history, adoptions: [] });
    return render(() => (
      <ItemPanel
        item={shown}
        place={{ kind: "fixture", id: "demo-server", name: "Demo server" }}
        items={items}
        kinds={kinds}
        adoptions={[]}
        topics={() => []}
        canAdopt
        adoptReason=""
        onOpen={() => {}}
        onAdopt={() => {}}
        onClose={() => {}}
      />
    ));
  };

  it("draws a hostile item's facts, links and notes as text", async () => {
    const all = [...good, ...hostileItems()];
    for (const key of [
      "listener:tcp/*:5432",
      "container:ports",
      "container:mounts",
      "container:strings",
      "container:nulls",
      "container:loops",
      "mystery.thing:x",
      "unit:proto.service",
    ]) {
      const shown = all.find((i) => i.key === key) as Item;
      panel(shown, all);
      const sheet = await screen.findByRole("dialog");
      await waitFor(() => expect(within(sheet).queryByText("No events kept.")).toBeTruthy());
      expect(sheet.querySelector("[data-could-not-show]"), key).toBeNull();
      expect(sheet.textContent, key).not.toContain("[native code]");
      expect(sheet.textContent, key).not.toContain("sentinel-value-1234");
      cleanup();
    }
  });

  it("follows a link to a missing key as plain text, and leaves out a link to itself", async () => {
    const all = [...good, ...hostileItems()];
    panel(all.find((i) => i.key === "container:loops") as Item, all);
    const links = await screen.findByRole("list", { name: "Connected things" });
    expect(links.textContent).toBe("Sends traffic tocontainer:nowhere");
    expect(within(links).queryByRole("button")).toBeNull();
  });

  it("says an item could not be shown, with its key, and can still be closed", async () => {
    panel(throwingItem("attrs"), good);
    const sheet = await screen.findByRole("dialog");
    expect(within(sheet).getByRole("heading", { name: "broken" })).toBeTruthy();
    expect(sheet.querySelector("[data-could-not-show]")?.textContent).toBe(
      "This item could not be shown container:broken",
    );
    expect(within(sheet).getAllByRole("button", { name: "Close" }).length).toBeGreaterThan(0);
  });

  it("draws an item of an unknown kind with an empty name under its key (control: a plain one)", async () => {
    panel(item("container:plain", { name: "plain" }), good);
    const sheet = await screen.findByRole("dialog");
    expect(within(sheet).getByRole("heading", { name: "plain" })).toBeTruthy();
    cleanup();
    panel(item("mystery.thing:y", { name: "" }), good);
    const odd = await screen.findByRole("dialog");
    expect(within(odd).getByRole("heading", { name: "mystery.thing:y" })).toBeTruthy();
  });

  it("names a noted entry of its history by the note's badge, a hostile code as text", async () => {
    panel(good[0] as Item, good, [
      { kind: "noted", changed: [`x.${RLO}evil`], first_scan: false, scan: "s2", at: null },
      { kind: "noted", changed: ["certificate.expiring"], first_scan: false, scan: "s1", at: null },
    ]);
    const sheet = await screen.findByRole("dialog");
    await waitFor(() =>
      expect(within(sheet).getByText("Noted: Certificate expiring")).toBeTruthy(),
    );
    expect(within(sheet).getByText("Noted: x.evil")).toBeTruthy();
    expect(sheet.textContent).not.toContain(RLO);
  });
});
