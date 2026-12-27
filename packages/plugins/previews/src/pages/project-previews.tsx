import { A, api, can, problemMessage, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Button,
  buttonVariants,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  PageHeader,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import GitPullRequest from "lucide-solid/icons/git-pull-request";
import { createSignal, For, Show } from "solid-js";
import {
  act,
  canExtend,
  canWake,
  PROJECT_NOT_FOUND,
  type Preview,
  previewHref,
  previewsHref,
  previewsUrl,
  refLabel,
  StatusBadge,
  TrustBadge,
  topics,
} from "../shared";

// ── /projects/:projectId/previews (spec 033 decision 24) ────────────────────

/** Asks for a preview of a ref: a branch, a tag, `pr:42` or a commit. */
function CreateDialog(props: {
  open: boolean;
  slug: string;
  onClose: () => void;
  onMade: () => void;
}) {
  const [reference, setReference] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const close = () => {
    setReference("");
    props.onClose();
  };
  const run = async () => {
    setBusy(true);
    try {
      await api.post("/v1/previews", { project: props.slug, ref: reference().trim() });
      toast("Preview requested", { tone: "success" });
      props.onMade();
      close();
    } catch (error) {
      toast("Could not create the preview", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => !open && close()}
      title="New preview"
      description="Every app, static site and stack of the template environment gets its own copy for this ref, and is deployed."
      footer={
        <>
          <Button variant="secondary" onClick={close}>
            Cancel
          </Button>
          <Button onClick={run} disabled={busy() || reference().trim() === ""}>
            Create preview
          </Button>
        </>
      }
    >
      <Field label="Ref" for="preview-ref" hint="A branch (feature/x), a tag, pr:42, or a commit">
        <Input
          id="preview-ref"
          value={reference()}
          onInput={(e) => setReference(e.currentTarget.value)}
          autocomplete="off"
        />
      </Field>
    </Dialog>
  );
}

/** One preview's row: its ref, status, trust, expiry and what a person may do. */
function Row(props: { slug: string; preview: Preview; refetch: () => void }) {
  const p = () => props.preview;
  const manage = () => can("previews:manage");
  return (
    <Tr>
      <Td>
        <A href={previewHref(props.slug, p().id)} class="font-medium hover:underline">
          {refLabel(p().ref_key)}
        </A>
      </Td>
      <Td>
        <StatusBadge status={p().status} />
      </Td>
      <Td>
        <TrustBadge trust={p().trust} />
      </Td>
      <Td>{p().members.filter((m) => m.instance).length}</Td>
      <Td>{formatDateTime(p().expires_at)}</Td>
      <Td align="right">
        <Show when={manage()}>
          <div class="flex justify-end gap-2">
            <Show when={canWake(p())}>
              <Button size="sm" variant="secondary" onClick={() => act(p(), "wake", props.refetch)}>
                Wake
              </Button>
            </Show>
            <Show when={canExtend(p())}>
              <Button
                size="sm"
                variant="secondary"
                onClick={() => act(p(), "extend", props.refetch)}
                aria-label={`Keep ${refLabel(p().ref_key)} 30 more days`}
              >
                Extend
              </Button>
            </Show>
          </div>
        </Show>
      </Td>
    </Tr>
  );
}

export default function ProjectPreviews() {
  const params = useParams<{ projectId: string }>();
  const [list, { refetch }] = useLiveQuery(
    () => api.get<{ previews: Preview[] }>(previewsUrl(params.projectId)),
    topics,
  );
  const [creating, setCreating] = createSignal(false);
  return (
    <>
      <PageHeader
        title="Previews"
        description="A copy of this project per pull request or branch, removed when it closes, goes idle or grows old."
        icon={<GitPullRequest class="h-4 w-4" />}
        docs="platform/previews"
        local={`ever-one previews list ${params.projectId}`}
        actions={
          <div class="flex gap-2">
            <A
              href={`${previewsHref(params.projectId)}/settings`}
              class={buttonVariants({ variant: "secondary", size: "sm" })}
            >
              Settings
            </A>
            <Show when={can("previews:manage")}>
              <Button size="sm" onClick={() => setCreating(true)}>
                New preview
              </Button>
            </Show>
          </div>
        }
      />
      <Loaded resource={list} subject="the previews" onRetry={refetch} notFound={PROJECT_NOT_FOUND}>
        {(body) => (
          <Show
            when={body().previews.length > 0}
            fallback={
              <EmptyState
                title="No previews yet"
                description="Turn on pull-request previews in the settings, or create one for a branch."
                icon={<GitPullRequest class="h-5 w-5" />}
                local={`ever-one previews create ${params.projectId} feature/x`}
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Ref</Th>
                  <Th>Status</Th>
                  <Th>Trust</Th>
                  <Th>Instances</Th>
                  <Th>Expires</Th>
                  <Th align="right">
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={body().previews}>
                  {(preview) => <Row slug={params.projectId} preview={preview} refetch={refetch} />}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
      <CreateDialog
        open={creating()}
        slug={params.projectId}
        onClose={() => setCreating(false)}
        onMade={refetch}
      />
    </>
  );
}
