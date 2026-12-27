// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
// biome-ignore-all lint/suspicious/noTemplateCurlyInString: the platform's references are written ${{ }}, and these are their texts
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  accept,
  canApply,
  driftNames,
  editorSkips,
  editorText,
  importSummary,
  kindView,
  labelProblem,
  managerConfig,
  managerMissing,
  managerOf,
  nameProblem,
  nextActive,
  openReference,
  placeQuery,
  referenceTo,
  shownValue,
  suggest,
} from "./model.ts";

const variable = (over) => ({
  id: "var_1",
  scope: "resource",
  name: "NAME",
  kind: "plain",
  secret: false,
  phase: "runtime",
  inherit: false,
  multiline: false,
  literal: false,
  required: false,
  updated_at: "2026-11-12T00:00:00Z",
  ...over,
});

test("a place is named by exactly its own parameters", () => {
  assert.equal(placeQuery({ workspace: true }), "workspace=true");
  assert.equal(
    placeQuery({ project: "shop", environment_name: "production" }),
    "project=shop&environment_name=production",
  );
  assert.equal(placeQuery({ resource: "res_1" }), "resource=res_1");
  assert.equal(placeQuery({}), "");
});

test("a table never shows a secret, and one line of anything else", () => {
  assert.equal(shownValue(variable({ kind: "secret", secret: true })), "<set>");
  assert.equal(shownValue(variable({ kind: "generated", secret: true })), "<set>");
  assert.equal(shownValue(variable({ value: "info" })), "info");
  assert.equal(shownValue(variable({ value: "line 1\nline 2" })), "line 1 …");
  assert.equal(
    shownValue(variable({ kind: "file", file: { mount_path: "/etc/app.conf" } })),
    "→ /etc/app.conf",
  );
  assert.equal(
    shownValue(
      variable({
        kind: "external",
        secret: true,
        external: { binding: "acme-bao", path: "shop/prod", key: "stripe_key" },
      }),
    ),
    "acme-bao/shop/prod#stripe_key",
  );
  assert.deepEqual(kindView("external"), { label: "Secret manager", tone: "info" });
  assert.deepEqual(kindView("__proto__"), { label: "__proto__", tone: "neutral" });
});

test("names follow the platform's rule, and its own prefixes are refused", () => {
  assert.equal(nameProblem(""), null);
  assert.equal(nameProblem("DATABASE_URL"), null);
  assert.equal(nameProblem("lower_case"), null);
  assert.match(nameProblem("1ST"), /don't start with a digit/);
  assert.match(nameProblem("HAS-DASH"), /letters, digits/);
  assert.match(nameProblem("EVER_ONE_URL"), /EVER_ONE_/);
  assert.match(nameProblem("one_thing"), /ONE_/);
});

test("the editor shows secrets as <set> and leaves them alone when saved", () => {
  const text = editorText([
    variable({ name: "LOG_LEVEL", value: "info" }),
    variable({ name: "GREETING", value: 'hello "world"' }),
    variable({ name: "DB", kind: "reference", value: "postgres://${{ self.USER }}@db" }),
    variable({ name: "API_TOKEN", kind: "secret", secret: true }),
    variable({ name: "SESSION_KEY", kind: "generated", secret: true }),
    variable({ name: "EMPTY", value: "" }),
  ]);
  assert.equal(
    text,
    [
      "LOG_LEVEL=info",
      'GREETING="hello \\"world\\""',
      "DB=postgres://${{ self.USER }}@db",
      "API_TOKEN=<set>",
      "# SESSION_KEY is generated: edit it in the table",
      'EMPTY=""',
      "",
    ].join("\n"),
  );
  assert.deepEqual(editorSkips(text), ["API_TOKEN"]);
  assert.equal(
    editorText([variable({ name: "R", kind: "reference", value: "${{ self.A }} #x" })]),
    'R="\\${{ self.A }} #x"\n',
    "a reference that would not read back bare is quoted",
  );
  assert.deepEqual(editorSkips("export TOKEN = <set>\nTOKEN2=new-value\n# X=<set>x\n"), ["TOKEN"]);
  assert.equal(editorText([]), "");
});

const context = {
  self: ["DB_USER", "DB_PASSWORD"],
  project: ["SENTRY_DSN"],
  workspace: [],
  resources: ["api", "worker"],
  bindings: ["acme-bao"],
};

test("a reference is completed from what exists, step by step", () => {
  const at = (text) => suggest(text, text.length, context);
  assert.deepEqual(
    at("URL=${{ ").map((s) => s.label),
    ["self.", "project.", "api.", "worker.", "ext:"],
    "scopes that hold something, the resources, the secret managers",
  );
  assert.deepEqual(
    at("URL=${{ self.DB_").map((s) => s.label),
    ["self.DB_USER", "self.DB_PASSWORD"],
  );
  assert.deepEqual(
    at("URL=${{ api.int").map((s) => s.label),
    ["api.internal_url", "api.internal_host"],
  );
  assert.deepEqual(
    at("URL=${{ ext:ac").map((s) => s.insert),
    ["ext:acme-bao/"],
  );
  assert.deepEqual(at("URL=${{ nothing.").length, 0);
  assert.deepEqual(at("URL=plain text").length, 0, "not inside a reference");
  assert.deepEqual(at("A=${{ self.DB_USER }} and more").length, 0, "the reference is closed");
  assert.equal(openReference("A=${{ se", 8).typed, "se");
  assert.equal(openReference("A=${{\nB=", 8), null, "a reference does not span lines");
});

test("accepting a suggestion writes it and closes a finished reference once", () => {
  const typed = "URL=http://${{ api.int";
  const [first] = suggest(typed, typed.length, context);
  assert.deepEqual(accept(typed, typed.length, first), {
    text: "URL=http://${{ api.internal_url }}",
    cursor: "URL=http://${{ api.internal_url }}".length,
  });
  const head = "URL=${{ se";
  const [scope] = suggest(head, head.length, context);
  assert.deepEqual(accept(head, head.length, scope), { text: "URL=${{ self.", cursor: 13 });
  // Typed inside a reference that is already closed: no second closing.
  const inside = "URL=${{ self.DB_ }}";
  const cursor = "URL=${{ self.DB_".length;
  const [name] = suggest(inside, cursor, context);
  assert.equal(accept(inside, cursor, name).text, "URL=${{ self.DB_USER }}");
});

test("an import reads as a sentence, and applies only when nothing is left to decide", () => {
  const report = {
    applied: false,
    summary: { create: 3, update: 1, unchanged: 2, conflict: 1 },
    entries: [],
  };
  assert.equal(importSummary(report), "3 new, 1 changed, 2 unchanged, 1 conflict");
  assert.equal(importSummary({ summary: {} }), "nothing to import");
  assert.equal(
    importSummary({ summary: { skip: 2, conflict: 2 } }),
    "2 conflicts, 2 left as they are",
  );
  assert.equal(canApply(report), false, "a conflict is left");
  assert.equal(canApply({ ...report, summary: { create: 1 } }), true);
  assert.equal(
    canApply({ ...report, summary: { create: 1 }, errors: [{ line: 2, message: "x" }] }),
    false,
    "a line could not be read",
  );
  assert.equal(canApply({ ...report, summary: { unchanged: 4 } }), false, "nothing to do");
});

test("the names that changed are listed briefly", () => {
  assert.equal(driftNames([]), "");
  assert.equal(driftNames(["A"]), "A");
  assert.equal(driftNames(["A", "B"]), "A and B");
  assert.equal(driftNames(["A", "B", "C"]), "A, B and C");
  assert.equal(driftNames(["A", "B", "C", "D", "E"]), "A, B, C and 2 more");
});

test("arrow keys walk the list and wrap; other keys are left to the text", () => {
  assert.equal(nextActive("ArrowDown", 0, 3), 1);
  assert.equal(nextActive("ArrowDown", 2, 3), 0);
  assert.equal(nextActive("ArrowUp", 0, 3), 2);
  assert.equal(nextActive("Home", 2, 3), 0);
  assert.equal(nextActive("End", 0, 3), 2);
  assert.equal(nextActive("a", 0, 3), null);
  assert.equal(nextActive("ArrowDown", 0, 0), null);
});

test("a manager's form makes its settings, and says what is still missing", () => {
  assert.equal(managerOf("aws").fields[0].name, "region");
  assert.equal(managerOf("__proto__"), null);
  assert.deepEqual(managerConfig("openbao", { addr: " https://bao.example ", mount: "", x: "y" }), {
    addr: "https://bao.example",
  });
  assert.deepEqual(managerMissing("azure", { vault: "v", tenant: " " }), [
    "Directory (tenant) id",
    "Application (client) id",
  ]);
  assert.deepEqual(managerMissing("unknown", {}), []);
  assert.equal(labelProblem("acme-bao"), null);
  assert.match(labelProblem("has space"), /letters, digits/);
  assert.match(labelProblem("sbd_x"), /sbd_/);
  assert.equal(
    referenceTo("acme-bao", "shop/prod", "stripe_key"),
    "${{ ext:acme-bao/shop/prod#stripe_key }}",
  );
});
