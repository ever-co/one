/**
 * The placeholder menu: exactly the placeholders that resolve where they are written, by the
 * server's rules (`RefCheck::why` in `crates/contracts/flow/src/validate.rs`), so whatever a
 * person picks saves. Checked against `crates/contracts/flow/fixtures/placeholders.json`, which
 * the server's validator writes.
 *
 * - In a step (`with`, `on`): every input; `workspace.id` and `workspace.name`; the fields every
 *   trigger of the document gives (when a trigger's kind is not registered, any field passes:
 *   the menu offers the fields of the registered ones); and the declared outputs of every step a
 *   path of edges leads from to this one, whatever the edges' `when`.
 * - In a trigger's filter: the inputs and the workspace only.
 * - In an input's default: none (a default is a plain value).
 */

import { type FlowDocument, own } from "./document";
import { type Kinds, stepKind, triggerKind, type ValueKind } from "./kinds";

export type Namespace = "trigger" | "inputs" | "steps" | "workspace";

/** One entry of the menu. */
export interface Placeholder {
  /** As written in the document: `{{steps.deploy.address}}`. */
  text: string;
  namespace: Namespace;
  /** What it holds, when declared. */
  kind?: ValueKind;
  description?: string;
}

/** Where a placeholder is written. */
export type Place = { in: "step"; step: string } | { in: "filter" } | { in: "default" };

const WORKSPACE: readonly Placeholder[] = [
  { text: "{{workspace.id}}", namespace: "workspace", kind: "string", description: "The id." },
  {
    text: "{{workspace.name}}",
    namespace: "workspace",
    kind: "string",
    description: "The name.",
  },
];

/** Whether `name` can be a word of a placeholder's path (lower-case letters, digits, `_`). */
function isWord(name: string): boolean {
  return /^[a-z0-9_]+$/.test(name);
}

/** Every step a path of edges leads from to `step` (edges whose ends are both steps). */
export function ancestors(document: FlowDocument, step: string): Set<string> {
  const before = new Map<string, string[]>();
  for (const edge of document.edges ?? []) {
    if (
      own(document.steps, edge.from) === undefined ||
      own(document.steps, edge.to) === undefined
    ) {
      continue;
    }
    before.set(edge.to, [...(before.get(edge.to) ?? []), edge.from]);
  }
  const seen = new Set<string>();
  const queue = [step];
  for (let here = queue.shift(); here !== undefined; here = queue.shift()) {
    for (const earlier of before.get(here) ?? []) {
      if (!seen.has(earlier)) {
        seen.add(earlier);
        queue.push(earlier);
      }
    }
  }
  return seen;
}

/** The trigger fields a step may read: those every trigger gives (see the module notes). */
function triggerFields(document: FlowDocument, kinds: Kinds): Placeholder[] {
  const triggers = (document.triggers ?? []).map((t) => triggerKind(kinds, t.kind));
  const known = triggers.filter((k) => k !== undefined);
  const allKnown = known.length === triggers.length;
  const out = new Map<string, Placeholder>();
  for (const kind of known) {
    for (const field of kind.fields) {
      const everywhere = known.every((k) => k.fields.some((f) => f.name === field.name));
      if (isWord(field.name) && (everywhere || !allKnown)) {
        out.set(field.name, {
          text: `{{trigger.${field.name}}}`,
          namespace: "trigger",
          kind: field.kind,
          description: field.description,
        });
      }
    }
  }
  return [...out.values()];
}

function inputs(document: FlowDocument): Placeholder[] {
  return Object.entries(document.inputs ?? {})
    .filter(([name]) => isWord(name))
    .map(([name, input]) => {
      const entry: Placeholder = { text: `{{inputs.${name}}}`, namespace: "inputs" };
      if (input.description !== undefined) entry.description = input.description;
      return entry;
    });
}

function outputs(document: FlowDocument, kinds: Kinds, step: string): Placeholder[] {
  const out: Placeholder[] = [];
  for (const id of ancestors(document, step)) {
    const source = own(document.steps, id);
    const kind = source === undefined || !isWord(id) ? undefined : stepKind(kinds, source.kind);
    for (const output of (kind?.outputs ?? []).filter((o) => isWord(o.name))) {
      out.push({
        text: `{{steps.${id}.${output.name}}}`,
        namespace: "steps",
        kind: output.kind,
        description: output.description,
      });
    }
  }
  return out;
}

const ORDER: readonly Namespace[] = ["trigger", "inputs", "steps", "workspace"];

/** The placeholders valid at `place`, by namespace (trigger, inputs, steps, workspace), then text. */
export function placeholderMenu(document: FlowDocument, kinds: Kinds, place: Place): Placeholder[] {
  if (place.in === "default") return [];
  const found = [...inputs(document), ...WORKSPACE];
  if (place.in === "step") {
    found.push(...triggerFields(document, kinds), ...outputs(document, kinds, place.step));
  }
  return found.sort(
    (a, b) =>
      ORDER.indexOf(a.namespace) - ORDER.indexOf(b.namespace) ||
      (a.text < b.text ? -1 : a.text > b.text ? 1 : 0),
  );
}
