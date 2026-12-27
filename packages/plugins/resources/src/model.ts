// Pure helpers of the resources pages (spec 022 / H01), tested with `node --test`.

/** The system label that says where a resource managed elsewhere runs (`ever.runs-on`). */
export const RUNS_ON_LABEL = "ever.runs-on";

/**
 * Whether a resource stands for something that runs outside Ever One's deploys (its kind is
 * managed elsewhere: an adopted thing, spec 080), and where, from its `ever.runs-on` label; `null`
 * for every other resource, whose phase says where it stands.
 */
export function inPlace(
  resource: { kind: string; labels?: unknown },
  kinds: readonly { id: string; managed_elsewhere?: unknown }[],
): { place: string | null } | null {
  if (!kinds.some((k) => k.id === resource.kind && k.managed_elsewhere === true)) return null;
  const labels =
    resource.labels !== null &&
    typeof resource.labels === "object" &&
    !Array.isArray(resource.labels)
      ? (resource.labels as Record<string, unknown>)
      : {};
  const value = Object.hasOwn(labels, RUNS_ON_LABEL) ? labels[RUNS_ON_LABEL] : undefined;
  const place = typeof value === "string" ? value.trim() : "";
  return { place: place || null };
}

/** What a resource managed elsewhere says instead of a phase. */
export function inPlaceWords(where: { place: string | null }): string {
  return where.place ? `Runs on ${where.place}, managed in place` : "Managed in place";
}

/**
 * The kinds a person creates by hand ("New resource"): not a Zero site (it belongs to its Zero
 * project), and no kind managed elsewhere (an adopted thing is made by adopting it, spec 080; the
 * server refuses it with `managed-elsewhere`).
 */
export function creatableKinds<K extends { id: string; managed_elsewhere?: unknown }>(
  kinds: readonly K[],
): K[] {
  return kinds.filter((k) => k.id !== "zero-site" && k.managed_elsewhere !== true);
}

/** What the Settings tab offers for one resource. */
export interface SettingsOffer {
  /** Labels stay the person's on every resource. */
  labels: true;
  /** Place or move it on a target. */
  placement: boolean;
  /** Copy it to an environment. */
  clone: boolean;
  /** Protect it from deletion, and delete it. */
  danger: boolean;
  /** It is managed where it runs: its owner removes it (an adoption is released), not this tab. */
  managedInPlace: boolean;
  /**
   * The kinds could not be read, so whether it is managed elsewhere is not known: nothing that
   * places, clones or deletes it is offered until they are.
   */
  kindsUnknown: boolean;
}

/**
 * What the Settings tab offers: everything for a resource Ever One runs; for one managed elsewhere
 * (`inPlace`), its labels only, since the server refuses placing, cloning, protecting and deleting
 * it (`managed-elsewhere`). A Zero site is never placed by hand. Without the kinds (`null`: they
 * could not be read), its labels only as well: an adopted resource must not look like one Ever One
 * runs.
 */
export function settingsOffer(
  resource: { kind: string; labels?: unknown },
  kinds: readonly { id: string; managed_elsewhere?: unknown }[] | null,
): SettingsOffer {
  if (kinds === null) {
    return {
      labels: true,
      placement: false,
      clone: false,
      danger: false,
      managedInPlace: false,
      kindsUnknown: true,
    };
  }
  const managedInPlace = inPlace(resource, kinds) !== null;
  return {
    labels: true,
    placement: !managedInPlace && resource.kind !== "zero-site",
    clone: !managedInPlace,
    danger: !managedInPlace,
    managedInPlace,
    kindsUnknown: false,
  };
}

/** What a resource's card in the list offers. */
export interface CardOffer {
  /** "Plan and roll out", and "Place" or "Move". */
  placement: boolean;
  /** "Delete", on a live resource. */
  remove: boolean;
  /** "Restore", on a deleted one. */
  restore: boolean;
  /** Where it runs on its target ("Not placed on a target yet" without one). */
  placementNote: boolean;
}

/**
 * What a resource's card offers, by the same rule as the Settings tab (`settingsOffer`): a resource
 * managed elsewhere is never placed, deleted or restored by hand (the server refuses each with
 * `managed-elsewhere`), and has no target to name. A protected resource is not deleted; a Zero site
 * is not placed. Until the kinds are read (`null`), nothing that acts.
 */
export function cardOffer(
  resource: {
    kind: string;
    labels?: unknown;
    deleted_at?: string | null;
    prevent_destroy?: boolean;
  },
  kinds: readonly { id: string; managed_elsewhere?: unknown }[] | null,
): CardOffer {
  const offer = settingsOffer(resource, kinds);
  const deleted = Boolean(resource.deleted_at);
  return {
    placement: !deleted && offer.placement,
    remove: !deleted && offer.danger && resource.prevent_destroy !== true,
    restore: deleted && offer.danger,
    placementNote: !deleted && offer.placement,
  };
}

/** Labels as the console shows them (`team=web`), the person's first, the system's (`ever.*`) last. */
export function labelList(labels: Record<string, string>): string[] {
  return Object.entries(labels)
    .sort(
      ([a], [b]) =>
        Number(a.startsWith("ever.")) - Number(b.startsWith("ever.")) || a.localeCompare(b),
    )
    .map(([k, v]) => (v ? `${k}=${v}` : k));
}

/** A label selector as typed (`team=web, tier`): its terms, or `null` when a key is not a label key. */
export function parseLabels(text: string): Record<string, string> | null {
  const out: Record<string, string> = {};
  for (const term of text
    .split(",")
    .map((t) => t.trim())
    .filter(Boolean)) {
    const [key, ...rest] = term.split("=");
    const k = (key ?? "").trim();
    if (!/^[a-z][a-z0-9_.-]{0,62}$/.test(k)) return null;
    out[k] = rest.join("=").trim();
  }
  return out;
}

export interface PlanLike {
  environments: string[];
  resources: {
    environment: string;
    kind: string;
    name: string;
    action: string;
    changes?: string[];
  }[];
  missing: { environment: string; kind: string; name: string; deleted: boolean }[];
}

/** An import plan as lines, as `ever-one resources import --plan` prints it. */
export function planLines(plan: PlanLike): string[] {
  const mark: Record<string, string> = { create: "+", update: "~", unchanged: "=" };
  const lines = plan.environments.map((e) => `+ environment ${e}`);
  for (const s of plan.resources) {
    const changes = s.changes && s.changes.length > 0 ? `: ${s.changes.join(", ")}` : "";
    lines.push(`${mark[s.action] ?? "?"} ${s.environment}/${s.name} (${s.kind})${changes}`);
  }
  for (const m of plan.missing) {
    lines.push(
      `${m.deleted ? "-" : "?"} ${m.environment}/${m.name} (${m.kind}) is not in the manifest`,
    );
  }
  return lines;
}

/** A plan line as `PlanPreview` shows it (kept free of imports: the kit's type has this shape). */
export interface PlanRowLike {
  action: "create" | "update" | "unchanged" | "delete" | "missing" | "replace";
  target: string;
  kind?: string;
  changes?: string[];
}

/** An import plan as rows: new environments, then each resource, then those the file no longer has. */
export function planRows(plan: PlanLike): PlanRowLike[] {
  const rows: PlanRowLike[] = plan.environments.map((e) => ({
    action: "create",
    target: e,
    kind: "environment",
  }));
  for (const s of plan.resources) {
    const action =
      s.action === "create" || s.action === "update" || s.action === "unchanged"
        ? s.action
        : "update";
    rows.push({
      action,
      target: `${s.environment}/${s.name}`,
      kind: s.kind,
      changes: s.changes && s.changes.length > 0 ? s.changes : undefined,
    });
  }
  for (const m of plan.missing) {
    rows.push({
      action: m.deleted ? "delete" : "missing",
      target: `${m.environment}/${m.name}`,
      kind: m.kind,
    });
  }
  return rows;
}

/**
 * Why a text is not JSON, with where: the parser's message and, when it gives a position, the
 * line and column. `null` when it parses.
 */
export function jsonProblem(text: string): string | null {
  try {
    JSON.parse(text);
    return null;
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    const at = /position (\d+)/.exec(message);
    if (!at) return message;
    const position = Number(at[1]);
    const before = text.slice(0, position).split("\n");
    const line = before.length;
    const column = (before.at(-1)?.length ?? 0) + 1;
    return `${message.replace(/ in JSON at position \d+.*$/, "")} (line ${line}, column ${column})`;
  }
}

/**
 * What the import sends for the text in the dialog: a JSON manifest as its document, anything
 * else (a Compose file's YAML) as its text, for the server's formats to read (spec 026 / H05). A
 * text that starts like JSON and is not is refused here, at its line and column.
 */
export function manifestOf(text: string): { manifest: unknown } | { problem: string } {
  const trimmed = text.trimStart();
  if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
    const bad = jsonProblem(text);
    return bad ? { problem: `Not JSON: ${bad}` } : { manifest: JSON.parse(text) };
  }
  return { manifest: text };
}
