import { api, can, me } from "@ever-one/plugin-sdk";
import { Button, type RightLine, RightsList } from "@ever-one/ui";
import { createSignal, Show } from "solid-js";

interface Subject {
  workspace_id: string;
  deployment: string;
  resource: string;
}
interface Receipt {
  subject: Subject;
  rights_hash: string;
  placement_hash: string;
  package: string;
}
interface Page extends Receipt {
  seen: boolean;
  lines: RightLine[];
}

export function ReadAccess(props: {
  subject: Subject;
  placement: string;
  digest: string;
  sentences: string[];
  current: boolean;
}) {
  const [page, setPage] = createSignal<Page>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const endpoint = "/v1/app-studio/rights";
  const allowed = () =>
    props.current &&
    can("app-studio:read") &&
    can("deployments:create") &&
    me()?.workspace.id === props.subject.workspace_id;
  const exact = (value: Receipt) =>
    value.subject.workspace_id === props.subject.workspace_id &&
    value.subject.deployment === props.subject.deployment &&
    value.subject.resource === props.subject.resource &&
    value.package === props.digest &&
    value.placement_hash === props.placement &&
    /^sha256:[0-9a-f]{64}$/.test(value.rights_hash);
  async function load() {
    if (!allowed() || busy()) return;
    setBusy(true);
    setError("");
    try {
      const current = await api.post<Page>(endpoint, props.subject);
      if (
        !allowed() ||
        !exact(current) ||
        typeof current.seen !== "boolean" ||
        !Array.isArray(current.lines) ||
        current.lines.length !== props.sentences.length ||
        !current.lines.every(
          (line, index) =>
            line.sentence === props.sentences[index] &&
            Array.isArray(line.purposes) &&
            line.purposes.every((p) => typeof p === "string"),
        )
      )
        throw new Error();
      setPage(current);
    } catch {
      setError("Could not verify the access list. Reopen this placement and check your access.");
    } finally {
      setBusy(false);
    }
  }
  async function record(current: Page) {
    if (!allowed() || busy() || page() !== current || current.seen || !exact(current)) return;
    setBusy(true);
    setError("");
    try {
      const receipt = await api.post<Receipt & { seen: boolean }>(`${endpoint}/seen`, {
        subject: props.subject,
        rights_hash: current.rights_hash,
        placement_hash: props.placement,
        package: props.digest,
      });
      if (
        !allowed() ||
        !exact(receipt) ||
        receipt.rights_hash !== current.rights_hash ||
        receipt.seen !== true
      )
        throw new Error();
      setPage({ ...current, seen: true });
    } catch {
      setPage(undefined);
      setError("Could not verify the record. Sign in again and reopen this placement.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <div class="space-y-2">
      <RightsList
        title="Requested access"
        lines={page()?.lines ?? props.sentences.map((sentence) => ({ sentence }))}
      />
      <Show when={allowed()}>
        <Show
          keyed
          when={page()}
          fallback={
            <Button variant="secondary" loading={busy()} onClick={() => void load()}>
              Check access record
            </Button>
          }
        >
          {(p) => (
            <div class="space-y-2">
              <p>
                Access list <code class="text-xs">{p.rights_hash}</code>
              </p>
              <Show
                when={p.seen}
                fallback={
                  <Button variant="secondary" loading={busy()} onClick={() => void record(p)}>
                    Mark as read
                  </Button>
                }
              >
                <p role="status">You marked this access list as read.</p>
              </Show>
              <p class="text-muted-foreground">
                This records what you read. Permissions and placement each require a separate
                decision.
              </p>
            </div>
          )}
        </Show>
        <Show when={error()}>
          <p role="alert" class="text-destructive">
            {error()}
          </p>
        </Show>
      </Show>
    </div>
  );
}
