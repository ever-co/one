import { api } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  Dialog,
  EmptyState,
  Field,
  Input,
  Loaded,
  Switch,
  Table,
  Td,
  Textarea,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import Plus from "lucide-solid/icons/plus";
import { createResource, createSignal, For, Show } from "solid-js";
import {
  type Flag,
  type FlagErrors,
  type FlagForm,
  flagBody,
  flagErrors,
  flagForm,
  flagState,
  MAX_FLAG_IDS,
  parseIds,
} from "./model";
import { act, type Confirmation, ConfirmDialog, guarded, type TabProps } from "./shared";

const flagPath = (key: string) => `/v1/flags/admin/${encodeURIComponent(key)}`;
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

function FlagDialog(props: {
  flag?: Flag;
  guard: ReturnType<typeof guarded>;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [form, setForm] = createSignal<FlagForm>(flagForm(props.flag));
  const [errors, setErrors] = createSignal<FlagErrors>({});
  const [busy, setBusy] = createSignal(false);
  const set = <K extends keyof FlagForm>(key: K, value: FlagForm[K]) =>
    setForm((f) => ({ ...f, [key]: value }));
  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    const found = flagErrors(form(), !props.flag);
    setErrors(found);
    if (Object.keys(found).length > 0) return;
    setBusy(true);
    const key = props.flag?.key ?? form().key.trim();
    const ok = await act(() => props.guard(api.put(flagPath(key), flagBody(form()))), {
      done: props.flag ? "Flag saved" : "Flag created",
      failed: "Could not save the flag",
    });
    setBusy(false);
    if (ok) {
      props.onSaved();
      props.onClose();
    }
  };
  const count = (text: string) => parseIds(text).length;
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.flag ? `Edit ${props.flag.key}` : "New flag"}
      description="A flag is on for an allow-listed account or workspace, or for a stable share of everyone (the rollout)."
      class="max-w-xl"
    >
      <form novalidate class="space-y-4" onSubmit={(e) => void save(e)}>
        <Show when={!props.flag}>
          <Field
            label="Key"
            for="flag-key"
            hint="Lowercase: show-beta-feature"
            error={errors().key}
          >
            <Input
              id="flag-key"
              class="font-mono"
              maxLength={64}
              value={form().key}
              aria-invalid={Boolean(errors().key)}
              onInput={(e) => set("key", e.currentTarget.value)}
            />
          </Field>
        </Show>
        <Field label="Description" for="flag-description">
          <Input
            id="flag-description"
            value={form().description}
            onInput={(e) => set("description", e.currentTarget.value)}
          />
        </Field>
        <Switch
          checked={form().enabled}
          onChange={(on) => set("enabled", on)}
          label="Enabled (off turns it off for everyone)"
        />
        <Field
          label="Rollout (%)"
          for="flag-rollout"
          hint="0 to 100: the share of accounts (by a stable hash) that get it."
          error={errors().rollout}
        >
          <Input
            id="flag-rollout"
            inputMode="numeric"
            class="max-w-28"
            value={form().rollout}
            aria-invalid={Boolean(errors().rollout)}
            onInput={(e) => set("rollout", e.currentTarget.value)}
          />
        </Field>
        <Field
          label={`Accounts (${count(form().accounts)})`}
          for="flag-accounts"
          hint={`Account ids, one per line or comma-separated; up to ${MAX_FLAG_IDS}.`}
          error={errors().accounts}
        >
          <Textarea
            id="flag-accounts"
            class="font-mono text-xs"
            rows={3}
            value={form().accounts}
            onInput={(e) => set("accounts", e.currentTarget.value)}
          />
        </Field>
        <Field
          label={`Workspaces (${count(form().workspaces)})`}
          for="flag-workspaces"
          hint={`Workspace ids; up to ${MAX_FLAG_IDS}.`}
          error={errors().workspaces}
        >
          <Textarea
            id="flag-workspaces"
            class="font-mono text-xs"
            rows={3}
            value={form().workspaces}
            onInput={(e) => set("workspaces", e.currentTarget.value)}
          />
        </Field>
        <div class="flex justify-end gap-3 pt-2">
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            {props.flag ? "Save" : "Create flag"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

export function FlagsTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [rows, { refetch }] = createResource(() => guard(api.get<Flag[]>("/v1/flags/admin")));
  const [adding, setAdding] = createSignal(false);
  const [editing, setEditing] = createSignal<Flag | null>(null);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);

  const remove = (flag: Flag) =>
    setConfirmation({
      title: `Delete ${flag.key}?`,
      description: "It reads as off everywhere at once. Code that checks it keeps working.",
      action: "Delete",
      run: async () => {
        const ok = await act(() => guard(api.delete(flagPath(flag.key))), {
          done: "Flag deleted",
          failed: "Could not delete the flag",
        });
        if (ok) refetch();
        return ok;
      },
    });

  return (
    <>
      <div class="mb-4 flex justify-end">
        <Button onClick={() => setAdding(true)}>
          <Plus class="h-4 w-4" /> New flag
        </Button>
      </div>
      <Loaded resource={rows} subject="feature flags" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                title="No flags yet"
                description="Create one, then check it in the app with useFlag(key)."
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Flag</Th>
                  <Th>State</Th>
                  <Th align="right">Rollout</Th>
                  <Th align="right">Allow-lists</Th>
                  <Th align="right">
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={list()}>
                  {(flag) => (
                    <Tr>
                      <Td>
                        <code class="font-medium">{flag.key}</code>
                        <Show when={flag.description}>
                          <span class="block text-muted-foreground">{flag.description}</span>
                        </Show>
                      </Td>
                      <Td>
                        <Badge tone={flag.enabled ? "success" : "neutral"}>{flagState(flag)}</Badge>
                      </Td>
                      <Td align="right">{flag.rollout}%</Td>
                      <Td align="right" class="text-muted-foreground">
                        {plural(flag.accounts.length, "account")} ·{" "}
                        {plural(flag.workspaces.length, "workspace")}
                      </Td>
                      <Td align="right">
                        <div class="flex justify-end gap-1">
                          <Button size="sm" variant="ghost" onClick={() => setEditing(flag)}>
                            Edit
                          </Button>
                          <Button size="sm" variant="ghost" onClick={() => remove(flag)}>
                            Delete
                          </Button>
                        </div>
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
      <Show when={adding()}>
        <FlagDialog guard={guard} onClose={() => setAdding(false)} onSaved={refetch} />
      </Show>
      <Show when={editing()} keyed>
        {(flag) => (
          <FlagDialog
            flag={flag}
            guard={guard}
            onClose={() => setEditing(null)}
            onSaved={refetch}
          />
        )}
      </Show>
      <Show when={confirmation()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirmation(null)} />}
      </Show>
    </>
  );
}
