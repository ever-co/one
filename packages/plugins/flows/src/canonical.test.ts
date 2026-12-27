/// <reference types="node" />
import { describe, expect, it } from "vitest";
import { canonicalBytes, canonicalJson, canonicalText, compareText, hash } from "./canonical";
import { type FlowDocument, readDocument } from "./document";
import { canonicalFixtures, documentOf, fixtureHashes, refusalFixture } from "./test/fixtures";

describe("the canonical form", () => {
  const fixtures = canonicalFixtures();
  const hashes = fixtureHashes();

  it("reads the whole fixture set", () => {
    // Control: the set the server writes is there (seven documents today).
    expect(fixtures.map((f) => f.name)).toEqual(Object.keys(hashes).sort());
    expect(fixtures.length).toBeGreaterThanOrEqual(7);
  });

  for (const fixture of canonicalFixtures()) {
    it(`writes the server's bytes and hash for ${fixture.name}`, async () => {
      const document = documentOf(fixture.input);
      const bytes = canonicalBytes(document);
      expect(Buffer.from(bytes).toString("utf8")).toBe(fixture.canonical.toString("utf8"));
      expect(Buffer.compare(Buffer.from(bytes), fixture.canonical)).toBe(0);
      expect(await hash(document)).toBe(hashes[fixture.name]);
      // The canonical bytes read back to themselves.
      const again = documentOf(JSON.parse(fixture.canonical.toString("utf8")));
      expect(canonicalText(again)).toBe(fixture.canonical.toString("utf8"));
    });
  }

  it("does not depend on key order, whitespace, nulls or empty parts", () => {
    const bare = documentOf({ schema: "ever-flow/v1", name: "n", steps: { a: { kind: "wait" } } });
    const padded = documentOf(
      JSON.parse(`{ "edges": [], "triggers": [], "settings": { "hosts": [], "concurrency": null },
        "inputs": {}, "description": null,
        "steps": { "a": { "name": null, "with": {}, "kind": "wait" }, "b": null },
        "name": "n", "schema": "ever-flow/v1" }`),
    );
    expect(canonicalText(padded)).toBe(canonicalText(bare));
    expect(canonicalText(bare)).toBe(
      '{"name":"n","schema":"ever-flow/v1","steps":{"a":{"kind":"wait"}}}',
    );
    // A part of only nulls is judged before they are dropped, as the server does.
    const nulls = documentOf({
      schema: "ever-flow/v1",
      name: "n",
      steps: { a: { kind: "wait", with: { gone: null } } },
    });
    expect(canonicalText(nulls)).toContain('"with":{}');
  });

  it("sorts edge ends by code point, not by UTF-16 code unit", () => {
    // Control: UTF-16 order puts the astral character first.
    expect("\u{1F680}" < "｡").toBe(true);
    expect(compareText("｡", "\u{1F680}")).toBeLessThan(0);
    expect(compareText("a", "ab")).toBeLessThan(0);
    expect(compareText("b", "b")).toBe(0);
  });

  it("writes a negative zero built in code as 0, as the server receives it", () => {
    const document: FlowDocument = {
      schema: "ever-flow/v1",
      name: "n",
      steps: { a: { kind: "wait", layout: { x: -0, y: 0 } } },
    };
    expect(canonicalText(document)).toContain('"layout":{"x":0,"y":0}');
    expect(canonicalJson([null, { a: null, b: [null] }])).toBe('[null,{"b":[null]}]');
  });
});

describe("reading a document", () => {
  const sample = () =>
    JSON.parse(`{
      "schema": "ever-flow/v1", "name": "Deploy",
      "steps": {
        "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } },
        "deploy": { "kind": "deploy", "timeout": "20m", "retry": { "attempts": 2, "backoff": "30s" } }
      },
      "edges": [{ "from": "backup", "to": "deploy", "when": "success" }]
    }`);
  const firstProblem = (value: unknown) => {
    const read = readDocument(value);
    if (read.ok) throw new Error("read as a document");
    return read.problems[0];
  };

  it("reads the sample (the control of every refusal below)", () => {
    expect(readDocument(sample()).ok).toBe(true);
  });

  // What the server's reader refuses, and where, comes from the file it writes
  // (`fixtures/refusals.json`), not from expectations written here.
  const fixture = refusalFixture();

  it("has the server's refusal cases", () => {
    // Control: the file is there, with the cases this reader once had by hand and the shapes
    // serde alone read (a struct as a list, a word as an object).
    const names = fixture.refused.map((c) => c.name);
    for (const name of [
      "float",
      "negative_zero",
      "unknown_field",
      "step_as_a_list",
      "when_as_an_object",
      "fifty_one_unknown_fields",
      "fifty_one_bad_keys",
      "fifty_one_bad_steps",
      "integer_like_keys",
    ]) {
      expect(names).toContain(name);
    }
    expect(fixture.read.map((c) => c.name)).toContain("sample");
  });

  // As many problems as the server reports (at most 50), the first where it is (object keys in code
  // point order on both sides).
  for (const refused of fixture.refused) {
    it(`refuses ${refused.name} as the server does, where it does`, () => {
      expect(firstProblem(refused.document)).toMatchObject({
        code: refused.code,
        path: refused.path,
      });
      const read = readDocument(refused.document);
      expect(read.ok ? 0 : read.problems.length).toBe(refused.count);
    });
  }

  // What this reader reads is the server's document, to the byte.
  for (const read of fixture.read) {
    it(`reads ${read.name} as the server does`, () => {
      const result = readDocument(read.document);
      if (!result.ok) throw new Error(`refused: ${JSON.stringify(result.problems)}`);
      expect(canonicalText(result.document)).toBe(read.canonical);
    });
  }

  it("refuses text the server's JSON reader refuses, which its file cannot hold", () => {
    // A lone surrogate (UTF-8 cannot hold it, so the server's fixture cannot either); a pair is
    // fine.
    const lone = JSON.parse(JSON.stringify(sample()).replace('"databases"', '"data\\ud800"'));
    expect(firstProblem(lone)?.path).toBe("/steps/backup/with/scope");
    const pair = sample();
    pair.steps.backup.with.scope = "data\u{1F680}";
    expect(readDocument(pair).ok).toBe(true);
  });

  // The limit holds for the whole document, not only at `scan`'s entry.
  it("reports at most 50 problems, the first ones in order", () => {
    const problemsOf = (value: unknown) => {
      const read = readDocument(value);
      if (read.ok) throw new Error("read as a document");
      return read.problems.map((p) => p.path);
    };
    const numbered = <T>(n: number, name: (i: string) => T): T[] =>
      Array.from({ length: n }, (_, i) => name(String(i + 1).padStart(2, "0")));
    const unknown = (n: number) => {
      const value = sample();
      for (const key of numbered(n, (i) => `qa_unknown_${i}`)) value[key] = 1;
      return value;
    };
    // 51 unknown top-level fields: the first 50.
    expect(problemsOf(unknown(51))).toEqual(numbered(50, (i) => `/qa_unknown_${i}`));
    // 51 bad keys inside one value (`scan`'s loop over an object's keys): the first 50.
    const keys = sample();
    keys.steps.backup.with = Object.fromEntries(numbered(51, (i) => [`é_${i}`, 1] as const));
    expect(problemsOf(keys)).toEqual(numbered(50, (i) => `/steps/backup/with/é_${i}`));
    // Control: 50 unknown fields, all 50.
    expect(problemsOf(unknown(50))).toEqual(numbered(50, (i) => `/qa_unknown_${i}`));
  });
});
