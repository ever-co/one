// Items a hostile or broken place could report, as the API would hand them on (JSON values of any
// shape where the console expects words), for the tests that prove the page draws them as text.
import type { Item } from "../model";

/** An item of the demo place's shape, with `over` applied. */
export function item(key: string, over: Record<string, unknown> = {}): Item {
  const kind = key.slice(0, key.indexOf(":"));
  return {
    id: `dsi_${key.replace(/[^a-z0-9]/gi, "")}`,
    source_kind: "fixture",
    source_id: "demo-server",
    key,
    kind,
    name: key.slice(key.indexOf(":") + 1),
    state: "running",
    role: null,
    managed: false,
    attrs: {},
    links: [],
    notes: [],
    first_seen: "2026-11-13T10:00:00Z",
    last_seen: "2026-11-13T10:00:00Z",
    gone_at: null,
    adopted: false,
    adoption: null,
    ...over,
  } as Item;
}

/** Right-to-left override (U+202E), written as a code so no source file holds the character. */
export const RLO = String.fromCharCode(0x202e);
/** Left-to-right isolate (U+2066) and left-to-right embedding (U+202A). */
export const LRI = String.fromCharCode(0x2066);
export const LRE = String.fromCharCode(0x202a);

/** An object whose `toString` is data: `String()` and template literals throw on it. */
export const NO_STRING = JSON.parse('{"toString": 0}') as unknown;

/** Items of hostile shape (1 and 2 below) and the wrong shapes (3). */
export function hostileItems(): Item[] {
  return [
    // 1. Dictionary keys that are built-ins of Object.prototype.
    item("listener:tcp/*:22", {
      name: "*:22",
      state: "unknown",
      attrs: { port: 22, scope: "valueOf" },
    }),
    item("container:ctor", {
      role: { class: "constructor", product: "x", version: null, confidence: 90 },
    }),
    item("container:ctor-product", {
      role: { class: "app", product: "constructor", version: "1", confidence: 90 },
    }),
    item("unit:proto.service", {
      role: { class: "__proto__", product: "hasOwnProperty", version: null, confidence: 90 },
    }),
    // 2. Objects whose toString is data.
    item("listener:tcp/*:5432", {
      name: "*:5432",
      state: "unknown",
      attrs: { address: "*", port: NO_STRING, scope: "any" },
      notes: [{ code: "port.public", level: "critical", data: { port: NO_STRING } }],
    }),
    item("container:ports", {
      attrs: { image: NO_STRING, ports: [{ host: NO_STRING, container: 80 }] },
      role: { class: "app", product: null, version: null, confidence: 40 },
    }),
    item("container:mounts", {
      attrs: { mounts: [{ type: NO_STRING, target: NO_STRING }] },
      role: { class: "app", product: null, version: null, confidence: 40 },
    }),
    // 3. Wrong types: a string where a list belongs, null facts, odd links, an unknown kind, no
    //    name.
    item("container:strings", {
      attrs: { ports: "8080", env: "TOKEN=sentinel-value-1234", mounts: "/data", image: null },
      role: { class: "app", product: null, version: null, confidence: 40 },
    }),
    item("container:nulls", { attrs: null, links: null, notes: null, role: "app" }),
    item("container:loops", {
      links: [
        { rel: "joins", to: "container:loops" },
        { rel: "routes_to", to: "container:nowhere" },
        { rel: NO_STRING, to: 5 },
      ],
      role: { class: "app", product: null, version: null, confidence: 40 },
    }),
    item("mystery.thing:x", {
      state: "weird",
      attrs: { "": "", nested: { deep: [1, { a: NO_STRING }] } },
    }),
    item("container:noname", {
      name: "",
      role: { class: "app", product: null, version: null, confidence: 40 },
    }),
    item("container:rlo", {
      name: `evil${RLO}gnp.exe`,
      role: { class: "app", product: null, version: null, confidence: 40 },
    }),
  ];
}

/** An item one of whose fields throws when read: what a future bug in the page would look like. */
export function throwingItem(field: "name" | "attrs" = "name"): Item {
  const broken = item("container:broken", {
    role: { class: "app", product: null, version: null, confidence: 40 },
  });
  Object.defineProperty(broken, field, {
    get() {
      throw new Error("a shape nobody expected");
    },
  });
  return broken;
}
