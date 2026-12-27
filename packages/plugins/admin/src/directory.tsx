import { api } from "@ever-one/plugin-sdk";
import { Badge, EmptyState, Loaded, Sheet, Table, Td, THead, Th, Tr } from "@ever-one/ui";
import { createResource, createSignal, For, Show } from "solid-js";
import { WorkspaceBilling } from "./billing";
import type { AccountRow, WorkspaceDetail, WorkspaceRow } from "./model";
import { day, guarded, SearchForm, type TabProps } from "./shared";

const AUDITED = "Searches are recorded in the audit log under your name.";

// ── accounts ────────────────────────────────────────────────────────────────

export function AccountsTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [q, setQ] = createSignal("");
  const [rows, { refetch }] = createResource(
    () => ({ q: q() }),
    ({ q }) => guard(api.get<AccountRow[]>(`/v1/admin/accounts?q=${encodeURIComponent(q)}`)),
  );
  return (
    <>
      <SearchForm
        label="Search accounts"
        placeholder="Name, email or account id"
        onSearch={(next) => {
          if (next === q()) refetch();
          else setQ(next);
        }}
      />
      <p class="mb-4 text-xs text-muted-foreground">{AUDITED} The newest 50 matches are listed.</p>
      <Loaded resource={rows} subject="accounts" onRetry={refetch}>
        {(list) => (
          <Show when={list().length > 0} fallback={<EmptyState title="No matching accounts" />}>
            <Table>
              <THead>
                <tr>
                  <Th>Account</Th>
                  <Th>Email</Th>
                  <Th align="right">Teams</Th>
                  <Th align="right">Created</Th>
                </tr>
              </THead>
              <tbody>
                <For each={list()}>
                  {(a) => (
                    <Tr>
                      <Td>
                        <span class="font-medium">{a.name || "—"}</span>
                        <Show when={a.deleted_at}>
                          <Badge tone="danger" class="ml-2">
                            Deleted
                          </Badge>
                        </Show>
                        <span class="block font-mono text-[11px] text-muted-foreground">
                          {a.id}
                        </span>
                      </Td>
                      <Td class="text-muted-foreground">{a.email ?? "—"}</Td>
                      <Td align="right">{a.workspaces}</Td>
                      <Td align="right" class="text-muted-foreground">
                        {day(a.created_at)}
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
    </>
  );
}

// ── workspaces ──────────────────────────────────────────────────────────────

function WorkspaceSheet(props: TabProps & { id: string; onClose: () => void }) {
  const guard = guarded(props.stepUp);
  const [detail, { refetch }] = createResource(
    () => props.id,
    (id) => guard(api.get<WorkspaceDetail>(`/v1/admin/workspaces/${encodeURIComponent(id)}`)),
  );
  return (
    <Sheet
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={detail()?.name ?? "Workspace"}
      description={props.id}
    >
      <Loaded
        resource={detail}
        subject="this workspace"
        onRetry={refetch}
        notFound={{ title: "No such workspace", description: "It may have been removed." }}
      >
        {(w) => (
          <div class="space-y-6">
            <dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
              <dt class="text-muted-foreground">Slug</dt>
              <dd class="font-mono text-xs">{w().slug}</dd>
              <dt class="text-muted-foreground">Kind</dt>
              <dd>{w().personal ? "Personal" : "Team"}</dd>
              <dt class="text-muted-foreground">Single sign-on</dt>
              <dd>{w().sso_provider ?? "—"}</dd>
              <dt class="text-muted-foreground">Created</dt>
              <dd>{day(w().created_at)}</dd>
              <Show when={w().deleted_at}>
                <dt class="text-muted-foreground">Deleted</dt>
                <dd>{day(w().deleted_at)}</dd>
              </Show>
            </dl>
            <div>
              <h3 class="mb-2 text-sm font-semibold">Members ({w().members.length})</h3>
              <Table>
                <THead>
                  <tr>
                    <Th>Member</Th>
                    <Th>Role</Th>
                    <Th align="right">Since</Th>
                  </tr>
                </THead>
                <tbody>
                  <For each={w().members}>
                    {(m) => (
                      <Tr>
                        <Td>
                          <span class="font-medium">{m.name || m.email || m.account_id}</span>
                          <span class="block text-[11px] text-muted-foreground">
                            {m.email ?? ""} <span class="font-mono">{m.account_id}</span>
                          </span>
                        </Td>
                        <Td>{m.role}</Td>
                        <Td align="right" class="text-muted-foreground">
                          {day(m.since)}
                        </Td>
                      </Tr>
                    )}
                  </For>
                </tbody>
              </Table>
            </div>
            <WorkspaceBilling id={props.id} stepUp={props.stepUp} scopes={props.scopes} />
          </div>
        )}
      </Loaded>
    </Sheet>
  );
}

export function WorkspacesTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [q, setQ] = createSignal("");
  const [open, setOpen] = createSignal<string | null>(null);
  const [rows, { refetch }] = createResource(
    () => ({ q: q() }),
    ({ q }) => guard(api.get<WorkspaceRow[]>(`/v1/admin/workspaces?q=${encodeURIComponent(q)}`)),
  );
  return (
    <>
      <SearchForm
        label="Search workspaces"
        placeholder="Name, slug or workspace id"
        onSearch={(next) => {
          if (next === q()) refetch();
          else setQ(next);
        }}
      />
      <p class="mb-4 text-xs text-muted-foreground">{AUDITED} Open one for its members.</p>
      <Loaded resource={rows} subject="workspaces" onRetry={refetch}>
        {(list) => (
          <Show when={list().length > 0} fallback={<EmptyState title="No matching workspaces" />}>
            <Table>
              <THead>
                <tr>
                  <Th>Workspace</Th>
                  <Th>Owner</Th>
                  <Th align="right">Members</Th>
                  <Th align="right">Created</Th>
                </tr>
              </THead>
              <tbody>
                <For each={list()}>
                  {(w) => (
                    <Tr onClick={() => setOpen(w.id)}>
                      <Td>
                        <button
                          type="button"
                          data-row-opener
                          class="font-medium hover:text-primary hover:underline"
                          onClick={(e) => {
                            e.stopPropagation();
                            setOpen(w.id);
                          }}
                        >
                          {w.name}
                        </button>
                        <Show when={w.personal}>
                          <Badge class="ml-2">Personal</Badge>
                        </Show>
                        <Show when={w.deleted_at}>
                          <Badge tone="danger" class="ml-2">
                            Deleted
                          </Badge>
                        </Show>
                        <span class="block font-mono text-[11px] text-muted-foreground">
                          {w.slug} · {w.id}
                        </span>
                      </Td>
                      <Td class="text-muted-foreground">{w.owner_email ?? "—"}</Td>
                      <Td align="right">{w.members}</Td>
                      <Td align="right" class="text-muted-foreground">
                        {day(w.created_at)}
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
      <Show when={open()} keyed>
        {(id) => (
          <WorkspaceSheet
            id={id}
            stepUp={props.stepUp}
            scopes={props.scopes}
            onClose={() => setOpen(null)}
          />
        )}
      </Show>
    </>
  );
}
