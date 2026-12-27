import { api, problemMessage } from "@ever-one/plugin-sdk";
import {
  Button,
  Field,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  StatusChip,
  Switch,
  toast,
} from "@ever-one/ui";
import BellRing from "lucide-solid/icons/bell-ring";
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { subscribeThisBrowser } from "../push";
import { type CatalogueEntry, listOf } from "../team/model";

// ── /notifications/settings: a person's own (spec 038 / H17) ───────────────

interface Preferences {
  per_event: Record<string, string>;
  muted_projects: string[];
  quiet_hours: Quiet | null;
  digest: { cadence: string; at?: string; timezone?: string };
  timezone: string;
}

interface Quiet {
  start: string;
  end: string;
  days?: string[];
  critical_bypass?: boolean;
}

interface Device {
  id: string;
  label: string;
  min_severity: string;
  state: string;
  created_at: string;
}

interface Devices {
  public_key: string;
  devices: Device[];
}

interface DigestPreview {
  items: number;
  first_due_at: string | null;
  subject: string;
  text: string;
}

const SETTINGS = [
  { value: "", label: "As the team's rules send" },
  { value: "mute", label: "Nothing" },
  { value: "in_app", label: "In the inbox only" },
  { value: "in_app+email", label: "Inbox and email" },
  { value: "+push", label: "As sent, and on my devices" },
];

const DAYS = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/** What a person receives, per category: the category's setting, or the team's rules. */
function Categories(props: {
  catalogue: CatalogueEntry[];
  settings: Record<string, string>;
  onChange: (key: string, value: string) => void;
}) {
  const categories = createMemo(() => [...new Set(props.catalogue.map((e) => e.category))]);
  return (
    <div class="divide-y divide-border rounded-lg border border-border">
      <For each={categories()}>
        {(category) => {
          const id = `pref-${category}`;
          return (
            <div class="flex flex-wrap items-center justify-between gap-3 px-3 py-2">
              <label for={id} class="text-sm font-medium capitalize">
                {category}
              </label>
              <NativeSelect
                id={id}
                class="w-56"
                value={props.settings[category] ?? ""}
                onChange={(e) => props.onChange(category, e.currentTarget.value)}
              >
                <For each={SETTINGS}>{(s) => <option value={s.value}>{s.label}</option>}</For>
              </NativeSelect>
            </div>
          );
        }}
      </For>
    </div>
  );
}

function DevicesSection() {
  const [devices, { refetch }] = createResource(() =>
    api.get<Devices>("/v1/notifications/webpush"),
  );
  const [label, setLabel] = createSignal("");
  const [floor, setFloor] = createSignal("critical");
  const [busy, setBusy] = createSignal(false);

  const add = async (publicKey: string) => {
    setBusy(true);
    try {
      await subscribeThisBrowser(publicKey, label().trim(), floor());
      toast("This browser receives your notifications", { tone: "success" });
      setLabel("");
      refetch();
    } catch (error) {
      toast("Could not add this browser", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  const remove = async (device: Device) => {
    try {
      await api.delete(`/v1/notifications/webpush/${encodeURIComponent(device.id)}`);
      toast(`${device.label} removed`, { tone: "success" });
      refetch();
    } catch (error) {
      toast("Could not remove it", { description: problemMessage(error), tone: "danger" });
    }
  };

  return (
    <Section
      title="Your devices"
      description="Browsers that show your notifications even when Ever One is closed. Each shows what reaches its least severity, unless your settings above keep it off."
    >
      <Loaded resource={devices} subject="your devices">
        {(d) => (
          <div class="space-y-4">
            <Show
              when={d().devices.length > 0}
              fallback={<p class="text-sm text-muted-foreground">No devices yet.</p>}
            >
              <ul class="divide-y divide-border rounded-lg border border-border">
                <For each={d().devices}>
                  {(device) => (
                    <li class="flex items-center justify-between gap-3 px-3 py-2 text-sm">
                      <span>
                        {device.label}
                        <span class="ml-2 text-xs text-muted-foreground">
                          {device.min_severity} and up
                        </span>
                      </span>
                      <span class="flex items-center gap-2">
                        <StatusChip
                          tone={device.state === "active" ? "success" : "warning"}
                          label={device.state}
                        />
                        <Button variant="ghost" size="sm" onClick={() => void remove(device)}>
                          Remove
                        </Button>
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
            <div class="flex flex-wrap items-end gap-3">
              <Field label="Name this browser" for="device-label">
                <Input
                  id="device-label"
                  value={label()}
                  placeholder="Work laptop"
                  onInput={(e) => setLabel(e.currentTarget.value)}
                />
              </Field>
              <Field label="Least severity" for="device-floor">
                <NativeSelect
                  id="device-floor"
                  value={floor()}
                  onChange={(e) => setFloor(e.currentTarget.value)}
                >
                  <option value="critical">Critical</option>
                  <option value="warning">Warning</option>
                  <option value="info">Everything</option>
                </NativeSelect>
              </Field>
              <Button loading={busy()} onClick={() => void add(d().public_key)}>
                Add this browser
              </Button>
            </div>
          </div>
        )}
      </Loaded>
    </Section>
  );
}

function DigestPreviewSection() {
  const [shown, setShown] = createSignal<DigestPreview | null>(null);
  const show = async () => {
    try {
      setShown(await api.get<DigestPreview>("/v1/notifications/digest/preview"));
    } catch (error) {
      toast("Could not show it", { description: problemMessage(error), tone: "danger" });
    }
  };
  return (
    <Section
      title="Your next digest"
      description="What waits for your digest or the end of your quiet hours."
    >
      <Show
        when={shown()}
        fallback={
          <Button variant="secondary" onClick={() => void show()}>
            Show it
          </Button>
        }
      >
        {(p) => (
          <div class="space-y-2 text-sm">
            <p>
              <span class="font-medium">{p().subject}</span>
              <Show when={p().first_due_at}>
                <span class="text-muted-foreground"> · first due {p().first_due_at}</span>
              </Show>
            </p>
            <pre class="max-h-64 overflow-auto whitespace-pre-wrap rounded-lg bg-surface-secondary p-3 text-xs">
              {p().text}
            </pre>
          </div>
        )}
      </Show>
    </Section>
  );
}

export default function NotificationSettings() {
  const [prefs, { mutate }] = createResource(() =>
    api.get<Preferences>("/v1/notifications/preferences"),
  );
  const [catalogue] = createResource(() =>
    api.get<CatalogueEntry[]>("/v1/notifications/catalogue"),
  );
  const [saving, setSaving] = createSignal(false);
  const [muted, setMuted] = createSignal<string | null>(null);

  const update = (change: Partial<Preferences>) => {
    const current = prefs();
    if (current) mutate({ ...current, ...change });
  };

  const save = async () => {
    const p = prefs();
    if (!p) return;
    setSaving(true);
    try {
      const per_event = Object.fromEntries(Object.entries(p.per_event).filter(([, v]) => v));
      const saved = await api.patch<Preferences>("/v1/notifications/preferences", {
        per_event,
        muted_projects: muted() === null ? p.muted_projects : listOf(muted() ?? ""),
        quiet_hours: p.quiet_hours,
        digest: p.digest,
        timezone: p.timezone,
      });
      mutate(saved);
      setMuted(null);
      toast("Saved", { tone: "success" });
    } catch (error) {
      toast("Could not save", { description: problemMessage(error), tone: "danger" });
    } finally {
      setSaving(false);
    }
  };

  return (
    <div class="space-y-6">
      <PageHeader
        title="Your notifications"
        description="What reaches you, when, and on which devices. Your team's rules decide what is sent; these narrow what you receive."
        icon={<BellRing class="h-5 w-5" />}
        local="ever-one notifications prefs show"
        docs="platform/notifications"
      />
      <Loaded resource={prefs} subject="your notification settings">
        {(p) => (
          <div class="space-y-6">
            <Section title="What you receive" description="Per kind of notice.">
              <Categories
                catalogue={catalogue.error ? [] : (catalogue() ?? [])}
                settings={p().per_event}
                onChange={(key, value) => update({ per_event: { ...p().per_event, [key]: value } })}
              />
              <div class="mt-4">
                <Field
                  label="Muted projects"
                  for="muted-projects"
                  hint="Project ids, comma-separated: nothing about them reaches you"
                >
                  <Input
                    id="muted-projects"
                    value={muted() ?? p().muted_projects.join(", ")}
                    onInput={(e) => setMuted(e.currentTarget.value)}
                  />
                </Field>
              </div>
            </Section>

            <Section
              title="Quiet hours"
              description="Notices wait for their end, then come as one catch-up digest."
            >
              <div class="space-y-3">
                <Switch
                  checked={p().quiet_hours !== null}
                  label="Quiet hours"
                  onChange={(on) =>
                    update({
                      quiet_hours: on
                        ? { start: "22:00", end: "07:00", critical_bypass: true }
                        : null,
                    })
                  }
                />
                <Show when={p().quiet_hours}>
                  {(q) => (
                    <div class="space-y-3">
                      <div class="flex flex-wrap gap-3">
                        <Field label="From" for="quiet-start">
                          <Input
                            id="quiet-start"
                            type="time"
                            value={q().start}
                            onInput={(e) =>
                              update({ quiet_hours: { ...q(), start: e.currentTarget.value } })
                            }
                          />
                        </Field>
                        <Field label="Until" for="quiet-end">
                          <Input
                            id="quiet-end"
                            type="time"
                            value={q().end}
                            onInput={(e) =>
                              update({ quiet_hours: { ...q(), end: e.currentTarget.value } })
                            }
                          />
                        </Field>
                      </div>
                      <fieldset class="flex flex-wrap gap-3 text-sm">
                        <legend class="mb-1 text-sm font-medium">On</legend>
                        <For each={DAYS}>
                          {(day) => (
                            <label class="flex items-center gap-1 capitalize">
                              <input
                                type="checkbox"
                                checked={(q().days ?? DAYS).includes(day)}
                                onChange={(e) => {
                                  const days = q().days ?? DAYS;
                                  const next = e.currentTarget.checked
                                    ? [...days, day]
                                    : days.filter((d) => d !== day);
                                  update({ quiet_hours: { ...q(), days: next } });
                                }}
                              />
                              {day}
                            </label>
                          )}
                        </For>
                      </fieldset>
                      <label class="flex items-center gap-2 text-sm">
                        <input
                          type="checkbox"
                          checked={q().critical_bypass ?? true}
                          onChange={(e) =>
                            update({
                              quiet_hours: { ...q(), critical_bypass: e.currentTarget.checked },
                            })
                          }
                        />
                        Critical notices still come at once
                      </label>
                    </div>
                  )}
                </Show>
              </div>
            </Section>

            <Section title="Digest and time zone">
              <div class="flex flex-wrap gap-3">
                <Field label="Digest" for="digest-cadence">
                  <NativeSelect
                    id="digest-cadence"
                    value={p().digest.cadence}
                    onChange={(e) =>
                      update({ digest: { ...p().digest, cadence: e.currentTarget.value } })
                    }
                  >
                    <option value="daily">Daily</option>
                    <option value="hourly">Hourly</option>
                  </NativeSelect>
                </Field>
                <Show when={p().digest.cadence === "daily"}>
                  <Field label="At" for="digest-at">
                    <Input
                      id="digest-at"
                      type="time"
                      value={p().digest.at ?? "08:00"}
                      onInput={(e) =>
                        update({ digest: { ...p().digest, at: e.currentTarget.value } })
                      }
                    />
                  </Field>
                </Show>
                <Field label="Time zone" for="timezone" hint="An IANA zone: Europe/Berlin">
                  <Input
                    id="timezone"
                    value={p().timezone}
                    onInput={(e) => update({ timezone: e.currentTarget.value })}
                  />
                </Field>
              </div>
            </Section>

            <div class="flex justify-end">
              <Button loading={saving()} onClick={() => void save()}>
                Save
              </Button>
            </div>
          </div>
        )}
      </Loaded>
      <DevicesSection />
      <DigestPreviewSection />
    </div>
  );
}
