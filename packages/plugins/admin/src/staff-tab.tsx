import { api, me } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  Dialog,
  EmptyState,
  Field,
  Input,
  Loaded,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import Plus from "lucide-solid/icons/plus";
import { createResource, createSignal, For, Show } from "solid-js";
import { SCOPE_LABELS, SCOPES, type Scope, type StaffRow } from "./model";
import { act, type Confirmation, ConfirmDialog, day, guarded, type TabProps } from "./shared";

const staffPath = (account: string) => `/v1/admin/staff/${encodeURIComponent(account)}`;

/** Adds staff (by account id) or changes one's scopes, optionally resetting their TOTP. */
function StaffDialog(props: {
  row?: StaffRow;
  guard: ReturnType<typeof guarded>;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [account, setAccount] = createSignal(props.row?.account_id ?? "");
  const [scopes, setScopes] = createSignal<string[]>(props.row?.scopes ?? ["admin:read"]);
  const [reset, setReset] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const toggle = (scope: Scope, on: boolean) =>
    setScopes((list) => (on ? [...new Set([...list, scope])] : list.filter((s) => s !== scope)));
  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    const id = account().trim();
    if (!id) return setError("Enter the account id (from the Accounts tab).");
    if (scopes().length === 0) return setError("Pick at least one scope.");
    setError(null);
    setBusy(true);
    const ok = await act(
      () =>
        props.guard(
          api.put(staffPath(id), {
            scopes: SCOPES.filter((s) => scopes().includes(s)),
            reset_totp: reset(),
          }),
        ),
      {
        done: props.row ? "Staff member updated" : "Staff member added",
        failed: props.row ? "Could not update" : "Could not add",
      },
    );
    setBusy(false);
    if (ok) {
      props.onSaved();
      props.onClose();
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.row ? "Edit staff member" : "Add staff"}
      description={
        props.row
          ? (props.row.email ?? props.row.account_id)
          : "Staff use these tools behind their own TOTP. Every change is audited."
      }
    >
      <form novalidate class="space-y-4" onSubmit={(e) => void save(e)}>
        <Show when={!props.row}>
          <Field label="Account id" for="staff-account" error={error()}>
            <Input
              id="staff-account"
              class="font-mono"
              placeholder="acc_…"
              value={account()}
              onInput={(e) => setAccount(e.currentTarget.value)}
            />
          </Field>
        </Show>
        <fieldset class="space-y-2">
          <legend class="mb-2 text-xs font-medium">Scopes</legend>
          <For each={SCOPES}>
            {(scope) => (
              <label class="flex cursor-pointer items-start gap-2 text-sm">
                <input
                  type="checkbox"
                  class="mt-0.5 h-4 w-4 accent-primary"
                  checked={scopes().includes(scope)}
                  onChange={(e) => toggle(scope, e.currentTarget.checked)}
                />
                <span>
                  <code class="text-xs">{scope}</code>
                  <span class="block text-xs text-muted-foreground">{SCOPE_LABELS[scope]}</span>
                </span>
              </label>
            )}
          </For>
        </fieldset>
        <Show when={props.row?.totp}>
          <label class="flex cursor-pointer items-start gap-2 text-sm">
            <input
              type="checkbox"
              class="mt-0.5 h-4 w-4 accent-primary"
              checked={reset()}
              onChange={(e) => setReset(e.currentTarget.checked)}
            />
            <span>
              Reset their authenticator
              <span class="block text-xs text-muted-foreground">
                For a lost device: they set up a new one on their next visit, and their staff
                session ends now.
              </span>
            </span>
          </label>
        </Show>
        <Show when={props.row && error()}>
          <p class="text-sm text-destructive" role="alert">
            {error()}
          </p>
        </Show>
        <div class="flex justify-end gap-3 pt-2">
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            {props.row ? "Save" : "Add staff"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

export function StaffTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [rows, { refetch }] = createResource(() => guard(api.get<StaffRow[]>("/v1/admin/staff")));
  const [adding, setAdding] = createSignal(false);
  const [editing, setEditing] = createSignal<StaffRow | null>(null);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);
  const self = () => me()?.account.id;

  const remove = (row: StaffRow) =>
    setConfirmation({
      title: "Remove this staff member?",
      description: `${row.email ?? row.account_id} loses the staff tools at once, and their staff session ends.`,
      action: "Remove",
      run: async () => {
        const ok = await act(() => guard(api.delete(staffPath(row.account_id))), {
          done: "Staff member removed",
          failed: "Could not remove",
        });
        if (ok) refetch();
        return ok;
      },
    });

  return (
    <>
      <div class="mb-4 flex justify-end">
        <Button onClick={() => setAdding(true)}>
          <Plus class="h-4 w-4" /> Add staff
        </Button>
      </div>
      <Loaded resource={rows} subject="staff" onRetry={refetch}>
        {(list) => (
          <Show when={list().length > 0} fallback={<EmptyState title="No staff yet" />}>
            <Table>
              <THead>
                <tr>
                  <Th>Staff member</Th>
                  <Th>Scopes</Th>
                  <Th>Authenticator</Th>
                  <Th align="right">Since</Th>
                  <Th align="right">
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={list()}>
                  {(row) => (
                    <Tr>
                      <Td>
                        <span class="font-medium">{row.email ?? "—"}</span>
                        <Show when={row.account_id === self()}>
                          <Badge class="ml-2">You</Badge>
                        </Show>
                        <span class="block font-mono text-[11px] text-muted-foreground">
                          {row.account_id}
                        </span>
                      </Td>
                      <Td>
                        <div class="flex flex-wrap gap-1">
                          <For each={row.scopes}>{(s) => <Badge tone="primary">{s}</Badge>}</For>
                        </div>
                      </Td>
                      <Td>
                        <Badge tone={row.totp ? "success" : "warning"}>
                          {row.totp ? "Enabled" : "Not set up"}
                        </Badge>
                      </Td>
                      <Td align="right" class="text-muted-foreground">
                        {day(row.since)}
                      </Td>
                      <Td align="right">
                        <div class="flex justify-end gap-1">
                          <Button size="sm" variant="ghost" onClick={() => setEditing(row)}>
                            Edit
                          </Button>
                          <Show when={row.account_id !== self()}>
                            <Button size="sm" variant="ghost" onClick={() => remove(row)}>
                              Remove
                            </Button>
                          </Show>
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
        <StaffDialog guard={guard} onClose={() => setAdding(false)} onSaved={refetch} />
      </Show>
      <Show when={editing()} keyed>
        {(row) => (
          <StaffDialog row={row} guard={guard} onClose={() => setEditing(null)} onSaved={refetch} />
        )}
      </Show>
      <Show when={confirmation()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirmation(null)} />}
      </Show>
    </>
  );
}
