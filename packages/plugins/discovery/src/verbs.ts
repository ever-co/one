/**
 * The verbs of an adopted thing as its resource page offers them (spec 080 decision 23): which
 * buttons, which are disabled and why, and what a refusal means in words. Pure, so each rule is
 * tested on its own.
 */
import { ApiProblem } from "@ever-one/plugin-sdk";
import { reasonOf, say } from "./api";
import { list, lookup, record, text, VERB_WORDS } from "./model";

/** The verbs the page offers as buttons, in this order. */
export const PAGE_VERBS = ["status", "logs", "start", "stop", "restart", "reload"] as const;

/** Verbs that only read what runs. */
const READS = new Set<string>(["status", "logs"]);

/** Whether a verb changes what runs (and so asks first and needs `discovery:operate`). */
export function changes(verb: string): boolean {
  return !READS.has(verb);
}

export const OPERATE_REASON =
  "Starting, stopping, restarting and reloading need the discovery:operate permission. Ask a team admin for it.";

/** One button of the page. */
export interface VerbButton {
  verb: string;
  label: string;
  changes: boolean;
  /** Why it cannot be pressed now, in words; `null` when it can. */
  disabled: string | null;
}

/** What the page knows about what it may ask of the place. */
export interface VerbState {
  canOperate: boolean;
  /** The place's sentence when its owner has not allowed reading (a 501 to a read). */
  readOff: string | null;
  /** The place's sentence when its owner has not allowed changes (a 501 to a change). */
  controlOff: string | null;
}

/** A verb as a button label: "Restart", "Logs". */
export function verbLabel(verb: string): string {
  const words = lookup(VERB_WORDS, verb) ?? text(verb);
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/**
 * The buttons for the verbs the adoption recorded (in the page's order). A change is disabled
 * when the place's owner turned changes (or reading) off, with the place's own sentence, and when
 * the person lacks `discovery:operate`; a read only when reading is off.
 */
export function verbButtons(verbs: unknown, state: VerbState): VerbButton[] {
  const recorded = new Set(list(verbs).filter((v): v is string => typeof v === "string"));
  return PAGE_VERBS.filter((v) => recorded.has(v)).map((verb) => {
    const isChange = changes(verb);
    const disabled = state.readOff
      ? state.readOff
      : isChange
        ? (state.controlOff ?? (state.canOperate ? null : OPERATE_REASON))
        : null;
    return { verb, label: verbLabel(verb), changes: isChange, disabled };
  });
}

/** The recorded verbs the page does not offer (yet), in words: "run a command, back up". */
export function notOffered(verbs: unknown): string {
  return list(verbs)
    .filter((v) => typeof v === "string" && !(PAGE_VERBS as readonly string[]).includes(v))
    .map((v) => lookup(VERB_WORDS, v) ?? text(v))
    .join(", ");
}

/** What a verb's refusal means, and what it tells the page about the other buttons. */
export interface ActProblem {
  tone: "warning" | "danger";
  title: string;
  text: string;
  /** `all`: nothing more may be asked; `changes`: only reads; `null`: nothing follows. */
  disable: "all" | "changes" | null;
}

/** A verb's refusal in words (the API's reasons, spec 080 §5 and the discovery page). */
export function actProblem(verb: string, error: unknown): ActProblem {
  const reason = reasonOf(error);
  const status = error instanceof ApiProblem ? error.status : 0;
  const what = (lookup(VERB_WORDS, verb) ?? text(verb)).toLowerCase();
  if (reason === "source_unsupported" || status === 501) {
    return {
      tone: "warning",
      title: changes(verb) ? "Changes are off on this server" : "Reading is off on this server",
      text: say(error),
      disable: changes(verb) ? "changes" : "all",
    };
  }
  if (reason === "aliases_refused") {
    return {
      tone: "warning",
      title: "Its place will not act on it",
      text: say(error),
      disable: "all",
    };
  }
  if (reason === "act_unconfirmed" || status === 504) {
    return {
      tone: "warning",
      title: "Not confirmed",
      text: `The place did not confirm the ${what} in time, so it may have run: check its status before trying again.`,
      disable: null,
    };
  }
  if (reason === "source_offline" || status === 503) {
    return {
      tone: "warning",
      title: "The place is offline",
      text: "It cannot be reached now (its agent is not connected). Nothing was asked of it; try again once it is back.",
      disable: null,
    };
  }
  if (status === 403) {
    return {
      tone: "danger",
      title: "Not allowed",
      text: changes(verb) ? OPERATE_REASON : say(error),
      disable: changes(verb) ? "changes" : "all",
    };
  }
  if (status === 404) {
    return {
      tone: "danger",
      title: "Not adopted any more",
      text: "This adoption was released, so nothing can be asked of it here.",
      disable: "all",
    };
  }
  return { tone: "danger", title: "Not done", text: say(error), disable: null };
}

/** The place's answer to `status` (or to a change, which reads the state back), in words. */
export function stateAnswer(answer: unknown): { state: string; since: string; detail: string } {
  const a = record(answer);
  return { state: text(a.state), since: text(a.since), detail: text(a.detail) };
}

/** The lines of a `logs` answer, as text (never more than the place sent, never objects). */
export function logLines(answer: unknown): string[] {
  return list(record(answer).lines).map((line) => text(line));
}

/** The name of one act (its `Idempotency-Key`): the same name is the same act at the place. */
export function actKey(uuid: string): string {
  return `console-${uuid}`.slice(0, 64);
}
