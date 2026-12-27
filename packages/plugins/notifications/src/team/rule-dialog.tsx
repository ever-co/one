import { api, problemMessage } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, Input, NativeSelect, toast } from "@ever-one/ui";
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { type CatalogueEntry, type Channel, kindName, listOf, type Rule, rulePath } from "./model";

/** The catalogue's events by category, in its order. */
function byCategory(entries: CatalogueEntry[]): [string, CatalogueEntry[]][] {
  const groups = new Map<string, CatalogueEntry[]>();
  for (const e of entries) groups.set(e.category, [...(groups.get(e.category) ?? []), e]);
  return [...groups.entries()];
}

interface Reach {
  channel_id: string;
  name: string;
  kind: string;
  people: { account_id: string; name: string; email: string | null; role: string }[];
  addresses: string[];
  actor: boolean;
}

/** Whom the chosen channels reach, before each notice's subject and each person's settings. */
function Preview(props: { channels: string[] }) {
  const [reach] = createResource(
    () => (props.channels.length ? [...props.channels].sort().join(",") : null),
    (key) => api.post<Reach[]>("/v1/notifications/rules/preview", { channel_ids: key.split(",") }),
  );
  return (
    <Show when={props.channels.length > 0}>
      <section aria-label="Who hears it" class="rounded-lg bg-surface-secondary p-3 text-sm">
        <p class="font-medium">Who hears it</p>
        <Show
          when={!reach.loading && reach()}
          fallback={<p class="text-muted-foreground">Looking…</p>}
        >
          {(rows) => (
            <ul class="mt-1 space-y-1">
              <For each={rows()}>
                {(r) => (
                  <li>
                    <span class="font-medium">{r.name}</span>
                    <span class="text-muted-foreground">
                      {" — "}
                      <Show
                        when={r.kind === "email" || r.kind === "in_app"}
                        fallback={`everyone in this ${kindName(r.kind)} channel`}
                      >
                        {[
                          ...r.people.map((p) => p.name || p.email || p.account_id),
                          ...r.addresses,
                          ...(r.actor ? ["whoever did it"] : []),
                        ].join(", ") || "nobody yet"}
                      </Show>
                    </span>
                  </li>
                )}
              </For>
            </ul>
          )}
        </Show>
        <p class="mt-2 text-xs text-muted-foreground">
          Only those who may see what a notice is about hear it, and each person's own settings may
          keep it off.
        </p>
      </section>
    </Show>
  );
}

/**
 * Adds a team rule, or changes one (a default one too): which notices, where, to which channels,
 * now or in a digest.
 */
export function RuleDialog(props: {
  rule: Rule | null;
  channels: Channel[];
  catalogue: CatalogueEntry[];
  onDone: () => void;
  onClose: () => void;
}) {
  const r = props.rule;
  const [name, setName] = createSignal(r?.name ?? "");
  const [categories, setCategories] = createSignal<string[]>(r?.match.categories ?? []);
  const [events, setEvents] = createSignal<string[]>(r?.match.events ?? []);
  const [severity, setSeverity] = createSignal(r?.match.min_severity ?? "");
  const [projects, setProjects] = createSignal((r?.scope.projects ?? []).join(", "));
  const [environments, setEnvironments] = createSignal((r?.scope.environments ?? []).join(", "));
  const [channels, setChannels] = createSignal<string[]>(r?.channel_ids ?? []);
  const [delivery, setDelivery] = createSignal<Rule["delivery"]>(r?.delivery ?? "immediate");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const groups = createMemo(() => byCategory(props.catalogue));

  const toggle = (set: (f: (v: string[]) => string[]) => void, value: string) =>
    set((v) => (v.includes(value) ? v.filter((x) => x !== value) : [...v, value]));

  const save = async () => {
    setError(null);
    if (!name().trim()) {
      setError("Give the rule a name.");
      return;
    }
    if (channels().length === 0) {
      setError("Choose at least one channel.");
      return;
    }
    const match: Rule["match"] = {};
    if (categories().length) match.categories = categories();
    if (events().length) match.events = events();
    if (severity()) match.min_severity = severity();
    const scope: Rule["scope"] = { ...(r?.scope ?? {}) };
    const p = listOf(projects());
    const e = listOf(environments());
    if (p.length) scope.projects = p;
    else delete scope.projects;
    if (e.length) scope.environments = e;
    else delete scope.environments;
    const body = {
      name: name().trim(),
      match,
      scope,
      channel_ids: channels(),
      delivery: delivery(),
    };
    setBusy(true);
    try {
      if (r) await api.patch(rulePath(r.id), body);
      else await api.post("/v1/notifications/rules", body);
      toast(r ? "Rule saved" : "Rule added", { tone: "success" });
      props.onDone();
    } catch (err) {
      setError(problemMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={r ? `Edit ${r.name}` : "Add a rule"}
      description="Which notices go to which channels. Nothing chosen matches every notice."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button loading={busy()} onClick={() => void save()}>
            {r ? "Save" : "Add rule"}
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <Show when={error()}>{(e) => <Alert tone="danger" title={e()} />}</Show>
        <Field label="Name" for="rule-name">
          <Input
            id="rule-name"
            value={name()}
            placeholder="Production alerts to #shop-ops"
            onInput={(e) => setName(e.currentTarget.value)}
          />
        </Field>

        <fieldset class="space-y-2">
          <legend class="text-sm font-medium">Which notices</legend>
          <div class="max-h-60 space-y-3 overflow-y-auto rounded-lg border border-border p-3">
            <For each={groups()}>
              {([category, entries]) => (
                <div class="space-y-1.5">
                  <label class="flex items-center gap-2 text-sm font-medium">
                    <input
                      type="checkbox"
                      checked={categories().includes(category)}
                      onChange={() => toggle(setCategories, category)}
                    />
                    All of {category}
                  </label>
                  <Show when={!categories().includes(category)}>
                    <For each={entries}>
                      {(entry) => (
                        <label class="ml-6 flex items-center gap-2 text-sm">
                          <input
                            type="checkbox"
                            checked={events().includes(entry.event_type)}
                            onChange={() => toggle(setEvents, entry.event_type)}
                          />
                          <code class="text-xs">{entry.event_type}</code>
                        </label>
                      )}
                    </For>
                  </Show>
                </div>
              )}
            </For>
          </div>
          <Field label="Least severity" for="rule-severity">
            <NativeSelect
              id="rule-severity"
              value={severity()}
              onChange={(e) => setSeverity(e.currentTarget.value)}
            >
              <option value="">Any</option>
              <option value="info">Info</option>
              <option value="warning">Warning</option>
              <option value="critical">Critical</option>
            </NativeSelect>
          </Field>
        </fieldset>

        <fieldset class="space-y-2">
          <legend class="text-sm font-medium">Where</legend>
          <Field
            label="Projects (optional)"
            for="rule-projects"
            hint="Project ids, comma-separated; none means every project"
          >
            <Input
              id="rule-projects"
              value={projects()}
              onInput={(e) => setProjects(e.currentTarget.value)}
            />
          </Field>
          <Field
            label="Environments (optional)"
            for="rule-environments"
            hint="Ids, names (production) or kinds (preview), comma-separated"
          >
            <Input
              id="rule-environments"
              value={environments()}
              onInput={(e) => setEnvironments(e.currentTarget.value)}
            />
          </Field>
        </fieldset>

        <fieldset class="space-y-1.5">
          <legend class="text-sm font-medium">To</legend>
          <Show
            when={props.channels.length > 0}
            fallback={<p class="text-sm text-muted-foreground">Add a channel first.</p>}
          >
            <For each={props.channels}>
              {(c) => (
                <label class="flex items-center gap-2 text-sm">
                  <input
                    type="checkbox"
                    checked={channels().includes(c.id)}
                    onChange={() => toggle(setChannels, c.id)}
                  />
                  {c.name}
                  <span class="text-xs text-muted-foreground">{kindName(c.kind)}</span>
                </label>
              )}
            </For>
          </Show>
        </fieldset>

        <Preview channels={channels()} />

        <Field label="When" for="rule-delivery">
          <NativeSelect
            id="rule-delivery"
            value={delivery()}
            onChange={(e) => setDelivery(e.currentTarget.value as Rule["delivery"])}
          >
            <option value="immediate">At once</option>
            <option value="digest">In the digest</option>
            <option value="both">At once and in the digest</option>
          </NativeSelect>
        </Field>
      </div>
    </Dialog>
  );
}
