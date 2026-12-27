// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  emptyMessage,
  groupResults,
  internalHref,
  kindLabel,
  MAX_QUERY,
  normalizeQuery,
  paletteItems,
  searchHref,
  searchPath,
} from "./model.ts";

const result = (kind, title, href = `/${kind}/${title}`) => ({
  kind,
  id: `${kind}_${title}`,
  title,
  subtitle: "",
  href,
});

test("queries are trimmed, capped, and blank when absent", () => {
  assert.equal(normalizeQuery("  acme web  "), "acme web");
  assert.equal(normalizeQuery(["first", "second"]), "first");
  assert.equal(normalizeQuery(undefined), "");
  assert.equal(normalizeQuery("   "), "");
  assert.equal(normalizeQuery("x".repeat(300)).length, MAX_QUERY);
  // Characters, not UTF-16 units: an emoji is not cut in half.
  assert.equal(Array.from(normalizeQuery("😀".repeat(300))).length, MAX_QUERY);
});

test("paths and links are encoded", () => {
  assert.equal(searchPath("a&b c", 8), "/v1/search?q=a%26b%20c&limit=8");
  assert.equal(searchHref("é/?"), "/search?q=%C3%A9%2F%3F");
  assert.equal(emptyMessage("zzz"), 'No results for "zzz"');
});

test("only in-app links are followed", () => {
  assert.equal(internalHref("/projects/acme"), "/projects/acme");
  assert.equal(internalHref("/settings/team"), "/settings/team");
  for (const bad of [
    null,
    undefined,
    "",
    "javascript:alert(1)",
    "https://evil.example",
    "//evil.example/x",
    "/\\evil.example",
    "/a\nb",
    "/a b",
    42,
  ]) {
    assert.equal(internalHref(bad), null, String(bad));
  }
});

test("results group by kind, known kinds first", () => {
  const groups = groupResults([
    result("member", "ada"),
    result("project", "web"),
    result("widget", "w"),
    result("action", "deploy_project", null),
    result("project", "api"),
  ]);
  assert.deepEqual(
    groups.map((g) => [g.kind, g.label, g.results.map((r) => r.title)]),
    [
      ["project", "Projects", ["web", "api"]],
      ["member", "Members", ["ada"]],
      ["action", "Actions", ["deploy_project"]],
      ["widget", "Widgets", ["w"]],
    ],
  );
  assert.equal(kindLabel("deployment"), "Deployment");
  assert.equal(kindLabel("thing"), "Thing");
});

test("palette items: links open, actions open the results page, eight at most", () => {
  const items = paletteItems([
    result("project", "web"),
    result("action", "deploy_project", null),
    result("domain", "evil", "javascript:alert(1)"),
  ]);
  assert.deepEqual(items, [
    { label: "web", hint: "Project", href: "/project/web" },
    { label: "deploy_project", hint: "Action", href: "/search?q=deploy_project" },
  ]);
  const many = Array.from({ length: 20 }, (_, i) => result("project", `p${i}`));
  assert.equal(paletteItems(many).length, 8);
});
