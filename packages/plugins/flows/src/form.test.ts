/// <reference types="node" />
import { describe, expect, it } from "vitest";
import { formOf, words } from "./form";
import type { Kinds } from "./kinds";
import { placeholderFixture } from "./test/fixtures";

const kinds = (placeholderFixture() as { kinds: Kinds }).kinds;
const inputsOf = (id: string) => kinds.steps.find((k) => k.id === id)?.inputs ?? null;

describe("the form of a kind's schema", () => {
  it("reads the schemas the server describes", () => {
    expect(formOf(inputsOf("check"))).toEqual([
      { name: "for", path: "/for", label: "For", kind: "string", required: false },
      {
        name: "url",
        path: "/url",
        label: "Url",
        kind: "string",
        required: true,
        format: "uri",
      },
    ]);
    expect(formOf(inputsOf("backup"))).toEqual([
      {
        name: "scope",
        path: "/scope",
        label: "Scope",
        kind: "enum",
        required: false,
        values: ["databases", "files"],
      },
    ]);
    expect(formOf(inputsOf("rollback"))[0]?.kind).toBe("boolean");
    // Any object (an `if`'s condition holder): no fields, the editor shows JSON.
    expect(formOf(inputsOf("if"))).toEqual([]);
  });

  it("covers numbers, string lists, nested objects and the rest as JSON", () => {
    const fields = formOf({
      type: "object",
      required: ["count", "http"],
      properties: {
        count: { type: "integer", minimum: 1, maximum: 5, default: 2, title: "How many" },
        hosts: { type: "array", items: { type: "string" } },
        tags: { type: "array", items: { type: "object" } },
        http: {
          type: "object",
          description: "Where to call.",
          required: ["url"],
          properties: { url: { type: ["string", "null"] }, method: { const: "GET" } },
        },
        either: { oneOf: [{ type: "string" }, { type: "number" }] },
      },
    });
    expect(fields.map((f) => [f.name, f.kind, f.required])).toEqual([
      ["count", "number", true],
      ["hosts", "strings", false],
      ["tags", "json", false],
      ["http", "object", true],
      ["either", "json", false],
    ]);
    expect(fields[0]).toMatchObject({ label: "How many", minimum: 1, maximum: 5, default: 2 });
    expect(fields[3]?.description).toBe("Where to call.");
    expect(fields[3]?.fields).toEqual([
      { name: "url", path: "/http/url", label: "Url", kind: "string", required: true },
      {
        name: "method",
        path: "/http/method",
        label: "Method",
        kind: "enum",
        required: false,
        values: ["GET"],
      },
    ]);
  });

  it("stops nesting objects at a depth, and escapes paths", () => {
    let schema: { [key: string]: unknown } = { type: "string" };
    for (let i = 0; i < 12; i += 1) schema = { type: "object", properties: { "a/b": schema } };
    let depth = 0;
    for (let field = formOf(schema as never)[0]; field?.kind === "object"; depth += 1) {
      field = field.fields?.[0];
    }
    expect(depth).toBe(8);
    expect(formOf(schema as never)[0]?.path).toBe("/a~1b");
    expect(words("commit_short")).toBe("Commit short");
    expect(formOf("not a schema")).toEqual([]);
  });
});
