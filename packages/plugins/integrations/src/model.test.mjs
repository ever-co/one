// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  addablePlugins,
  boundEnvironments,
  catalogSkills,
  currentOptions,
  declaredOnly,
  degradation,
  extraFields,
  formFor,
  groupPlugins,
  initialValues,
  kindLabel,
  rankLabel,
  removable,
  restartNote,
  resultTitle,
  secretNames,
  toggleable,
  toOptions,
} from "./model.ts";

test("library and docs plugins, and locked ones, have no toggle", () => {
  assert.equal(toggleable({ name: "a", kind: "provider" }), true);
  assert.equal(toggleable({ name: "a", kind: "extension" }), true);
  assert.equal(toggleable({ name: "a", kind: "library" }), false);
  assert.equal(toggleable({ name: "a", kind: "docs" }), false);
  assert.equal(toggleable({ name: "a", kind: "provider", deployerConfigurable: false }), false);
});

test("plugins group by category, then by kind", () => {
  const groups = groupPlugins([
    { name: "z", kind: "provider", category: "AI" },
    { name: "a", kind: "provider", category: "AI" },
    { name: "kit-docs", kind: "docs" },
    { name: "zod", kind: "library", category: " " },
    { name: "odd", kind: "widget" },
    { kind: "provider" },
    null,
  ]);
  assert.deepEqual(
    groups.map(([category, plugins]) => [category, plugins.map((p) => p.name)]),
    [
      ["AI", ["a", "z"]],
      ["Docs", ["kit-docs"]],
      ["Libraries", ["zod"]],
      ["Other", ["odd"]],
    ],
  );
});

test("kinds read as words, whatever the census sends", () => {
  assert.equal(kindLabel("provider"), "Provider");
  assert.equal(kindLabel("constructor"), "Constructor");
  assert.equal(kindLabel(undefined), "Plugin");
});

test("degraded reads as a flag or a reason", () => {
  assert.deepEqual(degradation({ name: "a", kind: "provider", degraded: true }), { reason: null });
  assert.deepEqual(degradation({ name: "a", kind: "provider", degraded: "no key" }), {
    reason: "no key",
  });
  assert.deepEqual(degradation({ name: "a", kind: "provider", degraded: { reason: "x" } }), {
    reason: "x",
  });
  assert.equal(degradation({ name: "a", kind: "provider", degraded: false }), null);
});

test("unknown census fields are listed, known ones are not", () => {
  const extra = extraFields({
    name: "a",
    kind: "provider",
    enabled: true,
    version: "1.2.0",
    tags: ["x", "y"],
    meta: { a: 1 },
  });
  assert.deepEqual(extra, [
    { key: "version", text: "1.2.0" },
    { key: "tags", text: "x, y" },
    { key: "meta", text: "1 field" },
  ]);
});

test("secret descriptors read in any of their shapes", () => {
  assert.deepEqual(secretNames(["A"]), [{ name: "A", description: "" }]);
  assert.deepEqual(secretNames([{ name: "B", description: "the key" }, { nope: 1 }]), [
    { name: "B", description: "the key" },
  ]);
  assert.deepEqual(secretNames({ C: "c", D: { description: "d" } }), [
    { name: "C", description: "c" },
    { name: "D", description: "d" },
  ]);
  assert.deepEqual(secretNames(undefined), []);
  assert.deepEqual(currentOptions({ name: "a", kind: "x", options: { p: 1 } }), { p: 1 });
});

test("a write's restart and re-bake read as one sentence", () => {
  assert.equal(restartNote({ restart: { reboot: true } }), "Takes effect on the next restart.");
  assert.equal(restartNote({ restart: { rebake: true } }), "Takes effect on the next re-bake.");
  assert.equal(
    restartNote({ restart: { reboot: true, rebake: true } }),
    "Takes effect on the next restart and re-bake.",
  );
  assert.equal(restartNote({ requiresReboot: true }), "Takes effect on the next restart.");
  assert.equal(restartNote({ restart: {} }), null);
  assert.equal(restartNote(null), null);
  assert.equal(
    resultTitle({ action: "enable", plugin: "@ever-zero/x", ok: true, result: {} }),
    "Enabled @ever-zero/x",
  );
  assert.equal(
    resultTitle({ action: "config", plugin: "@ever-zero/x", ok: false, result: {} }),
    "`0 plugin config` @ever-zero/x failed",
  );
});

const schema = {
  type: "object",
  required: ["model"],
  properties: {
    model: { type: "string", title: "Model" },
    temperature: { type: "number", minimum: 0, maximum: 2, default: 0.7 },
    retries: { type: "integer" },
    stream: { type: "boolean" },
    tier: { enum: ["free", "pro"] },
    apiKeySecret: { type: "string" },
    headers: { type: "object" },
    note: { type: ["string", "null"] },
  },
};

test("a JSON-Schema object becomes simple fields; anything else is JSON", () => {
  const form = formFor(schema);
  assert.equal(form.kind, "fields");
  assert.deepEqual(
    form.fields.map((f) => [f.key, f.kind, f.required, f.secret]),
    [
      ["model", "string", true, false],
      ["temperature", "number", false, false],
      ["retries", "integer", false, false],
      ["stream", "boolean", false, false],
      ["tier", "enum", false, false],
      ["apiKeySecret", "string", false, true],
      ["headers", "json", false, false],
      ["note", "string", false, false],
    ],
  );
  assert.deepEqual(formFor(undefined), { kind: "json" });
  assert.deepEqual(formFor({ type: "array", items: {} }), { kind: "json" });
  assert.deepEqual(formFor({ oneOf: [{}, {}] }), { kind: "json" });
  assert.deepEqual(formFor({ type: "object", properties: {} }), { kind: "json" });
});

test("fields start from the current options, then the defaults", () => {
  const form = formFor(schema);
  const values = initialValues(form, { model: "gpt", stream: false, headers: { a: "b" } });
  assert.equal(values.model, "gpt");
  assert.equal(values.temperature, "0.7");
  assert.equal(values.stream, "false");
  assert.equal(values.retries, "");
  assert.equal(values.headers, '{\n  "a": "b"\n}');
});

test("fields become typed options, or say what is wrong", () => {
  const form = formFor(schema);
  const ok = toOptions(form, {
    model: "gpt",
    temperature: "1.5",
    retries: "3",
    stream: "true",
    tier: "pro",
    headers: '{"x": 1}',
    note: "",
  });
  assert.deepEqual(ok, {
    ok: true,
    options: {
      model: "gpt",
      temperature: 1.5,
      retries: 3,
      stream: true,
      tier: "pro",
      headers: { x: 1 },
    },
  });
  const bad = toOptions(form, {
    model: " ",
    temperature: "9",
    retries: "1.5",
    tier: "gold",
    headers: "{",
  });
  assert.deepEqual(bad, {
    ok: false,
    errors: {
      model: "Required.",
      temperature: "At most 2.",
      retries: "Enter a whole number.",
      tier: "Pick one of the listed values.",
      headers: "That is not valid JSON.",
    },
  });
});

test("the JSON fallback takes one object", () => {
  const json = { kind: "json" };
  assert.deepEqual(toOptions(json, { "": '{"a": 1}' }), { ok: true, options: { a: 1 } });
  assert.deepEqual(toOptions(json, { "": "" }), { ok: true, options: {} });
  assert.equal(toOptions(json, { "": "[1]" }).ok, false);
  assert.equal(toOptions(json, { "": "nope" }).ok, false);
  assert.deepEqual(initialValues(json, { a: 1 }), { "": '{\n  "a": 1\n}' });
});

test("a secret is bound where an environment sets it (R83)", () => {
  assert.equal(boundEnvironments(undefined), undefined, "no listing, no status");
  const bound = boundEnvironments({
    secrets: [
      { name: "GITHUB_TOKEN", environment: "development" },
      { name: "GITHUB_TOKEN", environment: "production" },
      { name: "GITHUB_TOKEN", environment: "production" },
    ],
  });
  assert.deepEqual(bound.get("GITHUB_TOKEN"), ["development", "production"]);
  assert.equal(bound.get("SLACK_TOKEN"), undefined, "unbound");
  const inherited = boundEnvironments(
    { secrets: [{ name: "GITHUB_TOKEN", environment: "development" }] },
    { secrets: [{ name: "SLACK_TOKEN", environment: "production" }] },
  );
  assert.deepEqual(inherited.get("SLACK_TOKEN"), ["production (team)"], "set team-wide");
});

const catalog = {
  catalog: "@ever-zero/catalog",
  version: "0.1.6",
  commit: "9e70003",
  listed: true,
  plugins: [
    {
      package: "@ever-zero/deploy-vercel",
      name: "vercel",
      aliases: ["vercel", "deploy-vercel"],
      group: "Deploy targets",
      addable: true,
      description: "Vercel",
      secrets: ["VERCEL_TOKEN"],
      installed: false,
    },
    {
      package: "@ever-zero/deploy-aws",
      name: "aws",
      aliases: ["aws"],
      group: "Deploy targets",
      addable: true,
      description: "AWS",
      secrets: [],
      installed: false,
    },
    {
      package: "@ever-zero/proto-mcp",
      name: "mcp",
      aliases: ["mcp"],
      group: "Protocol plugins",
      addable: true,
      description: "MCP server",
      secrets: [],
      installed: true,
    },
    {
      package: "@ever-zero/kernel",
      name: "kernel",
      aliases: ["kernel"],
      group: "Framework packages",
      addable: false,
      description: "The kernel",
      secrets: [],
      installed: false,
    },
  ],
  skills: [
    {
      name: "seo-audit",
      family: "content",
      rank: "optional",
      description: "SEO",
      when: "Content sites",
    },
    {
      name: "query-postgres",
      family: "data-source",
      rank: "default",
      description: "Postgres",
      when: "Postgres sites",
    },
  ],
};

test("the catalogue offers what is addable and not installed, grouped", () => {
  const groups = addablePlugins(catalog);
  assert.deepEqual(
    groups.map(([g, items]) => [g, items.map((p) => p.name)]),
    [["Deploy targets", ["aws", "vercel"]]],
    "installed and framework packages are left out",
  );
  assert.deepEqual(
    addablePlugins(catalog, "deploy-VERCEL").flatMap(([, items]) => items.map((p) => p.name)),
    ["vercel"],
    "an alias matches, whatever the case",
  );
  assert.deepEqual(addablePlugins(undefined), []);
});

test("catalogued skills, recommended first", () => {
  assert.deepEqual(
    catalogSkills(catalog).map((s) => s.name),
    ["query-postgres", "seo-audit"],
  );
  assert.deepEqual(
    catalogSkills(catalog, "content").map((s) => s.name),
    ["seo-audit"],
  );
  assert.equal(rankLabel("default"), "Default");
  assert.equal(rankLabel("constructor"), null);
});

test("add and remove are verbs of their own", () => {
  assert.equal(
    resultTitle({ action: "add", plugin: "@ever-zero/deploy-vercel", ok: true, result: null }),
    "Added @ever-zero/deploy-vercel",
  );
  assert.equal(
    resultTitle({ action: "remove", plugin: "@ever-zero/x", ok: false, result: null }),
    "`0 remove` @ever-zero/x failed",
  );
  assert.equal(
    resultTitle({ action: "enable", plugin: "@ever-zero/x", ok: false, result: null }),
    "`0 plugin enable` @ever-zero/x failed",
  );
});

test("added packages the census cannot list, and what may be removed", () => {
  const withWired = {
    ...catalog,
    plugins: [
      ...catalog.plugins,
      {
        package: "@ever-zero/proto-rest",
        name: "rest",
        aliases: ["rest"],
        group: "Protocol plugins",
        addable: true,
        description: "REST",
        secrets: [],
        installed: true,
        declared_only: true,
      },
    ],
  };
  assert.deepEqual(
    declaredOnly(withWired).map((p) => p.name),
    ["rest"],
  );
  assert.deepEqual(declaredOnly(undefined), []);
  assert.equal(removable(withWired, "@ever-zero/proto-mcp"), true);
  assert.equal(removable(withWired, "@ever-zero/kernel"), false, "the framework's own");
  assert.equal(removable(withWired, "@types/node"), false, "not in the catalogue");
});
