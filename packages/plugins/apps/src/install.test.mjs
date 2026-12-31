import assert from "node:assert/strict";
import { test } from "node:test";
import { installCommand } from "./install.ts";

const workspace = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const repo = "https://github.com/acme/notes";
const base = `ever one install ${repo}`;

test("builds a one-argument install without requiring a catalogue entry", () => {
  assert.equal(installCommand(" https://github.com/Acme/Notes.git/ "), base);
  assert.equal(
    installCommand(`${repo}/releases/tag/v1.0.0-RC+2`, workspace),
    `${base}/releases/tag/v1.0.0-RC+2 --publisher-workspace ${workspace}`,
  );
});

test("copies only an unambiguous public repository or release URL", () => {
  for (const value of [
    "",
    "example.test",
    "http://github.com/acme/notes",
    "https://user@github.com/acme/notes",
    "https://github.com.example.com/acme/notes",
    "https://github.com/acme/../notes",
    "https://github.com/-acme/notes",
    "https://github.com/acme/.git",
    ...[
      ".git.git",
      ".GIT",
      ".",
      "/tree/main",
      "/releases/tag/",
      "/releases/tag/../a",
      "/releases/tag/a..b",
      "/releases/tag/v1.",
      "%20",
      "\nmore",
      "?x",
      "#a",
      " && run",
      ";run",
      "$value",
      "|command",
      "\\x",
      "/releases/tag/v1&x",
      "/releases/tag/v1\u202e",
    ].map((x) => repo + x),
  ])
    assert.equal(installCommand(value), undefined, value);
  for (const id of [
    "",
    "wks_example",
    `9${workspace.slice(1)}`,
    `${workspace} --yes`,
    `${workspace}\n`,
  ]) {
    assert.equal(installCommand(repo, id), undefined);
  }
});
