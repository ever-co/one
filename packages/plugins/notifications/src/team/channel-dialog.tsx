import { api, problemMessage } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, Input, NativeSelect, Textarea, toast } from "@ever-one/ui";
import { createMemo, createSignal, For, Show } from "solid-js";
import {
  type Channel,
  channelPath,
  type Kind,
  kindName,
  listOf,
  type Recipients,
  type SchemaField,
} from "./model";

/** The fields a people channel's recipients are chosen with. */
const ROLES = [
  { value: "owner", label: "Owners" },
  { value: "admin", label: "Admins" },
  { value: "member", label: "Members" },
];

const isSecret = (kind: Kind | undefined, field: string) =>
  kind?.secret_fields.includes(field) ?? false;

const typeOf = (f: SchemaField) => (Array.isArray(f.type) ? f.type[0] : f.type) ?? "string";

/**
 * Adds a team channel, or changes one. A kind's settings come from its schema; its secrets are
 * typed into password fields and never shown back (left empty, a secret stays as it was).
 */
export function ChannelDialog(props: {
  kinds: Kind[];
  channel: Channel | null;
  onDone: () => void;
  onClose: () => void;
}) {
  const editing = () => props.channel !== null;
  const [kind, setKind] = createSignal(props.channel?.kind ?? props.kinds[0]?.kind ?? "email");
  const [name, setName] = createSignal(props.channel?.name ?? "");
  const config = props.channel?.config ?? {};
  const [values, setValues] = createSignal<Record<string, string | boolean>>(
    Object.fromEntries(
      Object.entries(config)
        .filter(([, v]) => typeof v === "string" || typeof v === "boolean" || typeof v === "number")
        .map(([k, v]) => [k, typeof v === "number" ? String(v) : (v as string | boolean)]),
    ),
  );
  const [secrets, setSecrets] = createSignal<Record<string, string>>({});
  const initial = (config.recipients ?? {}) as Recipients;
  const [roles, setRoles] = createSignal<string[]>(initial.roles ?? []);
  const [everyone, setEveryone] = createSignal(initial.members_with_access ?? false);
  const [actor, setActor] = createSignal(initial.actor ?? false);
  const [permission, setPermission] = createSignal(initial.permission ?? "");
  const [addresses, setAddresses] = createSignal(
    (props.channel?.addresses ?? []).map((a) => a.address).join("\n"),
  );
  const via = (config.via ?? null) as { transport?: string; from?: string } | null;
  const [ownServer, setOwnServer] = createSignal(via !== null);
  const [transport, setTransport] = createSignal(via?.transport ?? "smtp");
  const [from, setFrom] = createSignal(via?.from ?? "");
  const [serverSecret, setServerSecret] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  const spec = createMemo(() => props.kinds.find((k) => k.kind === kind()));
  const people = () => kind() === "email" || kind() === "in_app";
  const fields = createMemo(() =>
    Object.entries(spec()?.config_schema.properties ?? {}).filter(
      ([field]) => !people() || !["recipients", "via"].includes(field),
    ),
  );
  const required = (field: string) => spec()?.config_schema.required?.includes(field) ?? false;

  const toggleRole = (role: string) =>
    setRoles((r) => (r.includes(role) ? r.filter((x) => x !== role) : [...r, role]));

  const body = () => {
    const settings: Record<string, unknown> = {};
    const given: Record<string, string> = {};
    if (people()) {
      const recipients: Recipients = {};
      if (roles().length) recipients.roles = roles();
      if (everyone()) recipients.members_with_access = true;
      if (actor()) recipients.actor = true;
      if (permission().trim()) recipients.permission = permission().trim();
      settings.recipients = recipients;
      if (kind() === "email" && ownServer()) {
        settings.via = { transport: transport(), from: from().trim() };
        if (serverSecret()) given[transport() === "smtp" ? "url" : "api_key"] = serverSecret();
      }
    } else {
      for (const [field, schema] of fields()) {
        if (isSecret(spec(), field)) {
          const value = secrets()[field];
          if (value) given[field] = value;
          continue;
        }
        const value = values()[field];
        if (value === undefined || value === "") continue;
        settings[field] =
          typeOf(schema) === "integer" || typeOf(schema) === "number" ? Number(value) : value;
      }
    }
    const out: Record<string, unknown> = { name: name().trim(), config: settings };
    if (Object.keys(given).length) out.secrets = given;
    if (kind() === "email") out.addresses = listOf(addresses());
    if (!editing()) out.kind = kind();
    return out;
  };

  const save = async () => {
    setError(null);
    if (!name().trim()) {
      setError("Give the channel a name.");
      return;
    }
    setBusy(true);
    try {
      if (props.channel) await api.patch(channelPath(props.channel.id), body());
      else await api.post("/v1/notifications/channels", body());
      toast(editing() ? "Channel saved" : "Channel added", {
        description:
          kind() === "email" && listOf(addresses()).length
            ? "New fixed addresses are sent a link to confirm; they hear nothing until they do."
            : undefined,
        tone: "success",
      });
      props.onDone();
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={editing() ? `Edit ${props.channel?.name}` : "Add a channel"}
      description="Where the team's notices go. Rules decide which notices each channel hears."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button loading={busy()} onClick={() => void save()}>
            {editing() ? "Save" : "Add channel"}
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <Show when={error()}>{(e) => <Alert tone="danger" title={e()} />}</Show>
        <Show when={!editing()}>
          <Field label="Kind" for="channel-kind">
            <NativeSelect
              id="channel-kind"
              value={kind()}
              onChange={(e) => setKind(e.currentTarget.value)}
            >
              <For each={props.kinds}>
                {(k) => <option value={k.kind}>{kindName(k.kind)}</option>}
              </For>
            </NativeSelect>
          </Field>
        </Show>
        <Field label="Name" for="channel-name">
          <Input
            id="channel-name"
            value={name()}
            placeholder="#shop-ops"
            onInput={(e) => setName(e.currentTarget.value)}
          />
        </Field>

        <Show when={people()}>
          <fieldset class="space-y-2">
            <legend class="text-sm font-medium">Who hears it</legend>
            <For each={ROLES}>
              {(role) => (
                <label class="flex items-center gap-2 text-sm">
                  <input
                    type="checkbox"
                    checked={roles().includes(role.value)}
                    onChange={() => toggleRole(role.value)}
                  />
                  {role.label}
                </label>
              )}
            </For>
            <label class="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={everyone()}
                onChange={(e) => setEveryone(e.currentTarget.checked)}
              />
              Every member who may see what it is about
            </label>
            <label class="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={actor()}
                onChange={(e) => setActor(e.currentTarget.checked)}
              />
              Whoever did it
            </label>
            <Field
              label="Or holders of a permission"
              for="channel-permission"
              hint="billing:manage, for example"
            >
              <Input
                id="channel-permission"
                value={permission()}
                onInput={(e) => setPermission(e.currentTarget.value)}
              />
            </Field>
          </fieldset>
        </Show>

        <Show when={kind() === "email"}>
          <Field
            label="Fixed addresses"
            for="channel-addresses"
            hint="One per line. Each is sent a link to confirm and hears nothing until it does."
          >
            <Textarea
              id="channel-addresses"
              value={addresses()}
              placeholder="oncall@example.com"
              onInput={(e) => setAddresses(e.currentTarget.value)}
            />
          </Field>
          <label class="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={ownServer()}
              onChange={(e) => setOwnServer(e.currentTarget.checked)}
            />
            Send through the team's own mail server or Resend account
          </label>
          <Show when={ownServer()}>
            <div class="space-y-3 rounded-lg border border-border p-3">
              <Field label="Through" for="channel-transport">
                <NativeSelect
                  id="channel-transport"
                  value={transport()}
                  onChange={(e) => setTransport(e.currentTarget.value)}
                >
                  <option value="smtp">An SMTP server</option>
                  <option value="resend">A Resend account</option>
                </NativeSelect>
              </Field>
              <Field label="From" for="channel-from" hint="A sender the server accepts">
                <Input
                  id="channel-from"
                  value={from()}
                  placeholder="Shop Ops <ops@example.com>"
                  onInput={(e) => setFrom(e.currentTarget.value)}
                />
              </Field>
              <Field
                label={transport() === "smtp" ? "Server URL" : "API key"}
                for="channel-server-secret"
                hint={
                  transport() === "smtp"
                    ? "smtps://user:password@smtp.example.com, kept sealed"
                    : "Kept sealed"
                }
              >
                <Input
                  id="channel-server-secret"
                  type="password"
                  autocomplete="off"
                  value={serverSecret()}
                  placeholder={editing() && via ? "Unchanged" : ""}
                  onInput={(e) => setServerSecret(e.currentTarget.value)}
                />
              </Field>
            </div>
          </Show>
        </Show>

        <For each={fields()}>
          {([field, schema]) => {
            const id = `channel-${field}`;
            const label = `${schema.title ?? field}${required(field) ? "" : " (optional)"}`;
            return (
              <Show
                when={!isSecret(spec(), field)}
                fallback={
                  <Field label={label} for={id} hint={schema.description ?? "Kept sealed"}>
                    <Input
                      id={id}
                      type="password"
                      autocomplete="off"
                      value={secrets()[field] ?? ""}
                      placeholder={editing() ? "Unchanged" : ""}
                      onInput={(e) => {
                        const value = e.currentTarget.value;
                        setSecrets((s) => ({ ...s, [field]: value }));
                      }}
                    />
                  </Field>
                }
              >
                <Show
                  when={typeOf(schema) !== "boolean"}
                  fallback={
                    <label class="flex items-center gap-2 text-sm">
                      <input
                        type="checkbox"
                        checked={values()[field] === true}
                        onChange={(e) => {
                          const checked = e.currentTarget.checked;
                          setValues((v) => ({ ...v, [field]: checked }));
                        }}
                      />
                      {label}
                    </label>
                  }
                >
                  <Field label={label} for={id} hint={schema.description}>
                    <Show
                      when={schema.enum}
                      fallback={
                        <Input
                          id={id}
                          value={String(values()[field] ?? "")}
                          onInput={(e) => {
                            const value = e.currentTarget.value;
                            setValues((v) => ({ ...v, [field]: value }));
                          }}
                        />
                      }
                    >
                      {(choices) => (
                        <NativeSelect
                          id={id}
                          value={String(values()[field] ?? "")}
                          onChange={(e) => {
                            const value = e.currentTarget.value;
                            setValues((v) => ({ ...v, [field]: value }));
                          }}
                        >
                          <option value="">Default</option>
                          <For each={choices()}>{(c) => <option value={c}>{c}</option>}</For>
                        </NativeSelect>
                      )}
                    </Show>
                  </Field>
                </Show>
              </Show>
            );
          }}
        </For>
      </div>
    </Dialog>
  );
}
