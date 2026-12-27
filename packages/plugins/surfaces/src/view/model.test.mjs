// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  actionRoute,
  badgeTone,
  brief,
  children,
  columns,
  headingLevel,
  isKnownKind,
  MASK,
  NODE_KINDS,
  navPages,
  normalizeRoute,
  panelLabel,
  plain,
  safeHref,
  sentence,
  shownValue,
  summarize,
  surfaceHref,
  target,
} from "./model.ts";

test("the node kinds are the framework's, as vendored (R72)", () => {
  const fixture = JSON.parse(
    readFileSync(
      new URL("../../../../../crates/plugins/surfaces/fixtures/kit.json", import.meta.url),
      "utf8",
    ),
  );
  assert.deepEqual(
    [...NODE_KINDS],
    fixture.nodeKinds,
    "run scripts/sync-kit.mjs and follow the kit",
  );
});

test("the kit has 22 node kinds, and only those are known", () => {
  assert.equal(NODE_KINDS.length, 22);
  assert.equal(new Set(NODE_KINDS).size, 22);
  for (const kind of NODE_KINDS) assert.ok(isKnownKind(kind));
  for (const kind of ["iframe", "marquee", "", "constructor", "__proto__", 3, null]) {
    assert.equal(isKnownKind(kind), false, String(kind));
  }
});

test("only safe links are rendered", () => {
  const ok = ["/", "/deployments/1", "https://example.com/x", "HTTP://x.y", "mailto:a@b.c", "#top"];
  for (const href of [...ok, "?page=2"]) assert.equal(safeHref(href), href);
  assert.equal(safeHref("  /padded "), "/padded");
  const bad = [
    "javascript:alert(1)",
    " JaVaScRiPt:alert(1)",
    "data:text/html,x",
    "vbscript:x",
    "ftp://example.com",
    "//evil.example",
    "/\\evil.example",
    "/\t/evil.example",
    "java\nscript:alert(1)",
    "https://x\u0000y",
    "relative/path",
    "",
    42,
    null,
    undefined,
    { href: "/" },
  ];
  for (const href of bad) assert.equal(safeHref(href), null, JSON.stringify(href));
});

test("links resolve to a route of the app, another site, or an anchor", () => {
  assert.deepEqual(target("/deployments/1", "/"), { kind: "route", route: "/deployments/1" });
  assert.deepEqual(target("?page=2", "/logs?page=1#x"), { kind: "route", route: "/logs?page=2" });
  assert.deepEqual(target("https://a.example", "/"), {
    kind: "external",
    href: "https://a.example",
  });
  assert.deepEqual(target("#top", "/"), { kind: "anchor", href: "#top" });
  assert.equal(target("javascript:alert(1)", "/"), null);
});

test("routes are internal paths", () => {
  assert.equal(normalizeRoute("/deployments"), "/deployments");
  for (const bad of ["deployments", "//evil", "https://x", "/a\\b", "/a\tb", 7, undefined]) {
    assert.equal(normalizeRoute(bad), "/", String(bad));
  }
  assert.equal(normalizeRoute(`/${"a".repeat(600)}`), "/");
  assert.equal(actionRoute("/deployments/1"), "/deployments/1");
  assert.equal(actionRoute("https://evil.example"), null);
  assert.equal(actionRoute("/a:b"), null);
});

test("the page's own links keep the environment", () => {
  assert.equal(surfaceHref("my app", "/"), "/projects/my%20app/surfaces");
  assert.equal(
    surfaceHref("web", "/logs?x=1", "preview"),
    "/projects/web/surfaces?route=%2Flogs%3Fx%3D1&env=preview",
  );
});

test("values read plainly, masked values never show", () => {
  assert.equal(plain(null), "—");
  assert.equal(plain(""), "—");
  assert.equal(plain(true), "Yes");
  assert.equal(plain(42), "42");
  assert.equal(plain(Number.NaN), "—");
  assert.equal(plain("<b>x</b>"), "<b>x</b>");
  assert.equal(plain([1, 2]), "2 items");
  assert.equal(shownValue({ value: "s3cret", masked: true }), MASK);
  assert.equal(shownValue({ value: "visible", masked: false }), "visible");
  assert.equal(brief({ name: "web" }), "web");
  assert.equal(brief({ a: 1, b: 2 }), "2 fields");
  assert.equal(brief("x".repeat(200)).length, 120);
});

test("summaries are short", () => {
  const { facts, more } = summarize({ a: 1, b: [1, 2, 3], c: { d: 1 }, e: null }, 3);
  assert.deepEqual(facts, [
    { key: "a", text: "1" },
    { key: "b", text: "3 items" },
    { key: "c", text: "1 field" },
  ]);
  assert.equal(more, 1);
  assert.deepEqual(summarize(["x"]).facts, [{ key: "#1", text: "x" }]);
  assert.deepEqual(summarize(undefined), { facts: [], more: 0 });
});

test("children drop anything that is not a node", () => {
  const nodes = children([{ kind: "text", text: "a" }, null, "x", [], { text: "no kind" }, 1]);
  assert.deepEqual(nodes, [{ kind: "text", text: "a" }]);
  assert.deepEqual(children("not a list"), []);
});

test("bounded enums fall back to a neutral choice", () => {
  assert.equal(badgeTone("ok"), "success");
  assert.equal(badgeTone("bogus"), "neutral");
  assert.equal(columns(3), 3);
  assert.equal(columns(9), 1);
  assert.equal(headingLevel(1), 1);
  assert.equal(headingLevel(6), 2);
  assert.equal(sentence("no such page"), "No such page.");
  assert.equal(sentence(undefined), "");
  assert.equal(panelLabel("mcp"), "MCP servers");
  assert.equal(panelLabel("constructor"), "constructor");
  assert.equal(panelLabel(null), "Panel");
});

test("the side nav lists navigable pages in order, grouped", () => {
  const groups = navPages([
    { id: "b", title: "Logs", route: "/logs", nav: { group: "Ops", order: 2 } },
    { id: "a", title: "Home", route: "/", tier: "live", nav: { order: 1 } },
    { id: "h", title: "Hidden", route: "/hidden", nav: false },
    { id: "x", title: "Bad", route: "javascript:alert(1)" },
    { id: "c", title: "", route: "/deploys", nav: { group: "Ops", order: 3 } },
    "junk",
  ]);
  assert.deepEqual(
    groups.map(([group, pages]) => [group, pages.map((p) => `${p.title}${p.live ? "*" : ""}`)]),
    [
      [null, ["Home*"]],
      ["Ops", ["Logs", "/deploys"]],
    ],
  );
});
