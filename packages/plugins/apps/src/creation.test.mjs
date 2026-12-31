import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { buildRequest, starterCommand } from "./creation.ts";

test("the browser uses exactly the CLI build request", () => {
  const text = readFileSync(
    new URL("../../../../crates/server/src/app_author/guide/build.md", import.meta.url),
    "utf8",
  ).replaceAll("\r\n", "\n");
  assert.equal(buildRequest(""), text);
  assert.equal(buildRequest("  Notes for Ana "), `${text}\nRequested idea\n\nNotes for Ana\n`);
  for (const idea of [
    "https://example.com",
    "a@b",
    "abc\ndef",
    "x".repeat(33),
    "支持 ".repeat(100),
  ])
    assert.equal(buildRequest(idea), undefined);
});

test("copies only recognized offline starter commands", () => {
  for (const bad of [
    "-bad",
    "bad-",
    "x; sh",
    "a\n",
    "a && whoami",
    "../app",
    "a b",
    "a".repeat(33),
  ])
    assert.equal(starterCommand(bad, "static", true, false), undefined);
  for (const t of ["worker", "web", "other", "static --public"])
    assert.equal(starterCommand("notes", t, true, true), undefined);
  assert.equal(starterCommand("notes", "misc", true, false), undefined);
  assert.equal(
    starterCommand("notes", "web", false, false),
    "ever one app new notes --template web --no-git && cd ./notes && ever one dev",
  );
  assert.equal(
    starterCommand("docs", "static", true, true),
    "ever one app new docs --template static --public && cd ./docs && ever one dev",
  );
});
