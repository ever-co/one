// Runs with `node --test` (no test framework): Node strips the types of `containers.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { bytesText, containerGroups, imageRows, imageSummary, partsText } from "./containers.ts";

const item = (name, managed, attrs = {}) => ({
  key: `container:${name}`,
  name,
  state: "running",
  managed,
  attrs: { image: `${name}:1`, ...attrs },
});

test("One's containers come first with whose they are; the host's others are the orphans", () => {
  const groups = containerGroups({
    containers: [
      item("my-db", false),
      item("res-web-0", true, { labels: { "ever.resource": "shop", "ever.process": "web" } }),
      { ...item("old", true), state: "restarting-forever" },
    ],
  });
  assert.deepEqual(
    groups.ours.map((r) => [r.name, r.owner, r.state.label]),
    [
      ["old", "One", "Unknown"],
      ["res-web-0", "shop / web", "Running"],
    ],
  );
  assert.deepEqual(
    groups.others.map((r) => [r.name, r.owner]),
    [["my-db", null]],
  );
});

test("images say their size, who uses them, and what the prune may remove", () => {
  const images = [
    {
      id: "a",
      references: ["ghcr.io/acme/web@sha256:1", "ghcr.io/acme/web:2"],
      created_s: 3,
      size_bytes: 150_000_000,
      used_by: ["res-web-0"],
      kept: true,
      managed: true,
    },
    {
      id: "b",
      references: ["ghcr.io/acme/web@sha256:0"],
      created_s: 2,
      size_bytes: 140_000_000,
      used_by: [],
      kept: false,
      managed: true,
    },
    {
      id: "c",
      references: ["postgres:16"],
      created_s: 1,
      size_bytes: 400_000_000,
      used_by: [],
      kept: false,
      managed: false,
    },
  ];
  const rows = imageRows(images);
  assert.equal(rows[0].more, 1);
  assert.equal(rows[0].size, "150 MB");
  assert.equal(rows[1].usedBy, "Unused");
  assert.equal(imageSummary(images), "3 images, 690 MB. The prune may remove 1 of One's (140 MB).");
  assert.equal(imageSummary([images[0]]), "1 image, 150 MB. The prune would remove none.");
});

test("volumes and networks count One's, and an agent without the scanner lists none", () => {
  assert.equal(
    partsText({ volumes: [item("pg", false), item("data", true)], networks: [item("n", true)] }),
    "2 volumes (1 One's), 1 network (1 One's)",
  );
  assert.equal(
    partsText({ volumes: null, networks: null }),
    "0 volumes (0 One's), 0 networks (0 One's)",
  );
  assert.deepEqual(containerGroups({ containers: null }), { ours: [], others: [] });
});

test("sizes read as engines print them", () => {
  assert.equal(bytesText(0), "—");
  assert.equal(bytesText(512), "512 B");
  assert.equal(bytesText(1_400_000_000), "1.4 GB");
});
