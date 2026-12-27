/**
 * The registered step and trigger kinds as `flows.kinds` lists them (`StepKindSpec::describe`,
 * `TriggerKindSpec::describe` in `crates/contracts/flow`): what the editors need of each.
 */

import type { Json, TargetKind } from "./document";

/** The kind of a declared value. */
export type ValueKind = "string" | "number" | "boolean" | "object" | "array" | "any";

/** A value a kind declares: a step's output, a trigger's field. */
export interface Declared {
  name: string;
  kind: ValueKind;
  description: string;
}

export interface StepKindInfo {
  id: string;
  owner: string;
  title: string;
  /** The list line, with `{on}` and `{with.<field>}` slots. */
  sentence: string;
  /** The JSON Schema of `with`. */
  inputs: Json;
  outputs: Declared[];
  /** The target a step must name, if any. */
  on: TargetKind | null;
  /** It answers yes or no (an `if`): its edges are `true` and `false`. */
  branches: boolean;
  /** The longest `timeout` a step of it may name, in seconds. */
  max_timeout_s: number;
}

export interface TriggerKindInfo {
  id: string;
  owner: string;
  title: string;
  /** The list line, with `{filter.<field>}` slots. */
  sentence: string;
  /** The JSON Schema of `filter`. */
  filter: Json;
  fields: Declared[];
}

/** What `flows.kinds` answers. */
export interface Kinds {
  steps: StepKindInfo[];
  triggers: TriggerKindInfo[];
}

export function stepKind(kinds: Kinds, id: string): StepKindInfo | undefined {
  return kinds.steps.find((k) => k.id === id);
}

export function triggerKind(kinds: Kinds, id: string): TriggerKindInfo | undefined {
  return kinds.triggers.find((k) => k.id === id);
}

/** Whether a step of `kind` answers yes or no, for {@link toList}: unknown kinds do not. */
export function branching(kinds: Kinds): (kind: string) => boolean {
  return (kind) => stepKind(kinds, kind)?.branches === true;
}

/**
 * The longest `timeout` a step of `kind` may name, in seconds, for {@link fromList}: an unknown
 * kind gives none.
 */
export function longestTimeout(kinds: Kinds): (kind: string) => number | undefined {
  return (kind) => stepKind(kinds, kind)?.max_timeout_s;
}
