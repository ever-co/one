import { api, can, me } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Copyable,
  Dialog,
  EmptyState,
  Loaded,
  PageHeader,
  StatusChip,
} from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import { createResource, createSignal, For, Show } from "solid-js";
import Approve from "./approve";

interface Signer {
  name: string;
  fingerprint: string;
  valid_from: string;
  valid_until: string;
  state: "active" | "withdrawn" | "expired" | "scheduled";
}
interface Page {
  signers: Signer[];
  next: string | null;
}
const titles = {
  active: "Approved",
  withdrawn: "Withdrawn",
  expired: "Expired",
  scheduled: "Scheduled",
};
const utc = (iso: string) => new Date(iso).toISOString().slice(0, 16).replace("T", " ");

function Registry(props: { workspace: string }) {
  const [after, setAfter] = createSignal("");
  const [records, { refetch }] = createResource(after, (cursor) =>
    api.post<Page>("/v1/actions/app-document.signers.list", {
      input: cursor ? { after: cursor } : {},
    }),
  );
  const [adding, setAdding] = createSignal(false);
  const [selected, select] = createSignal<Signer>();
  const [error, setError] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [message, setMessage] = createSignal("");
  const manage = () => can("app-document:sign_trust");

  function refresh() {
    setMessage("");
    void refetch();
  }
  async function withdraw() {
    const current = selected();
    if (!current || busy() || !manage() || me()?.workspace.id !== props.workspace) return;
    setError(false);
    setBusy(true);
    try {
      await api.post("/v1/actions/app-document.signers.withdraw", {
        input: { workspace_id: props.workspace, fingerprint: current.fingerprint },
      });
      select(undefined);
      setMessage("Publisher withdrawn. Running Apps are unchanged.");
      void refetch();
    } catch {
      setError(true);
    } finally {
      setBusy(false);
    }
  }
  return (
    <>
      <PageHeader
        title="App publishers"
        icon={<KeyRound />}
        description="Manage who can sign private App releases for this workspace."
        actions={
          <div class="flex flex-wrap gap-2">
            <Button variant="secondary" disabled={records.loading} onClick={refresh}>
              Refresh
            </Button>
            <Show when={manage()}>
              <Button onClick={() => setAdding(true)}>Approve a publisher</Button>
            </Show>
          </div>
        }
      />
      <div class="mb-5 flex flex-wrap items-center gap-x-3 gap-y-1">
        <span class="text-sm text-muted-foreground">Workspace ID</span>
        <Copyable value={props.workspace} label="workspace ID" />
      </div>
      <Show when={message()}>
        <Alert tone="success" class="mb-4">
          {message()}
        </Alert>
      </Show>
      <Loaded resource={records} subject="App publishers" onRetry={refresh}>
        {(data) => (
          <>
            <Show
              when={data().signers.length}
              fallback={
                <EmptyState
                  title="No approved publishers"
                  icon={<KeyRound />}
                  description="Private releases need an approved publisher. Remembering a key on your computer only affects your local installs."
                />
              }
            >
              <ul class="divide-y divide-border border-y border-border">
                <For each={data().signers}>
                  {(signer) => (
                    <li class="flex flex-wrap items-start justify-between gap-4 py-5">
                      <div class="min-w-0 flex-1 basis-72 space-y-2">
                        <div class="flex flex-wrap items-center gap-2">
                          <h2 class="break-words font-semibold">{signer.name}</h2>
                          <StatusChip
                            tone={signer.state === "active" ? "success" : "neutral"}
                            label={titles[signer.state]}
                          />
                        </div>
                        <p class="text-sm text-muted-foreground">
                          {utc(signer.valid_from)} to {utc(signer.valid_until)} UTC
                        </p>
                        <code class="block select-all break-all text-xs">{signer.fingerprint}</code>
                      </div>
                      <Show when={manage() && ["active", "scheduled"].includes(signer.state)}>
                        <Button
                          variant="secondary"
                          aria-label={`Withdraw approval for ${signer.name}`}
                          onClick={() => {
                            setError(false);
                            select(signer);
                          }}
                        >
                          Withdraw
                        </Button>
                      </Show>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
            <div class="mt-4 flex gap-2">
              <Show when={after()}>
                <Button variant="secondary" onClick={() => setAfter("")}>
                  First page
                </Button>
              </Show>
              <Show when={data().next}>
                {(cursor) => (
                  <Button variant="secondary" onClick={() => setAfter(cursor())}>
                    Next page
                  </Button>
                )}
              </Show>
            </div>
          </>
        )}
      </Loaded>
      <Show when={adding() && manage()}>
        <Approve
          workspace={props.workspace}
          done={(changed) => {
            setAdding(false);
            if (changed) {
              setMessage("Publisher approval saved.");
              if (after()) setAfter("");
              else void refetch();
            }
          }}
        />
      </Show>
      <Show when={selected()}>
        {(signer) => (
          <Dialog
            open={true}
            title={`Withdraw approval for ${signer().name}?`}
            description="This key will no longer authorize new private releases in this workspace. Running Apps will continue. To approve the publisher again, use a new key."
            onOpenChange={(open) => {
              if (!open && !busy()) select(undefined);
            }}
            footer={
              <>
                <Button variant="secondary" disabled={busy()} onClick={() => select(undefined)}>
                  Cancel
                </Button>
                <Button variant="destructive" loading={busy()} onClick={withdraw}>
                  Withdraw approval
                </Button>
              </>
            }
          >
            <code class="block break-all text-xs">{signer().fingerprint}</code>
            <Show when={error()}>
              <Alert tone="danger" class="mt-4">
                Could not withdraw approval. Check your workspace access and try again.
              </Alert>
            </Show>
          </Dialog>
        )}
      </Show>
    </>
  );
}

export default function Publishers() {
  return (
    <Show keyed when={me()?.workspace.id}>
      {(id) => <Registry workspace={id} />}
    </Show>
  );
}
