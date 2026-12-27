/// <reference types="node" />
import { describe, expect, it } from "vitest";
import type { Kinds } from "./kinds";
import { ancestors, placeholderMenu } from "./placeholders";
import { documentOf, placeholderFixture } from "./test/fixtures";

/** `fixtures/placeholders.json`, which the server's validator writes. */
interface MenuFixture {
  kinds: Kinds;
  documents: {
    name: string;
    document: unknown;
    steps: { [step: string]: string[] };
    filters: string[][];
    defaults: { [input: string]: string[] };
  }[];
}

const fixture = placeholderFixture() as MenuFixture;
const texts = (found: { text: string }[]) => found.map((p) => p.text).sort();

describe("the placeholder menu", () => {
  it("reads the fixture the validator writes", () => {
    // Control: five documents, with steps that read earlier steps and steps that read none.
    expect(fixture.documents.map((d) => d.name)).toEqual([
      "base",
      "fields-in-common",
      "unregistered-trigger",
      "no-trigger",
      "branches",
    ]);
    const menus = fixture.documents.flatMap((d) => Object.values(d.steps));
    expect(menus.some((m) => m.some((t) => t.startsWith("{{steps.")))).toBe(true);
    expect(menus.some((m) => !m.some((t) => t.startsWith("{{steps.")))).toBe(true);
    // Two registered trigger kinds give no field in common; beside a kind nobody registered,
    // any field passes, so the menu holds the fields of both.
    const fieldsAt = (name: string) =>
      (fixture.documents.find((d) => d.name === name)?.steps.check ?? []).filter((t) =>
        t.startsWith("{{trigger."),
      );
    expect(fieldsAt("fields-in-common")).toEqual([]);
    expect(fieldsAt("unregistered-trigger")).toEqual([
      "{{trigger.body}}",
      "{{trigger.branch}}",
      "{{trigger.commit}}",
      "{{trigger.delivery}}",
    ]);
  });

  for (const entry of fixture.documents) {
    it(`offers exactly what the validator accepts: ${entry.name}`, () => {
      const document = documentOf(entry.document);
      for (const [step, accepted] of Object.entries(entry.steps)) {
        const menu = placeholderMenu(document, fixture.kinds, { in: "step", step });
        expect(texts(menu), `${entry.name} / ${step}`).toEqual(accepted);
      }
      entry.filters.forEach((accepted, index) => {
        expect(
          texts(placeholderMenu(document, fixture.kinds, { in: "filter" })),
          `${index}`,
        ).toEqual(accepted);
      });
      for (const [input, accepted] of Object.entries(entry.defaults)) {
        expect(texts(placeholderMenu(document, fixture.kinds, { in: "default" })), input).toEqual(
          accepted,
        );
      }
    });
  }

  it("orders the menu by namespace, then text, with what each entry holds", () => {
    const base = fixture.documents.find((d) => d.name === "base");
    const document = documentOf(base?.document);
    const menu = placeholderMenu(document, fixture.kinds, { in: "step", step: "check" });
    expect(menu.map((p) => p.text)).toEqual([
      "{{trigger.branch}}",
      "{{trigger.commit}}",
      "{{inputs.app}}",
      "{{inputs.count}}",
      "{{steps.backup.backup}}",
      "{{steps.deploy.address}}",
      "{{steps.deploy.release}}",
      "{{workspace.id}}",
      "{{workspace.name}}",
    ]);
    expect(menu.find((p) => p.text === "{{steps.deploy.address}}")?.kind).toBe("string");
  });

  it("reads ancestors over every edge, whatever its `when`", () => {
    const branches = fixture.documents.find((d) => d.name === "branches");
    const document = documentOf(branches?.document);
    expect([...ancestors(document, "tell")].sort()).toEqual([
      "backup",
      "deploy",
      "mystery",
      "ok",
      "probe",
      "undo",
    ]);
    expect([...ancestors(document, "deploy")]).toEqual([]);
  });
});
