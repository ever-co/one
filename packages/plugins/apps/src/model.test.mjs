// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  categories,
  categoryLabel,
  initials,
  modeLabel,
  openUrl,
  sortEntries,
  statusOf,
} from "./model.ts";

const entry = (id, title, status, extra = {}) => ({
  id,
  name: title,
  description: "",
  repo: `ever-co/${id}`,
  license: "Apache-2.0",
  modes: ["global"],
  catalog: { title, tagline: "", icon: "box", category: "finance", status },
  status,
  url: null,
  source: "directory",
  ...extra,
});

test("a status reads in words with its tone", () => {
  assert.deepEqual(statusOf("live"), { label: "Live", tone: "success" });
  assert.deepEqual(statusOf("beta"), { label: "Beta", tone: "info" });
  assert.deepEqual(statusOf("soon"), { label: "Coming soon", tone: "neutral" });
  assert.deepEqual(statusOf("ga"), { label: "ga", tone: "neutral" });
});

test("live apps come first, then beta, then announced, by title", () => {
  const sorted = sortEntries([
    entry("c", "Zeta", "soon"),
    entry("a", "Beta app", "beta"),
    entry("b", "Shop", "live"),
    entry("d", "Alpha", "soon"),
  ]);
  assert.deepEqual(
    sorted.map((e) => e.id),
    ["b", "a", "d", "c"],
  );
});

test("categories and modes read as words", () => {
  assert.equal(categoryLabel("developer-tools"), "Developer tools");
  assert.equal(categoryLabel(""), "Other");
  assert.deepEqual(
    categories([
      entry("a", "A", "live", {
        catalog: { title: "A", tagline: "", icon: "", category: "payments" },
      }),
      entry("b", "B", "live"),
      entry("c", "C", "live"),
    ]),
    ["finance", "payments"],
  );
  assert.equal(modeLabel("global"), "One deployment per environment");
  assert.equal(modeLabel("per_tenant"), "One deployment per tenant");
});

test("a tile shows up to two initials", () => {
  assert.equal(initials("Acme Shop"), "AS");
  assert.equal(initials("ever teams app"), "ET");
  assert.equal(initials("Stats"), "S");
  assert.equal(initials("— Go —"), "G");
});

test("only an app that is not just announced, served over https, can be opened", () => {
  assert.equal(
    openUrl(entry("a", "A", "live", { url: "https://shop.example.com" })),
    "https://shop.example.com",
  );
  assert.equal(openUrl(entry("a", "A", "soon", { url: "https://shop.example.com" })), null);
  assert.equal(openUrl(entry("a", "A", "beta", { url: null })), null);
  assert.equal(openUrl(entry("a", "A", "live", { url: "javascript:alert(1)" })), null);
});
