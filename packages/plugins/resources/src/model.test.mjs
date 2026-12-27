// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  cardOffer,
  creatableKinds,
  inPlace,
  inPlaceWords,
  jsonProblem,
  labelList,
  manifestOf,
  parseLabels,
  planLines,
  planRows,
  settingsOffer,
} from "./model.ts";

test("labels list the person's first and the platform's last", () => {
  assert.deepEqual(labelList({ "ever.managed-by": "catalog", tier: "", team: "web" }), [
    "team=web",
    "tier",
    "ever.managed-by=catalog",
  ]);
  assert.deepEqual(labelList({}), []);
});

test("a selector parses into terms, and a bad key refuses the whole", () => {
  assert.deepEqual(parseLabels("team=web, tier"), { team: "web", tier: "" });
  assert.deepEqual(parseLabels(""), {});
  assert.equal(parseLabels("Team=web"), null);
  assert.equal(parseLabels("team=web,1x"), null);
});

test("a plan prints as the CLI prints it", () => {
  const lines = planLines({
    environments: ["staging"],
    resources: [
      {
        environment: "production",
        kind: "app",
        name: "web",
        action: "update",
        changes: ["/spec/env/A"],
      },
      { environment: "staging", kind: "app", name: "web", action: "create" },
      { environment: "production", kind: "volume", name: "data", action: "unchanged" },
    ],
    missing: [{ environment: "production", kind: "job", name: "nightly", deleted: false }],
  });
  assert.deepEqual(lines, [
    "+ environment staging",
    "~ production/web (app): /spec/env/A",
    "+ staging/web (app)",
    "= production/data (volume)",
    "? production/nightly (job) is not in the manifest",
  ]);
});

test("a plan becomes rows: environments, resources, then what the file no longer has", () => {
  const rows = planRows({
    environments: ["staging"],
    resources: [
      {
        environment: "production",
        kind: "app",
        name: "web",
        action: "update",
        changes: ["/spec/env/A"],
      },
      { environment: "production", kind: "volume", name: "data", action: "unchanged" },
    ],
    missing: [
      { environment: "production", kind: "job", name: "nightly", deleted: false },
      { environment: "production", kind: "job", name: "old", deleted: true },
    ],
  });
  assert.deepEqual(rows, [
    { action: "create", target: "staging", kind: "environment" },
    { action: "update", target: "production/web", kind: "app", changes: ["/spec/env/A"] },
    { action: "unchanged", target: "production/data", kind: "volume", changes: undefined },
    { action: "missing", target: "production/nightly", kind: "job" },
    { action: "delete", target: "production/old", kind: "job" },
  ]);
});

test("a JSON problem says where it is", () => {
  assert.equal(jsonProblem('{"a": 1}'), null);
  const problem = jsonProblem(["{", '  "a": 1,', "}"].join("\n"));
  assert.ok(problem);
  // Node names the position; the console turns it into a line and a column.
  if (problem.includes("line")) assert.match(problem, /line 3/);
});

test("a resource managed elsewhere says where it runs instead of a phase", () => {
  const kinds = [
    { id: "app", managed_elsewhere: false },
    { id: "adopted", managed_elsewhere: true },
  ];
  const adopted = { kind: "adopted", labels: { "ever.runs-on": " box-1 " } };
  assert.deepEqual(inPlace(adopted, kinds), { place: "box-1" });
  assert.equal(inPlaceWords({ place: "box-1" }), "Runs on box-1, managed in place");
  // Without the label (or with one of another shape) it still is managed in place.
  assert.deepEqual(inPlace({ kind: "adopted", labels: null }, kinds), { place: null });
  assert.deepEqual(inPlace({ kind: "adopted", labels: { "ever.runs-on": 5 } }, kinds), {
    place: null,
  });
  assert.equal(inPlaceWords({ place: null }), "Managed in place");
  // Control: any other kind, or a kind list that does not say so, has its phase.
  assert.equal(inPlace({ kind: "app", labels: { "ever.runs-on": "x" } }, kinds), null);
  assert.equal(inPlace(adopted, [{ id: "adopted" }]), null);
  assert.equal(inPlace(adopted, []), null);
});

// The console never offers what the server always refuses with 409 `managed-elsewhere`.
test("New resource offers no kind managed elsewhere, nor a Zero site", () => {
  const kinds = [
    { id: "app", managed_elsewhere: false },
    { id: "database" },
    { id: "zero-site", managed_elsewhere: false },
    { id: "adopted", managed_elsewhere: true },
  ];
  assert.deepEqual(
    creatableKinds(kinds).map((k) => k.id),
    ["app", "database"],
  );
  // Control: a kind list that does not say so keeps the kind (the server still decides).
  assert.deepEqual(
    creatableKinds([{ id: "adopted" }]).map((k) => k.id),
    ["adopted"],
  );
});

test("Settings offers only labels for a resource managed elsewhere", () => {
  const kinds = [
    { id: "app", managed_elsewhere: false },
    { id: "zero-site" },
    { id: "adopted", managed_elsewhere: true },
  ];
  assert.deepEqual(settingsOffer({ kind: "adopted", labels: { "ever.runs-on": "box" } }, kinds), {
    labels: true,
    placement: false,
    clone: false,
    danger: false,
    managedInPlace: true,
    kindsUnknown: false,
  });
  // Controls: an app gets every section; a Zero site everything but placing it by hand.
  assert.deepEqual(settingsOffer({ kind: "app", labels: {} }, kinds), {
    labels: true,
    placement: true,
    clone: true,
    danger: true,
    managedInPlace: false,
    kindsUnknown: false,
  });
  assert.equal(settingsOffer({ kind: "zero-site" }, kinds).placement, false);
  assert.equal(settingsOffer({ kind: "zero-site" }, kinds).danger, true);
});

// A resource's card in the list offers what its Settings tab offers, so it never shows Place, Move,
// Delete or Restore the server refuses with 409.
test("a card offers no placing, deleting or restoring for a resource managed elsewhere", () => {
  const kinds = [
    { id: "app", managed_elsewhere: false },
    { id: "zero-site" },
    { id: "adopted", managed_elsewhere: true },
  ];
  const none = { placement: false, remove: false, restore: false, placementNote: false };
  const adopted = { kind: "adopted", labels: { "ever.runs-on": "box" } };
  assert.deepEqual(cardOffer(adopted, kinds), none);
  assert.deepEqual(cardOffer({ ...adopted, deleted_at: "2026-11-14T10:00:00Z" }, kinds), none);
  // Controls: an app is placed, deleted, and restored once deleted; protected, it is not
  // deleted; a Zero site is deleted and restored but never placed by hand.
  const app = { kind: "app", labels: {} };
  assert.deepEqual(cardOffer(app, kinds), {
    placement: true,
    remove: true,
    restore: false,
    placementNote: true,
  });
  assert.deepEqual(cardOffer({ ...app, deleted_at: "2026-11-14T10:00:00Z" }, kinds), {
    placement: false,
    remove: false,
    restore: true,
    placementNote: false,
  });
  assert.equal(cardOffer({ ...app, prevent_destroy: true }, kinds).remove, false);
  assert.deepEqual(cardOffer({ kind: "zero-site" }, kinds), {
    placement: false,
    remove: true,
    restore: false,
    placementNote: false,
  });
  assert.equal(
    cardOffer({ kind: "zero-site", deleted_at: "2026-11-14T10:00:00Z" }, kinds).restore,
    true,
  );
});

// When the kinds cannot be read, an adopted resource must not look like one Ever One runs, so
// neither the Settings tab nor the card offers what acts on it.
test("without the kinds, Settings and the card offer nothing that acts", () => {
  const labelsOnly = {
    labels: true,
    placement: false,
    clone: false,
    danger: false,
    managedInPlace: false,
    kindsUnknown: true,
  };
  const none = { placement: false, remove: false, restore: false, placementNote: false };
  for (const resource of [
    { kind: "adopted", labels: { "ever.runs-on": "box" } },
    { kind: "app", labels: {} },
  ]) {
    assert.deepEqual(settingsOffer(resource, null), labelsOnly, resource.kind);
    assert.deepEqual(cardOffer(resource, null), none, resource.kind);
    assert.deepEqual(
      cardOffer({ ...resource, deleted_at: "2026-11-14T10:00:00Z" }, null),
      none,
      resource.kind,
    );
  }
  // Control: an empty list of kinds is a list, read; it says nothing is managed elsewhere.
  assert.equal(settingsOffer({ kind: "app", labels: {} }, []).danger, true);
  assert.equal(settingsOffer({ kind: "app", labels: {} }, []).kindsUnknown, false);
});

test("a JSON manifest goes as its document, a Compose file as its text", () => {
  assert.deepEqual(manifestOf('{"schema_version": 2}'), { manifest: { schema_version: 2 } });
  const compose = "services:\n  web:\n    image: nginx:1\n";
  assert.deepEqual(manifestOf(compose), { manifest: compose });
  const bad = manifestOf('{ "a": 1,, }');
  assert.ok("problem" in bad && bad.problem.startsWith("Not JSON:"), JSON.stringify(bad));
});
