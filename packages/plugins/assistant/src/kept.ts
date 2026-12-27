import { createSignal } from "solid-js";

/** A confirmed call's values shown once: in the confirmation's answer only, kept in memory here. */
export interface ShownOnce {
  tool_call_id: string;
  action: string;
  values: Record<string, unknown>;
}

// What the assistant panel keeps of its confirmations, in this page's memory only and outside any
// one panel: closing the panel (Ctrl/Cmd+J) while a confirmation runs, and opening it again, leaves
// its answer's values waiting for their conversation, and its buttons waiting for the answer. A
// full reload clears it (signing out is one); another account signed in on the page starts it
// afresh.

/** The values shown once, by conversation and then by tool call. */
export const [held, setHeld] = createSignal<Record<string, Record<string, ShownOnce>>>({});
/** The calls whose values were shown, as `seenKey(conversation, toolCall)`. */
export const [seen, setSeen] = createSignal<ReadonlySet<string>>(new Set());
/** The conversations whose confirmation is on its way. */
export const [answering, setAnswering] = createSignal<ReadonlySet<string>>(new Set());
/** The messages whose confirmation was answered. */
export const [answered, setAnswered] = createSignal<ReadonlySet<string>>(new Set());

export const seenKey = (conversation: string, toolCall: string) => `${conversation} ${toolCall}`;

let account: string | undefined;

/** Keeps what is kept for `id` only: another account's is dropped. */
export function keepFor(id: string | undefined) {
  if (!id || id === account) return;
  if (account !== undefined) forgetAll();
  account = id;
}

/** Drops everything kept. */
export function forgetAll() {
  setHeld({});
  setSeen(new Set<string>());
  setAnswering(new Set<string>());
  setAnswered(new Set<string>());
  account = undefined;
}
