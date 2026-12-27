/**
 * Privacy choices: what the shell may store and send beyond what signing in needs. Kept in
 * `localStorage` (`one.consent.v1`) with the policy version it answered; a new policy version asks
 * again. Small on purpose: the banner and the analytics sender are separate chunks that load only
 * when needed.
 */
import { createRoot, createSignal } from "solid-js";

/** The key the choice is stored under. */
export const CONSENT_KEY = "one.consent.v1";
/** Bump when the policy changes in a way people must answer again. */
export const CONSENT_POLICY = "2026-10-20";

/** What the shell keeps under "preferences" (removed when that is withdrawn). */
export const PREFERENCE_KEYS = ["one-sidebar-collapsed", "one-assistant"] as const;

/** What can be chosen; `necessary` (session, CSRF, this record) is always on. */
export interface ConsentChoice {
  preferences: boolean;
  analytics: boolean;
}

export interface Consent extends ConsentChoice {
  policy: string;
  necessary: true;
  /** When it was given (ISO 8601). */
  at: string;
}

export type ConsentCategory = keyof ConsentChoice | "necessary";

/** A stored choice, or `null` when there is none, it is unreadable, or answers another policy. */
export function parseConsent(raw: string | null, policy = CONSENT_POLICY): Consent | null {
  if (!raw) return null;
  try {
    const value = JSON.parse(raw) as Partial<Consent> | null;
    if (!value || typeof value !== "object" || value.policy !== policy) return null;
    return {
      policy,
      necessary: true,
      preferences: value.preferences === true,
      analytics: value.analytics === true,
      at: typeof value.at === "string" ? value.at : "",
    };
  } catch {
    return null;
  }
}

/** The record for `choice`, now. */
export function consentRecord(choice: ConsentChoice, at = new Date()): Consent {
  return {
    policy: CONSENT_POLICY,
    necessary: true,
    preferences: choice.preferences,
    analytics: choice.analytics,
    at: at.toISOString(),
  };
}

function storage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

function load(): Consent | null {
  try {
    return parseConsent(storage()?.getItem(CONSENT_KEY) ?? null);
  } catch {
    return null;
  }
}

const state = createRoot(() => {
  const [consent, setConsent] = createSignal<Consent | null>(load());
  const [open, setOpen] = createSignal(false);
  return { consent, setConsent, open, setOpen };
});

/** The current choice; `null` until the person has answered this policy. */
export const consent = state.consent;

/** Whether the banner shows: nothing answered yet, or the person asked to change it. */
export const consentShown = () => state.consent() === null || state.open();

/** Whether `category` is allowed (necessary always is). */
export function consented(category: ConsentCategory): boolean {
  if (category === "necessary") return true;
  return state.consent()?.[category] === true;
}

/** Saves a choice (and closes the banner). Withdrawn preferences take their stored values along. */
export function chooseConsent(choice: ConsentChoice): Consent {
  const record = consentRecord(choice);
  try {
    const store = storage();
    store?.setItem(CONSENT_KEY, JSON.stringify(record));
    if (!choice.preferences) for (const key of PREFERENCE_KEYS) store?.removeItem(key);
  } catch {
    // Storage blocked: the choice holds for this visit.
  }
  state.setConsent(record);
  state.setOpen(false);
  return record;
}

/** Opens the banner to change the choice (account menu, command palette). */
export function openConsent(): void {
  state.setOpen(true);
}

/** Closes the banner without changing anything (only once a choice exists). */
export function closeConsent(): void {
  if (state.consent()) state.setOpen(false);
}
