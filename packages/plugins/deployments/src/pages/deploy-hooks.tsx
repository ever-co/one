import { api, can, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Copyable,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Webhook from "lucide-solid/icons/webhook";
import { createSignal, For, Show } from "solid-js";
import { type Confirmation, ConfirmDialog, failed, PROJECT_NOT_FOUND, topics } from "../shared";

// ── /projects/:projectId/deploy-hooks (spec 031 decision 7) ──────────────────

/** A hook as the API lists it: never its token or secret. */
export interface DeployHook {
  id: string;
  label: string;
  selector: { resource_ids?: string[]; environment_id?: string };
  allowed_params: string[];
  url: string;
  created_at: string;
  last_used_at: string | null;
  revoked_at: string | null;
}

/** What a new or rotated hook answers, once. */
export interface IssuedHook {
  id: string;
  url?: string;
  token: string;
  secret: string;
}

interface Environment {
  id: string;
  name: string;
}

/** What a call may pass: the hook takes nothing else. */
export const PARAMS: { id: string; label: string }[] = [
  { id: "ref", label: "ref: deploy this branch or tag" },
  { id: "commit", label: "commit: deploy this commit" },
  { id: "image", label: "image: deploy this image" },
  { id: "preview_ref", label: "preview_ref: a preview for this ref" },
  { id: "cancel_previous", label: "cancel_previous: cancel what it started before" },
];
const DEFAULT_PARAMS = ["ref", "commit", "image"];

const hooksUrl = (project: string) =>
  `/v1/deployments/deploy-hooks?project=${encodeURIComponent(project)}`;

/**
 * A token and its signing secret, shown once. They are kept as a hash and sealed: nobody can read
 * them again, and a lost one is rotated.
 */
export function IssuedDialog(props: { issued: IssuedHook | null; onClose: () => void }) {
  return (
    <Dialog
      open={props.issued !== null}
      onOpenChange={(open) => !open && props.onClose()}
      title="Copy the token and the secret now"
      description="They are shown once. Ever One keeps only a hash of the token and the secret sealed: if you lose them, rotate the hook."
      footer={<Button onClick={props.onClose}>Done</Button>}
    >
      <Show when={props.issued}>
        {(h) => (
          <dl class="space-y-3 text-sm">
            <Show when={h().url}>
              {(url) => (
                <div>
                  <dt class="mb-1 font-medium">URL</dt>
                  <dd>
                    <Copyable value={url()} label="hook URL" />
                  </dd>
                </div>
              )}
            </Show>
            <div>
              <dt class="mb-1 font-medium">Token (Authorization: Bearer …)</dt>
              <dd>
                <Copyable value={h().token} label="hook token" />
              </dd>
            </div>
            <div>
              <dt class="mb-1 font-medium">Signing secret (HMAC-SHA256 of timestamp.body)</dt>
              <dd>
                <Copyable value={h().secret} label="signing secret" />
              </dd>
            </div>
          </dl>
        )}
      </Show>
    </Dialog>
  );
}

function CreateDialog(props: {
  open: boolean;
  project: string;
  onClose: () => void;
  onIssued: (h: IssuedHook) => void;
}) {
  const [environments] = useLiveQuery(
    () =>
      api.get<Environment[]>(
        `/v1/resources/environments?project=${encodeURIComponent(props.project)}`,
      ),
    topics,
  );
  const [label, setLabel] = createSignal("");
  const [environment, setEnvironment] = createSignal("");
  const [params, setParams] = createSignal<string[]>(DEFAULT_PARAMS);
  const [busy, setBusy] = createSignal(false);
  const envs = () => (environments.error ? [] : (environments() ?? []));
  const chosen = () => environment() || envs()[0]?.id || "";
  const toggle = (id: string, on: boolean) =>
    setParams((p) => (on ? [...p.filter((x) => x !== id), id] : p.filter((x) => x !== id)));
  const close = () => {
    setLabel("");
    setEnvironment("");
    setParams(DEFAULT_PARAMS);
    props.onClose();
  };
  const run = async () => {
    setBusy(true);
    try {
      const issued = await api.post<IssuedHook>(hooksUrl(props.project), {
        label: label().trim(),
        environment: chosen(),
        allowed_params: params(),
      });
      close();
      props.onIssued(issued);
    } catch (error) {
      failed("Could not create the hook", error);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => !open && close()}
      title="New deploy hook"
      description="A URL a CI job calls to deploy every placed resource of one environment. The call proves itself with a token and a signature."
      footer={
        <>
          <Button variant="secondary" onClick={close}>
            Cancel
          </Button>
          <Button
            loading={busy()}
            disabled={!label().trim() || !chosen()}
            onClick={() => void run()}
          >
            Create
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <Field label="Label" for="hook-label" hint="Who calls it, so a list of hooks reads well.">
          <Input
            id="hook-label"
            maxLength={100}
            value={label()}
            onInput={(e) => setLabel(e.currentTarget.value)}
          />
        </Field>
        <Field label="Environment" for="hook-environment">
          <NativeSelect
            id="hook-environment"
            value={chosen()}
            onChange={(e) => setEnvironment(e.currentTarget.value)}
          >
            <For each={envs()}>{(e) => <option value={e.id}>{e.name}</option>}</For>
          </NativeSelect>
        </Field>
        <fieldset class="space-y-2 text-sm">
          <legend class="mb-1 font-medium">What a call may pass</legend>
          <For each={PARAMS}>
            {(p) => (
              <label class="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={params().includes(p.id)}
                  onChange={(e) => toggle(p.id, e.currentTarget.checked)}
                />
                <code class="text-xs">{p.label}</code>
              </label>
            )}
          </For>
        </fieldset>
      </div>
    </Dialog>
  );
}

function scopeOf(h: DeployHook, envs: Environment[]): string {
  if (h.selector.environment_id) {
    const env = envs.find((e) => e.id === h.selector.environment_id);
    return `Environment ${env?.name ?? h.selector.environment_id}`;
  }
  const n = h.selector.resource_ids?.length ?? 0;
  return n === 1 ? "1 resource" : `${n} resources`;
}

function DeployHooks(props: { project: string }) {
  const [hooks, { refetch }] = useLiveQuery(
    () => api.get<DeployHook[]>(hooksUrl(props.project)),
    topics,
  );
  const [environments] = useLiveQuery(
    () =>
      api.get<Environment[]>(
        `/v1/resources/environments?project=${encodeURIComponent(props.project)}`,
      ),
    topics,
  );
  const [creating, setCreating] = createSignal(false);
  const [issued, setIssued] = createSignal<IssuedHook | null>(null);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);
  const manage = () => can("deployments:manage");
  const envs = () => (environments.error ? [] : (environments() ?? []));

  const rotate = (h: DeployHook) =>
    setConfirmation({
      title: `Rotate "${h.label}"?`,
      description:
        "Its token and secret are replaced at once: calls with the old ones are refused from now on. The new ones are shown once.",
      action: "Rotate",
      destructive: true,
      run: async () => {
        const fresh = await api.post<IssuedHook>(
          `/v1/deployments/deploy-hooks/${encodeURIComponent(h.id)}/rotate`,
        );
        setIssued({ ...fresh, url: h.url });
      },
      done: "Hook rotated",
      failure: "Could not rotate the hook",
    });
  const revoke = (h: DeployHook) =>
    setConfirmation({
      title: `Revoke "${h.label}"?`,
      description: "Its URL answers 404 from now on. A revoked hook cannot be brought back.",
      action: "Revoke",
      destructive: true,
      run: () => api.delete(`/v1/deployments/deploy-hooks/${encodeURIComponent(h.id)}`),
      done: "Hook revoked",
      failure: "Could not revoke the hook",
    });

  return (
    <>
      <PageHeader
        docs="platform/deployments#deploy-hooks"
        local={`ever-one hooks list --project ${props.project}`}
        title="Deploy hooks"
        description="URLs a CI job calls to deploy this project's resources, each with its own token and signing secret."
        icon={<Webhook class="h-4 w-4" />}
        actions={
          <Show when={manage()}>
            <Button onClick={() => setCreating(true)}>New hook</Button>
          </Show>
        }
      />
      <Loaded
        resource={hooks}
        subject="deploy hooks"
        onRetry={refetch}
        notFound={PROJECT_NOT_FOUND}
      >
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                icon={<Webhook class="h-5 w-5" />}
                title="No deploy hooks"
                description="A deploy hook lets a CI job deploy without a person's session: it calls one URL with a token and a signature."
                action={
                  <Show when={manage()}>
                    <Button onClick={() => setCreating(true)}>New hook</Button>
                  </Show>
                }
                docs={{ page: "platform/deployments#deploy-hooks" }}
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Hook</Th>
                  <Th>Deploys</Th>
                  <Th>May pass</Th>
                  <Th>Last used</Th>
                  <Th>
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={list()}>
                  {(h) => (
                    <Tr>
                      <Td>
                        <div class="font-medium">{h.label}</div>
                        <div class="font-mono text-xs text-muted-foreground">{h.id}</div>
                      </Td>
                      <Td>{scopeOf(h, envs())}</Td>
                      <Td class="font-mono text-xs">{h.allowed_params.join(", ") || "—"}</Td>
                      <Td class="whitespace-nowrap tabular-nums text-muted-foreground">
                        <Show when={!h.revoked_at} fallback={<Badge tone="neutral">Revoked</Badge>}>
                          {h.last_used_at ? formatDateTime(h.last_used_at) : "Never"}
                        </Show>
                      </Td>
                      <Td align="right">
                        <Show when={manage() && !h.revoked_at}>
                          <div class="flex justify-end gap-1">
                            <Button size="sm" variant="ghost" onClick={() => rotate(h)}>
                              Rotate<span class="sr-only"> {h.label}</span>
                            </Button>
                            <Button size="sm" variant="ghost" onClick={() => revoke(h)}>
                              Revoke<span class="sr-only"> {h.label}</span>
                            </Button>
                          </div>
                        </Show>
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
      <Show when={!manage()}>
        <Alert tone="info" class="mt-4">
          Creating, rotating and revoking hooks needs the deployments:manage permission.
        </Alert>
      </Show>
      <CreateDialog
        open={creating()}
        project={props.project}
        onClose={() => setCreating(false)}
        onIssued={(h) => {
          setIssued(h);
          toast("Hook created", { tone: "success" });
          refetch();
        }}
      />
      <IssuedDialog issued={issued()} onClose={() => setIssued(null)} />
      <ConfirmDialog
        confirmation={confirmation()}
        onClose={() => setConfirmation(null)}
        onDone={refetch}
      />
    </>
  );
}

export default function DeployHooksPage() {
  const params = useParams<{ projectId: string }>();
  return <DeployHooks project={params.projectId} />;
}
