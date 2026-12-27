/**
 * The list editor's view of a document (plan §8): what the list can show, read from the steps and
 * edges, and the steps and edges written back from it.
 *
 * The grammar: the main line is a list of lines; a line is a step with an optional "if this
 * fails" chain, or an `if` with a chain for yes and one for no. Allowed edges: a main step to the
 * next main step (`success` or `always`); a main step to the first step of its failure chain
 * (`failure`); a chain step to the next one (`success`); an `if` to the first step of each branch
 * (`true`, `false`), and each branch's last step (or the `if` itself for an empty branch) to the
 * next main step (`success`, or the branch's `true` or `false`). Anything else (two entries, a
 * second failure level, a join into or out of a failure chain, two next steps from one step) is
 * not expressible: the list shows the document read-only and offers the canvas.
 *
 * A document without steps (a blank workflow) is the empty list.
 */

import {
  durationSeconds,
  type Edge,
  type FlowDocument,
  own,
  type Step,
  type When,
} from "./document";

/** A step as the list holds it; every other field is kept from the document by id. */
export interface ListStep {
  /** Absent for a step added in the list: {@link fromList} gives it `<kind>_<n>`. */
  id?: string;
  kind: string;
  name?: string;
}

export type Line =
  | {
      type: "step";
      step: ListStep;
      /** How the next line follows this one: once it succeeded, or once it settled either way. */
      continues: "success" | "always";
      /** What runs when it fails, in order. */
      ifFails: ListStep[];
    }
  | { type: "if"; step: ListStep; whenTrue: ListStep[]; whenFalse: ListStep[] };

export interface ListView {
  lines: Line[];
}

export type ToList = { ok: true; view: ListView } | { ok: false; reason: string; step?: string };

/** Whether a step of `kind` answers yes or no (an `if`): its edges are `true` and `false`. */
export type Branching = (kind: string) => boolean;

/** The longest `timeout` a step of `kind` may name, in seconds; `undefined` for a kind not known. */
export type Longest = (kind: string) => number | undefined;

/** The longest step id. */
const MAX_ID_CHARS = 40;

class NotExpressible extends Error {
  constructor(
    message: string,
    readonly step?: string,
  ) {
    super(message);
  }
}

function refuse(reason: string, step?: string): never {
  throw new NotExpressible(reason, step);
}

/** The document as list lines, or why the list cannot show it. */
export function toList(document: FlowDocument, branches: Branching): ToList {
  try {
    return { ok: true, view: read(document, branches) };
  } catch (e) {
    if (!(e instanceof NotExpressible)) throw e;
    return e.step === undefined
      ? { ok: false, reason: e.message }
      : { ok: false, reason: e.message, step: e.step };
  }
}

function read(document: FlowDocument, branches: Branching): ListView {
  const ids = Object.keys(document.steps);
  const edges = document.edges ?? [];
  const incoming = new Map<string, number>(ids.map((id) => [id, 0]));
  const outgoing = new Map<string, Edge[]>(ids.map((id) => [id, []]));
  for (const edge of edges) {
    for (const end of [edge.from, edge.to]) {
      if (own(document.steps, end) === undefined) {
        refuse(`an edge names \`${end}\`, which is not a step`);
      }
    }
    incoming.set(edge.to, (incoming.get(edge.to) ?? 0) + 1);
    outgoing.get(edge.from)?.push(edge);
  }
  if (ids.length === 0) return { lines: [] };
  const entries = ids.filter((id) => incoming.get(id) === 0);
  if (entries.length !== 1) {
    refuse(
      entries.length === 0
        ? "every step has a step before it"
        : `${entries.join(", ")} all start the workflow; the list shows one start`,
    );
  }
  const placed = new Set<string>();
  const stepOf = (id: string): ListStep => {
    if (placed.has(id)) refuse(`\`${id}\` is reached twice`, id);
    placed.add(id);
    const step = own(document.steps, id) as Step;
    return step.name === undefined
      ? { id, kind: step.kind }
      : { id, kind: step.kind, name: step.name };
  };
  const isIf = (id: string) => branches((own(document.steps, id) as Step).kind);
  const outs = (id: string) => outgoing.get(id) ?? [];
  const into = (id: string) => incoming.get(id) ?? 0;
  /** The chain from `first` (reached by one edge) along `success` edges; where it meets others. */
  const chain = (first: string): { steps: ListStep[]; meets?: string } => {
    const steps: ListStep[] = [];
    let here = first;
    for (;;) {
      if (isIf(here)) refuse(`\`${here}\` answers yes or no inside a chain`, here);
      steps.push(stepOf(here));
      const next = outs(here);
      if (next.length === 0) return { steps };
      const [edge] = next;
      if (next.length > 1 || edge === undefined) {
        refuse(`\`${here}\` leads to more than one step inside a chain`, here);
      }
      if (edge.when !== "success") {
        refuse(`\`${here}\` continues on \`${edge.when}\`; a chain continues on success`, here);
      }
      if (into(edge.to) !== 1) return { steps, meets: edge.to };
      here = edge.to;
    }
  };
  const branch = (edge: Edge | undefined): { steps: ListStep[]; meets?: string } => {
    if (edge === undefined) return { steps: [] };
    return into(edge.to) === 1 ? chain(edge.to) : { steps: [], meets: edge.to };
  };
  const lines: Line[] = [];
  let here: string | undefined = entries[0];
  while (here !== undefined) {
    const from: string = here;
    const next = outs(from);
    if (isIf(from)) {
      const step = stepOf(from);
      const yes = next.filter((e) => e.when === "true");
      const no = next.filter((e) => e.when === "false");
      if (yes.length + no.length !== next.length) {
        refuse(`\`${from}\` answers yes or no; it continues on \`true\` or \`false\``, from);
      }
      if (yes.length > 1 || no.length > 1) {
        refuse(`\`${from}\` has two steps for one answer`, from);
      }
      const whenTrue = branch(yes[0]);
      const whenFalse = branch(no[0]);
      if (whenTrue.meets !== whenFalse.meets) {
        refuse(`the answers of \`${from}\` do not meet at one step`, from);
      }
      if (whenTrue.meets !== undefined && into(whenTrue.meets) !== 2) {
        refuse(`\`${whenTrue.meets}\` is reached from outside the answers of \`${from}\``);
      }
      lines.push({ type: "if", step, whenTrue: whenTrue.steps, whenFalse: whenFalse.steps });
      here = whenTrue.meets;
      continue;
    }
    const step = stepOf(from);
    if (next.some((e) => e.when === "true" || e.when === "false")) {
      refuse(`\`${from}\` does not answer yes or no`, from);
    }
    const failures = next.filter((e) => e.when === "failure");
    const onward = next.filter((e) => e.when === "success" || e.when === "always");
    if (failures.length > 1) refuse(`\`${from}\` has two chains for a failure`, from);
    if (onward.length > 1) refuse(`\`${from}\` leads to two next steps`, from);
    let ifFails: ListStep[] = [];
    const [failure] = failures;
    if (failure !== undefined) {
      if (into(failure.to) !== 1) {
        refuse(`\`${failure.to}\` runs after a failure and after other steps too`, failure.to);
      }
      const found = chain(failure.to);
      if (found.meets !== undefined) {
        refuse(`what runs when \`${from}\` fails leads back to \`${found.meets}\``, from);
      }
      ifFails = found.steps;
    }
    const [then] = onward;
    if (then !== undefined && into(then.to) !== 1) {
      refuse(`\`${then.to}\` follows more than one step`, then.to);
    }
    lines.push({
      type: "step",
      step,
      continues: then?.when === "always" ? "always" : "success",
      ifFails,
    });
    here = then?.to;
  }
  const left = ids.find((id) => !placed.has(id));
  if (left !== undefined) refuse(`\`${left}\` is not on a line the list shows`, left);
  return { lines };
}

/** Every step of the view, in order. */
function stepsOf(view: ListView): ListStep[] {
  return view.lines.flatMap((line) =>
    line.type === "step"
      ? [line.step, ...line.ifFails]
      : [line.step, ...line.whenTrue, ...line.whenFalse],
  );
}

/**
 * Refuses (`RangeError`) a step the view holds where its kind cannot go: a step line or a chain
 * step whose kind answers yes or no (the server refuses an `if`'s `success` edges, and the list
 * reads an `if` only as an `if` line), and an `if` line whose kind does not (the server refuses its
 * `true` and `false` edges).
 */
function checkKinds(view: ListView, branches: Branching): void {
  const named = (step: ListStep) => `\`${step.id ?? step.kind}\``;
  for (const line of view.lines) {
    const answers = branches(line.step.kind);
    if (line.type === "step" && answers) {
      throw new RangeError(`${named(line.step)} answers yes or no: it belongs on an if line`);
    }
    if (line.type === "if" && !answers) {
      throw new RangeError(
        `${named(line.step)} does not answer yes or no: it cannot be an if line`,
      );
    }
    const chains = line.type === "step" ? [line.ifFails] : [line.whenTrue, line.whenFalse];
    const inside = chains.flat().find((step) => branches(step.kind));
    if (inside !== undefined) {
      throw new RangeError(`${named(inside)} answers yes or no inside a chain`);
    }
  }
}

/**
 * The document with `steps` and `edges` rebuilt from the view. Every other field of a step is
 * kept from `base` by id (`retry`, `layout`; `on` and `with` only while its kind is the one `base`
 * has, since another kind takes neither; `timeout` while its kind is the one `base` has or the new
 * kind takes that long, which `longest` says, from `flows.kinds`), and every other part of the
 * document as `base` has it. A step without an id gets `<kind>_<n>`, the smallest `n` that no step
 * of `base` or of the view uses (so a removed step's fields never reach a new one). A step where
 * its kind cannot go is refused (`branches` says which kinds answer yes or no).
 */
export function fromList(
  view: ListView,
  base: FlowDocument,
  branches: Branching,
  longest: Longest,
): FlowDocument {
  checkKinds(view, branches);
  const all = stepsOf(view);
  const taken = new Set<string>(Object.keys(base.steps));
  for (const step of all) if (step.id !== undefined) taken.add(step.id);
  const ids = new Map<ListStep, string>();
  const steps: [string, Step][] = [];
  for (const step of all) {
    let id = step.id;
    if (id === undefined) {
      for (let n = 1; id === undefined || taken.has(id); n += 1) {
        const suffix = `_${n}`;
        id = `${step.kind.slice(0, MAX_ID_CHARS - suffix.length)}${suffix}`;
      }
      taken.add(id);
    }
    if (steps.some(([seen]) => seen === id)) {
      throw new RangeError(`the list holds the step \`${id}\` twice`);
    }
    ids.set(step, id);
    const was = own(base.steps, id);
    const kept: Step = { kind: step.kind };
    if (step.name !== undefined) kept.name = step.name;
    const sameKind = was?.kind === step.kind;
    if (sameKind && was?.on !== undefined) kept.on = was.on;
    if (sameKind && was?.with !== undefined) kept.with = was.with;
    // The server refuses a timeout longer than the kind's longest (`limits.timeout`), and the list
    // cannot show one to change it.
    const seconds = was?.timeout === undefined ? undefined : durationSeconds(was.timeout);
    const most = longest(step.kind);
    const fits = seconds !== undefined && most !== undefined && seconds <= most;
    if (was?.timeout !== undefined && (sameKind || fits)) kept.timeout = was.timeout;
    if (was?.retry !== undefined) kept.retry = was.retry;
    if (was?.layout !== undefined) kept.layout = was.layout;
    steps.push([id, kept]);
  }
  const idOf = (step: ListStep) => ids.get(step) as string;
  const edges: Edge[] = [];
  const edge = (from: string, to: string, when: When) => edges.push({ from, to, when });
  /** Edges from `from` along a chain (the first one `when`); its last step, or `from` if empty. */
  const chain = (from: string, chainSteps: ListStep[], when: When): string => {
    let before = from;
    let how = when;
    for (const step of chainSteps) {
      edge(before, idOf(step), how);
      before = idOf(step);
      how = "success";
    }
    return before;
  };
  view.lines.forEach((line, index) => {
    const after = view.lines[index + 1];
    const next = after === undefined ? undefined : idOf(after.step);
    const id = idOf(line.step);
    if (line.type === "step") {
      if (next !== undefined) edge(id, next, line.continues);
      chain(id, line.ifFails, "failure");
      return;
    }
    for (const [answer, branchSteps] of [
      ["true", line.whenTrue],
      ["false", line.whenFalse],
    ] as const) {
      const last = chain(id, branchSteps, answer);
      if (next !== undefined) edge(last, next, last === id ? answer : "success");
    }
  });
  const document: FlowDocument = {
    schema: base.schema,
    name: base.name,
    steps: Object.fromEntries(steps),
  };
  if (base.description !== undefined) document.description = base.description;
  if (base.inputs !== undefined) document.inputs = base.inputs;
  if (base.settings !== undefined) document.settings = base.settings;
  if (base.triggers !== undefined) document.triggers = base.triggers;
  if (edges.length > 0) document.edges = edges;
  return document;
}
