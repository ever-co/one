import {
  A,
  api,
  can,
  useLiveQuery,
  useNavigate,
  useParams,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  Card,
  CardContent,
  Dialog,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  statusView,
  toast,
} from "@ever-one/ui";
import GitBranch from "lucide-solid/icons/git-branch";
import Radio from "lucide-solid/icons/radio";
import Rocket from "lucide-solid/icons/rocket";
import { createSignal, For, Show } from "solid-js";
import {
  type Confirmation,
  ConfirmDialog,
  type Deployment,
  DeploymentList,
  detailHref,
  ENVIRONMENTS,
  EnvironmentFilter,
  failed,
  type Pointer,
  PROJECT_NOT_FOUND,
  refLabel,
  StatusBadge,
  shortSha,
  topics,
  UrlState,
} from "../shared";

// ── /projects/:projectId/deployments ────────────────────────────────────────

function PointerCard(props: {
  slug: string;
  pointer: Pointer;
  onConfirm: (c: Confirmation) => void;
}) {
  const env = () => props.pointer.env;
  const current = () => props.pointer.current;
  const newer = () => {
    const latest = props.pointer.latest;
    return latest && latest.id !== current()?.id ? latest : null;
  };
  const promotable = (d: Deployment | null | undefined): d is Deployment =>
    Boolean(d && d.status === "ready" && d.renderId);

  const rollback = () =>
    props.onConfirm({
      title: `Roll back ${env()}?`,
      description: `${env()} goes back to the ready deploy before the one serving now. Nothing is rebuilt.`,
      action: "Roll back",
      destructive: true,
      run: () => api.post("/v1/deployments/rollback", { project: props.slug, environment: env() }),
      done: `${env()} rolled back`,
      failure: "Could not roll back",
    });
  const promote = (d: Deployment, label: string) =>
    props.onConfirm({
      title: label,
      description: `Production starts serving ${shortSha(d.commit)} (${d.env}). Nothing is rebuilt.`,
      action: "Promote",
      run: () => api.post(`/v1/deployments/${encodeURIComponent(d.id)}/promote`),
      done: "Promoted to production",
      failure: "Could not promote",
    });

  return (
    <Card class={current() ? "border-success/30" : undefined}>
      <CardContent class="space-y-3 pt-5">
        <div class="flex items-start justify-between gap-3">
          <div class="flex flex-wrap items-center gap-2">
            <Radio
              class={current() ? "h-4 w-4 text-emerald-600 dark:text-emerald-400" : "h-4 w-4"}
            />
            <span class="font-medium capitalize">{env()}</span>
            <Show when={props.pointer.rolledBack}>
              <Badge tone="warning">Rolled back</Badge>
            </Show>
          </div>
          <Show when={can("deployments:write")}>
            <div class="flex gap-2">
              <Show when={env() !== "production" && promotable(current()) ? current() : null}>
                {(d) => (
                  <Button
                    size="sm"
                    variant="secondary"
                    onClick={() => promote(d(), "Promote to production?")}
                  >
                    Promote to production
                  </Button>
                )}
              </Show>
              <Show when={current()}>
                <Button size="sm" variant="ghost" onClick={rollback}>
                  Roll back
                </Button>
              </Show>
            </div>
          </Show>
        </div>
        <Show
          when={current()}
          fallback={<p class="text-sm text-muted-foreground">Nothing is serving {env()} yet.</p>}
        >
          {(d) => (
            <div class="space-y-2 text-sm">
              <p>
                Currently serving{" "}
                <A href={detailHref(props.slug, d().id)} class="font-medium hover:underline">
                  <code class="text-xs">{shortSha(d().commit)}</code>
                </A>
                <Show when={d().gitRef}>
                  <span class="text-muted-foreground"> from {d().gitRef}</span>
                </Show>
                <span class="text-muted-foreground">
                  {" "}
                  · deployed {formatDateTime(d().createdAt)}
                </span>
              </p>
              <div class="flex flex-wrap items-center gap-2 text-xs">
                <StatusBadge status={d().status} />
                <UrlState deployment={d()} />
              </div>
            </div>
          )}
        </Show>
        <Show when={newer()}>
          {(d) => (
            <div class="flex flex-wrap items-center justify-between gap-2 rounded-md bg-surface-secondary px-3 py-2 text-xs">
              <span class="flex flex-wrap items-center gap-2">
                Newer deploy
                <A href={detailHref(props.slug, d().id)} class="hover:underline">
                  <code>{shortSha(d().commit)}</code>
                </A>
                <StatusBadge status={d().status} />
              </span>
              <Show when={env() === "production" && can("deployments:write") && promotable(d())}>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => promote(d(), "Serve the newer deploy?")}
                >
                  Serve it
                </Button>
              </Show>
            </div>
          )}
        </Show>
      </CardContent>
    </Card>
  );
}

/** One preview ref's site: what it serves, its own URL, and its own rollback (spec 001 D17). */
function PreviewRow(props: {
  slug: string;
  pointer: Pointer;
  onConfirm: (c: Confirmation) => void;
}) {
  const label = () => refLabel(props.pointer.ref ?? "");
  const current = () => props.pointer.current;
  const shown = () => current() ?? props.pointer.latest;
  const rollback = () =>
    props.onConfirm({
      title: `Roll back ${label()}?`,
      description: `The preview of ${label()} goes back to its ready deploy before the one serving now. Nothing is rebuilt.`,
      action: "Roll back",
      destructive: true,
      run: () =>
        api.post("/v1/deployments/rollback", {
          project: props.slug,
          environment: props.pointer.env,
          ref: props.pointer.ref,
        }),
      done: `${label()} rolled back`,
      failure: "Could not roll back",
    });
  return (
    <li class="flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-sm">
      <div class="min-w-0 space-y-1">
        <p class="flex flex-wrap items-center gap-2">
          <GitBranch class="h-4 w-4 shrink-0" aria-hidden="true" />
          <span class="font-medium">{label()}</span>
          <Show when={props.pointer.rolledBack}>
            <Badge tone="warning">Rolled back</Badge>
          </Show>
        </p>
        <Show
          when={shown()}
          fallback={<p class="text-xs text-muted-foreground">Nothing is serving it yet.</p>}
        >
          {(d) => (
            <div class="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
              <A href={detailHref(props.slug, d().id)} class="hover:underline">
                <code>{shortSha(d().commit)}</code>
              </A>
              <span>deployed {formatDateTime(d().createdAt)}</span>
              <StatusBadge status={d().status} />
              <UrlState deployment={d()} />
            </div>
          )}
        </Show>
      </div>
      <Show when={can("deployments:write") && current()}>
        <Button size="sm" variant="ghost" onClick={rollback} aria-label={`Roll back ${label()}`}>
          Roll back
        </Button>
      </Show>
    </li>
  );
}

function DeployDialog(props: { open: boolean; slug: string; onClose: () => void }) {
  const navigate = useNavigate();
  const [environment, setEnvironment] = createSignal("production");
  const [ref, setRef] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    try {
      const d = await api.post<Deployment>("/v1/deployments", {
        project: props.slug,
        environment: environment(),
        ref: ref().trim() || undefined,
      });
      toast(`Deployment ${statusView("deployment", d.status).label.toLowerCase()}`, {
        description: `${d.env} · ${d.gitRef ?? "the project's branch"}`,
        tone: "success",
      });
      setRef("");
      props.onClose();
      navigate(detailHref(props.slug, d.id));
    } catch (error) {
      failed("Could not deploy", error);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => !open && props.onClose()}
      title="Deploy"
      description="Builds the project from its repository and ships it to the environment."
    >
      <form class="space-y-4" onSubmit={submit}>
        <div class="grid gap-4 sm:grid-cols-2">
          <Field label="Environment" for="deploy-env">
            <NativeSelect
              id="deploy-env"
              value={environment()}
              onChange={(e) => setEnvironment(e.currentTarget.value)}
            >
              <For each={ENVIRONMENTS}>{(env) => <option value={env}>{env}</option>}</For>
            </NativeSelect>
          </Field>
          <Field
            label="Ref (optional)"
            for="deploy-ref"
            hint="Branch, tag, pull request or commit. On preview, each ref gets its own URL."
          >
            <Input
              id="deploy-ref"
              autocomplete="off"
              spellcheck={false}
              placeholder="main"
              value={ref()}
              onInput={(e) => setRef(e.currentTarget.value)}
            />
          </Field>
        </div>
        <div class="flex justify-end gap-3">
          <Button variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            Deploy
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

function ProjectDeploymentsView(props: { slug: string }) {
  const [search, setSearch] = useSearchParams();
  const env = () => (typeof search.env === "string" ? search.env : "");
  const [pointers, { refetch }] = useLiveQuery(
    () => api.get<Pointer[]>(`/v1/deployments/current?project=${encodeURIComponent(props.slug)}`),
    topics,
  );
  const [deploying, setDeploying] = createSignal(false);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);

  return (
    <>
      <PageHeader
        docs="platform/deployments"
        local="0 deploy"
        title="Deployments"
        description="What each environment serves, and every deploy of this project."
        icon={<Rocket class="h-4 w-4" />}
        actions={
          <Show when={can("deployments:create") && !pointers.error}>
            <Button onClick={() => setDeploying(true)}>
              <Rocket class="h-4 w-4" /> Deploy
            </Button>
          </Show>
        }
      />
      <Loaded
        resource={pointers}
        subject="deployments"
        onRetry={refetch}
        notFound={PROJECT_NOT_FOUND}
      >
        {(all) => {
          const list = () => all().filter((p) => !p.ref);
          const previews = () => all().filter((p) => p.ref);
          return (
            <>
              <h2 class="mb-3 text-sm font-semibold">Currently serving</h2>
              <Show
                when={list().length > 0}
                fallback={
                  <Card class="mb-8">
                    <CardContent class="pt-5 text-sm text-muted-foreground">
                      Nothing is serving yet. The first ready deploy takes its environment.
                    </CardContent>
                  </Card>
                }
              >
                <div class="mb-8 grid gap-4 lg:grid-cols-2">
                  <For each={list()}>
                    {(p) => (
                      <PointerCard slug={props.slug} pointer={p} onConfirm={setConfirmation} />
                    )}
                  </For>
                </div>
              </Show>
              <Show when={previews().length > 0}>
                <h2 class="mb-1 text-sm font-semibold">Previews</h2>
                <p class="mb-3 text-xs text-muted-foreground">
                  Each ref deployed to preview has its own URL. On hosted sites, a preview that is
                  not deployed for a while is removed; deploying the ref again brings the same URL
                  back.
                </p>
                <Card class="mb-8">
                  <ul class="divide-y divide-border">
                    <For each={previews()}>
                      {(p) => (
                        <PreviewRow slug={props.slug} pointer={p} onConfirm={setConfirmation} />
                      )}
                    </For>
                  </ul>
                </Card>
              </Show>
              <div class="mb-3 flex flex-wrap items-center justify-between gap-3">
                <h2 class="text-sm font-semibold">History</h2>
                <EnvironmentFilter
                  value={env()}
                  onChange={(v) => setSearch({ env: v || undefined })}
                />
              </div>
              {/* Keyed: a feed is one list; another environment is a new one. */}
              <Show when={env() || "*"} keyed>
                {(key) => (
                  <DeploymentList
                    project={props.slug}
                    env={key === "*" ? "" : key}
                    emptyAction={
                      <Show when={can("deployments:create")}>
                        <Button onClick={() => setDeploying(true)}>
                          <Rocket class="h-4 w-4" /> Deploy
                        </Button>
                      </Show>
                    }
                  />
                )}
              </Show>
            </>
          );
        }}
      </Loaded>
      <DeployDialog open={deploying()} slug={props.slug} onClose={() => setDeploying(false)} />
      <ConfirmDialog
        confirmation={confirmation()}
        onClose={() => setConfirmation(null)}
        onDone={refetch}
      />
    </>
  );
}

export default function ProjectDeployments() {
  const params = useParams<{ projectId: string }>();
  return <ProjectDeploymentsView slug={params.projectId} />;
}
