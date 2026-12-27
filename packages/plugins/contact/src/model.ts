/**
 * The contact form's pure rules: the reason, the limits the server enforces, the request body and
 * how its refusals map back onto fields. No Solid, no DOM — `node --test` runs `model.test.mjs`
 * against this file as it is.
 */

// ── the API ─────────────────────────────────────────────────────────────────

/** `POST /v1/contact` → 201. */
export interface Received {
  id: string;
  reason: string;
}

export interface LeadBody {
  reason: string;
  first_name: string;
  last_name: string;
  email: string;
  company: string;
  employees: number;
  servers: number;
  kubernetes: boolean;
  message: string;
}

export const DEFAULT_REASON = "Enterprise";
export const MAX_REASON = 64;
export const MAX_NAME = 100;
export const MAX_EMAIL = 320;
export const MAX_COMPANY = 200;
export const MAX_MESSAGE = 5000;
export const MAX_COUNT = 10_000_000;

/** The 429 answer: five requests an hour per account. */
export const RATE_LIMITED = "Several requests were sent in the last hour; we'll be in touch.";

// ── the reason ──────────────────────────────────────────────────────────────

const chars = (s: string) => Array.from(s).length;

/** `?reason=`: free-form, trimmed, at most 64 characters; "Enterprise" when blank. */
export function contactReason(raw: unknown): string {
  const value = Array.isArray(raw) ? raw[0] : raw;
  const text = typeof value === "string" ? value.trim() : "";
  if (!text) return DEFAULT_REASON;
  return Array.from(text).slice(0, MAX_REASON).join("").trim() || DEFAULT_REASON;
}

/** The form for `reason` (billing's "Contact sales" links here). */
export function contactHref(reason = DEFAULT_REASON): string {
  return `/contact?reason=${encodeURIComponent(reason)}`;
}

/** What the person sees once the request is stored. */
export function receivedMessage(reason: string, email: string): string {
  return `Your ${reason} request has been received. We'll be in touch at ${email}.`;
}

// ── the form ────────────────────────────────────────────────────────────────

export interface LeadForm {
  first_name: string;
  last_name: string;
  email: string;
  company: string;
  /** As typed; empty means 0. */
  employees: string;
  servers: string;
  kubernetes: boolean;
  message: string;
}

export type Field = Exclude<keyof LeadForm, "kubernetes">;
export type FieldErrors = Partial<Record<Field, string>>;

export function emptyForm(): LeadForm {
  return {
    first_name: "",
    last_name: "",
    email: "",
    company: "",
    employees: "",
    servers: "",
    kubernetes: false,
    message: "",
  };
}

/** "Ada Lovelace" → first and last name, to start the form from the account's name. */
export function splitName(name: string): { first_name: string; last_name: string } {
  const parts = name.trim().split(/\s+/).filter(Boolean);
  if (parts.length === 0) return { first_name: "", last_name: "" };
  if (parts.length === 1) return { first_name: parts[0] ?? "", last_name: "" };
  return { first_name: parts.slice(0, -1).join(" "), last_name: parts.at(-1) ?? "" };
}

/** A count as typed (`1,200`, `1 200`, or empty for 0), or `null` when it is not 0–10,000,000. */
export function parseCount(raw: string): number | null {
  const text = raw.trim().replace(/[\s,_]/g, "");
  if (!text) return 0;
  if (!/^\d+$/.test(text)) return null;
  const n = Number(text);
  return n <= MAX_COUNT ? n : null;
}

/** The server's rules, checked before sending; empty when the form can go. */
export function validateLead(form: LeadForm): FieldErrors {
  const errors: FieldErrors = {};
  const text = (field: Field, max: number, what: string) => {
    const n = chars(form[field].trim());
    if (n === 0) errors[field] = `Enter ${what}.`;
    else if (n > max) errors[field] = `Keep it to ${max.toLocaleString("en-US")} characters.`;
  };
  text("first_name", MAX_NAME, "your first name");
  text("last_name", MAX_NAME, "your last name");
  text("email", MAX_EMAIL, "your work email");
  if (!errors.email) {
    const email = form.email.trim();
    if (!email.includes("@") || /\s/.test(email)) errors.email = "Enter a valid email address.";
  }
  text("company", MAX_COMPANY, "your company");
  for (const field of ["employees", "servers"] as const) {
    if (parseCount(form[field]) === null) {
      errors[field] = "Enter a whole number from 0 to 10,000,000.";
    }
  }
  text("message", MAX_MESSAGE, "a message");
  return errors;
}

/** The request body (trimmed, counts as numbers). Call after {@link validateLead} passes. */
export function leadBody(form: LeadForm, reason: string): LeadBody {
  return {
    reason,
    first_name: form.first_name.trim(),
    last_name: form.last_name.trim(),
    email: form.email.trim(),
    company: form.company.trim(),
    employees: parseCount(form.employees) ?? 0,
    servers: parseCount(form.servers) ?? 0,
    kubernetes: form.kubernetes,
    message: form.message.trim(),
  };
}

/** The field a 400 is about, read from the server's sentence ("the company is 1–200 characters"). */
export function fieldOfProblem(detail: string): Field | null {
  const text = detail.toLowerCase();
  if (text.includes("email")) return "email";
  if (text.includes("name")) return "first_name";
  if (text.includes("company")) return "company";
  if (text.includes("message")) return "message";
  if (text.includes("count")) return "employees";
  return null;
}

/** Characters used in the message, for its counter. */
export function messageLength(message: string): number {
  return chars(message.trim());
}
