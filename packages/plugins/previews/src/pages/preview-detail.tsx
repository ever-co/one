import { A, api, can, useBreadcrumb, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Card,
  CardContent,
  Dialog,
  formatDateTime,
  Loaded,
  PageHeader,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import GitPullRequest from "lucide-solid/icons/git-pull-request";
import { createSignal, For, type JSX, Show } from "solid-js";
import {
  act,
  canApprove,
  canDestroy,
  canExtend,
  canWake,
  type Preview,
  previewsHref,
  previewUrl,
  refLabel,
  StatusBadge,
  TrustBadge,
  topics,
} from "../shared";

// ── /projects/:projectId/previews/:previewId (spec 033 decision 24) ──────────

/** A fact of the preview, as a term and its value. */
function Fact(props: { term: string; children: JSX.Element }) {
  return (
    <div>
      <dt class="text-xs text-muted-foreground">{props.term}</dt>
      <dd class="mt-0.5 text-sm">{props.children}</dd>
    </div>
  );
}

/** Asks before removing: the instances and their data go (decision 17), the hosts stay. */
function DestroyDialog(props: {
  preview: Preview | null;
  onClose: () => void;
  onDone: () => void;
}) {
  return (
    <Dialog
      open={props.preview !== null}
      onOpenChange={(open) => !open && props.onClose()}
      title="Remove this preview?"
      description="Its instances and their data are removed. Its addresses stay reserved for the ref."
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Keep it
          </Button>
          <Button
            variant="destructive"
            onClick={() => {
              const p = props.preview;
              props.onClose();
              if (p) void act(p, "destroy", props.onDone);
            }}
          >
            Remove preview
          </Button>
        </>
      }
    />
  );
}

function PreviewView(props: { slug: string; preview: Preview; refetch: () => void }) {
  const p = () => props.preview;
  const [removing, setRemoving] = createSignal<Preview | null>(null);
  // After the Previews item of the project's navigation: this preview's ref.
  useBreadcrumb(() => [{ label: refLabel(p().ref_key) }]);
  const manage = () => can("previews:manage");
  return (
    <>
      <PageHeader
        title={refLabel(p().ref_key)}
        description={
          p().origin === "pr"
            ? "A pull request's preview: it follows the pull request and goes when it closes."
            : "A preview of a ref, asked for by hand or by a branch push."
        }
        icon={<GitPullRequest class="h-4 w-4" />}
        local={`ever-one previews get ${p().id}`}
        actions={
          <div class="flex flex-wrap gap-2">
            <Show when={canApprove(p()) && can("previews:approve")}>
              <Button size="sm" onClick={() => act(p(), "approve", props.refetch)}>
                Approve this commit
              </Button>
            </Show>
            <Show when={manage() && canWake(p())}>
              <Button size="sm" variant="secondary" onClick={() => act(p(), "wake", props.refetch)}>
                Wake
              </Button>
            </Show>
            <Show when={manage() && canExtend(p())}>
              <Button
                size="sm"
                variant="secondary"
                onClick={() => act(p(), "extend", props.refetch)}
              >
                Keep 30 more days
              </Button>
            </Show>
            <Show when={manage() && canDestroy(p())}>
              <Button size="sm" variant="destructive" onClick={() => setRemoving(p())}>
                Remove
              </Button>
            </Show>
          </div>
        }
      />
      <Show when={p().status === "pending_approval"}>
        <Alert tone="warning" title="Waiting for a member's approval" class="mb-4">
          This pull request's head is untrusted: nothing is built until someone who may approve
          looks at commit <code class="font-mono">{p().head_sha?.slice(0, 12)}</code> and approves
          it. It then builds without secrets; a new push waits for a new approval.
        </Alert>
      </Show>
      <Show when={p().status === "limited"}>
        <Alert tone="warning" title="Waiting for a slot" class="mb-4">
          The project runs as many previews as its settings allow. This one starts when another is
          removed, or when the limit is raised.
        </Alert>
      </Show>
      <Show when={p().status === "failed" && p().reason}>
        {(reason) => (
          <Alert tone="danger" title="This preview failed" class="mb-4">
            <pre class="mt-1 max-h-72 overflow-auto whitespace-pre-wrap font-mono text-xs">
              {reason()}
            </pre>
          </Alert>
        )}
      </Show>
      <Card class="mb-6">
        <CardContent class="pt-4">
          <dl class="grid grid-cols-2 gap-4 sm:grid-cols-4">
            <Fact term="Status">
              <StatusBadge status={p().status} />
            </Fact>
            <Fact term="Trust">
              <TrustBadge trust={p().trust} />
            </Fact>
            <Fact term="Commit">
              <code class="font-mono">{p().head_sha?.slice(0, 12) ?? "the head"}</code>
            </Fact>
            <Fact term="Expires">{formatDateTime(p().expires_at)}</Fact>
            <Fact term="Created">{formatDateTime(p().created_at)}</Fact>
            <Fact term="Last deployed">
              {p().last_deployed_at ? formatDateTime(p().last_deployed_at ?? "") : "not yet"}
            </Fact>
          </dl>
        </CardContent>
      </Card>
      <h2 class="mb-2 text-sm font-semibold">What it copies</h2>
      <Table>
        <THead>
          <tr>
            <Th>Template</Th>
            <Th>Its instance</Th>
          </tr>
        </THead>
        <tbody>
          <For each={p().members}>
            {(m) => (
              <Tr>
                <Td>
                  <code class="font-mono">{m.template}</code>
                </Td>
                <Td>
                  <Show
                    when={m.instance}
                    fallback={
                      <span class="text-muted-foreground">
                        {m.database === "shared"
                          ? "Shares the template's database"
                          : m.database
                            ? `Its own ${m.database} (not available yet)`
                            : "Not made yet"}
                      </span>
                    }
                  >
                    {(instance) => <code class="font-mono">{instance()}</code>}
                  </Show>
                </Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
      <DestroyDialog
        preview={removing()}
        onClose={() => setRemoving(null)}
        onDone={props.refetch}
      />
    </>
  );
}

export default function PreviewDetail() {
  const params = useParams<{ projectId: string; previewId: string }>();
  const [preview, { refetch }] = useLiveQuery(
    () => api.get<Preview>(previewUrl(params.previewId)),
    topics,
  );
  return (
    <>
      <A
        href={previewsHref(params.projectId)}
        class="mb-4 inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground"
      >
        All previews
      </A>
      <Loaded
        resource={preview}
        subject="this preview"
        onRetry={refetch}
        notFound={{
          title: "Preview not found",
          description: "It may have been removed, or it belongs to another team.",
        }}
        problemLevel={1}
      >
        {(p) => <PreviewView slug={params.projectId} preview={p()} refetch={refetch} />}
      </Loaded>
    </>
  );
}
