import "./test/stub";

import { cleanup, fireEvent, render, screen, within } from "@solidjs/testing-library";
import { afterEach, describe, expect, it } from "vitest";
import { PlaceMapView } from "./map-view";
import type { Item, Kind } from "./model";
import { hostileItems, item, RLO, throwingItem } from "./test/hostile";
import fixture from "./test/small-server.json";

const kinds = fixture.kinds as Kind[];
const good = fixture.items as Item[];

afterEach(() => cleanup());

function show(items: Item[], onOpen: (item: Item) => void = () => {}) {
  return render(() => <PlaceMapView items={items} kinds={kinds} onOpen={onOpen} />);
}

const column = (name: string) => screen.getByRole("region", { name });
const cards = (region: HTMLElement) =>
  [...region.querySelectorAll<HTMLElement>("[data-map-node]")].map((b) => b.dataset.mapNode);

describe("the map", () => {
  it("draws the place's sites, services and data in three columns", () => {
    show(good);
    expect(cards(column("Sites"))).toEqual(["site:nginx/shop.example.com/443"]);
    expect(cards(column("Services and containers"))).toEqual(["unit:backup.service", "stack:shop"]);
    expect(cards(column("Databases and caches"))).toEqual([
      "container:shop-cache-1",
      "database:shop-db-1",
    ]);
    const stack = within(column("Services and containers")).getByRole("button", {
      name: /^shop/,
    });
    // What it holds and what it connects to, in words: the lines are not the only way to read it.
    expect(stack.textContent).toContain("With shop-app-1");
    expect(stack.textContent).toContain("From shop.example.com (via shop-app-1)");
    expect(stack.textContent).toContain("To shop-cache-1 · To shop-db-1");
  });

  it("stacks its columns on a phone and sets them side by side on a wide screen", () => {
    const { container } = show(good);
    const grid = container.querySelector("[data-map] > div.grid") as HTMLElement;
    expect(grid.className).toContain("grid-cols-1");
    expect(grid.className).toContain("md:grid-cols-3");
    // The lines are drawn only beside each other (no layout here: none drawn, nothing breaks).
    const svg = container.querySelector("[data-map] > svg") as SVGElement;
    const classes = (svg.getAttribute("class") ?? "").split(/\s+/);
    expect(classes).toContain("hidden");
    expect(classes).toContain("md:block");
    expect(svg.querySelectorAll("[data-map-line]")).toHaveLength(0);
  });

  it("opens a thing's panel on a click, and lights the path through it", () => {
    let opened: Item | null = null;
    show(good, (i) => {
      opened = i;
    });
    const site = within(column("Sites")).getByRole("button", { name: /shop\.example\.com/ });
    fireEvent.mouseEnter(site);
    const lit = [...document.querySelectorAll<HTMLElement>("[data-map-node]")].filter((b) =>
      b.className.includes("ring-primary"),
    );
    expect(lit.map((b) => b.dataset.mapNode).sort()).toEqual([
      "container:shop-cache-1",
      "database:shop-db-1",
      "site:nginx/shop.example.com/443",
      "stack:shop",
    ]);
    // Control: what is not on the path is dimmed.
    const backup = document.querySelector('[data-map-node="unit:backup.service"]') as HTMLElement;
    expect(backup.className).toContain("opacity-50");
    fireEvent.mouseLeave(site);
    expect(backup.className).not.toContain("opacity-50");
    fireEvent.click(site);
    expect((opened as Item | null)?.key).toBe("site:nginx/shop.example.com/443");
  });

  it("says when there is nothing to map", () => {
    show([item("listener:tcp/*:22", { name: "*:22" })]);
    expect(screen.getByText("Nothing to map yet")).toBeTruthy();
  });

  it("draws a hostile place as text, and every good thing as before", () => {
    const { container } = show([...good, ...hostileItems()]);
    expect(container.textContent).not.toContain("[native code]");
    expect(container.textContent).not.toContain(RLO);
    expect(container.textContent).not.toContain("sentinel-value-1234");
    expect(container.textContent).toContain("evilgnp.exe");
    for (const key of ["site:nginx/shop.example.com/443", "stack:shop", "database:shop-db-1"]) {
      expect(container.querySelector(`[data-map-node="${key}"]`), key).toBeTruthy();
    }
    expect(container.querySelector("[data-could-not-show]")).toBeNull();
  });

  it("shows a thing that cannot be drawn as such, and keeps the rest", () => {
    const { container } = show([...good, throwingItem()]);
    expect(container.querySelector("[data-could-not-show]")?.textContent).toBe(
      "This item could not be shown container:broken",
    );
    expect(container.querySelector('[data-map-node="stack:shop"]')).toBeTruthy();
  });
});
