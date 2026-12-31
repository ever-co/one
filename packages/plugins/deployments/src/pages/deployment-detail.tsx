import { A, api, can, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  CopyAsCli,
  formatDateTime,
  Loaded,
  PageHeader,
  Section,
} from "@ever-one/ui";
import ArrowLeft from "lucide-solid/icons/arrow-left";
import Rocket from "lucide-solid/icons/rocket";
import { createSignal, For, type JSX, Show } from "solid-js";
import { BundleReview } from "../bundle-review";
import { PromoteDialog } from "../dialogs";
import { Approval, Notes, Phases, WhatChanged } from "../pipeline";
import {
  type Confirmation,
  ConfirmDialog,
  type Deployment,
  listHref,
  type Pointer,
  StatusBadge,
  shortRelease,
  shortSha,
  topics,
  triggerLabel,
  UrlState,
  WORKING,
} from "../shared";

// ── /projects/:projectId/deployments/:deploymentId ──────────────────────────

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class="flex items-center justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <span class="text-muted-foreground">{props.label}</span>
      <span class="min-w-0 truncate text-right font-medium">{props.children}</span>
    </div>
  );
}

function DeploymentView(props: { slug: string; id: string }) {
  const [deployment, { refetch }] = useLiveQuery(
    () => api.get<Deployment>(`/v1/deployments/${encodeURIComponent(props.id)}`),
    topics,
  );
  const [pointers, pointerControls] = useLiveQuery(
    () => api.get<Pointer[]>(`/v1/deployments/current?project=${encodeURIComponent(props.slug)}`),
    topics,
  );
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);
  const [promoting, setPromoting] = createSignal(false);
  const serving = () =>
    pointers.error ? [] : (pointers() ?? []).filter((p) => p.current?.id === props.id);
  const privateApp = (d: Deployment) => d.triggerDetail?.private_app === true;
  const ready = (d: Deployment) => !privateApp(d) && d.status === "ready" && Boolean(d.renderId);
  const servesProduction = () => serving().some((p) => p.env === "production");
  /** Older than what its environment serves now: rolling back to it makes sense. */
  const behindCurrent = (d: Deployment) => {
    const list = pointers.error ? [] : (pointers() ?? []);
    const current = list.find((p) => p.env === d.env)?.current;
    return Boolean(
      current && current.id !== d.id && Date.parse(d.createdAt) < Date.parse(current.createdAt),
    );
  };

  return (
    <>
      <A
        href={listHref(props.slug)}
        class="mb-4 inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground"
      >
        <ArrowLeft class="h-3 w-3" /> All deployments
      </A>
      <Loaded
        resource={deployment}
        subject="deployments"
        onRetry={refetch}
        notFound={{
          title: "Deployment not found",
          description: "It may belong to another team, or the link is wrong.",
        }}
      >
        {(d) => (
          <>
            <PageHeader
              docs="platform/deployments"
              local={privateApp(d()) ? undefined : "0 inspect <deployment>"}
              title={d().commit ? `Deploy of ${shortSha(d().commit)}` : "Deployment"}
              description={`${d().env} · ${privateApp(d()) ? "Private App" : (d().gitRef ?? "the project's branch")} · ${d().id}`}
              icon={<Rocket class="h-4 w-4" />}
              actions={
                <Show when={can("deployments:write")}>
                  <Show when={ready(d()) && !servesProduction()}>
                    <Button
                      variant="secondary"
                      onClick={() =>
                        setConfirmation({
                          title: "Promote to production?",
                          description: `Production starts serving ${shortSha(d().commit)}. Nothing is rebuilt.`,
                          action: "Promote",
                          run: () =>
                            api.post(`/v1/deployments/${encodeURIComponent(d().id)}/promote`),
                          done: "Promoted to production",
                          failure: "Could not promote",
                        })
                      }
                    >
                      Promote to production
                    </Button>
                  </Show>
                  <Show when={ready(d()) && behindCurrent(d())}>
                    <Button
                      variant="secondary"
                      onClick={() =>
                        setConfirmation({
                          title: `Roll ${d().env} back to this deploy?`,
                          description: `${d().env} starts serving ${shortSha(d().commit)} again. Nothing is rebuilt.`,
                          action: "Roll back",
                          destructive: true,
                          run: () =>
                            api.post("/v1/deployments/rollback", {
                              project: props.slug,
                              environment: d().env,
                              to: d().id,
                            }),
                          done: `${d().env} rolled back`,
                          failure: "Could not roll back",
                        })
                      }
                    >
                      Roll back to this
                    </Button>
                  </Show>
                  <Show
                    when={
                      !privateApp(d()) && d().resourceId && d().releaseId && d().status === "ready"
                    }
                  >
                    <Button variant="secondary" onClick={() => setPromoting(true)}>
                      Promote…
                    </Button>
                  </Show>
                  <Show when={WORKING.includes(d().status)}>
                    <Button
                      variant="destructive"
                      onClick={() =>
                        setConfirmation({
                          title: "Cancel this deploy?",
                          description: d().resourceId
                            ? "The pipeline stops at its next step and undoes what it started; what served before stays."
                            : "The target is asked to stop; what is serving now stays.",
                          action: "Cancel deploy",
                          destructive: true,
                          run: () =>
                            api.post(`/v1/deployments/${encodeURIComponent(d().id)}/cancel`),
                          done: "Deploy canceled",
                          failure: "Could not cancel",
                        })
                      }
                    >
                      Cancel deploy
                    </Button>
                  </Show>
                </Show>
              }
            />
            <Show when={privateApp(d()) && /^dpl_[a-z0-9_]+$/i.test(d().id)}>
              <CopyAsCli class="mb-4" command={`ever one deployments get ${d().id}`} />
            </Show>
            <Approval deployment={d()} onDone={refetch} />
            <Show when={privateApp(d()) && d().status === "deploying" && can("deployments:create")}>
              <BundleReview deployment={d()} />
            </Show>
            <For each={serving()}>
              {(p) => (
                <Alert tone="success" class="mb-6" title={`Currently serving ${p.env}`}>
                  <Show when={p.rolledBack}>
                    <Badge tone="warning" class="mt-1">
                      Rolled back
                    </Badge>
                  </Show>
                </Alert>
              )}
            </For>
            <Section title="Details">
              <Row label="Status">
                <StatusBadge status={d().status} />
              </Row>
              <Show when={d().message}>{(why) => <Row label="Why it failed">{why()}</Row>}</Show>
              <Show when={d().resourceId}>
                {(id) => (
                  <Row label="Resource">
                    <code class="text-xs">{id()}</code>
                  </Row>
                )}
              </Show>
              <Show when={d().releaseId}>
                {(id) => (
                  <Row label="Release">
                    <code class="text-xs" title={id()}>
                      {shortRelease(id())}
                    </code>
                  </Row>
                )}
              </Show>
              <Show when={d().trigger}>
                <Row label="Started by">{triggerLabel(d().trigger)}</Row>
              </Show>
              <Show when={d().buildId}>
                {(id) => (
                  <Row label="Build">
                    <code class="text-xs">{id()}</code>
                  </Row>
                )}
              </Show>
              <Row label="URL">
                <UrlState deployment={d()} />
              </Row>
              <Row label="Environment">{d().env}</Row>
              <Row label="Target">{d().target}</Row>
              <Row label="Commit">
                <code class="text-xs">{d().commit ?? "—"}</code>
              </Row>
              <Row label="Ref">{d().gitRef ?? "—"}</Row>
              <Row label="Render">
                <code class="text-xs">{d().renderId ?? "—"}</code>
              </Row>
              <Row label="Started from">{d().source}</Row>
              <Row label="Created">{formatDateTime(d().createdAt)}</Row>
              <Row label="Ready">{formatDateTime(d().readyAt)}</Row>
            </Section>
            <Phases deployment={d()} />
            <Notes deployment={d()} />
            <WhatChanged deployment={d()} />
            <Show when={!privateApp(d()) && d().resourceId}>
              {(resource) => (
                <PromoteDialog
                  open={promoting()}
                  onClose={() => setPromoting(false)}
                  onDone={refetch}
                  resource={resource()}
                  project={props.slug}
                  from={d().env}
                  release={d().releaseId}
                />
              )}
            </Show>
          </>
        )}
      </Loaded>
      <ConfirmDialog
        confirmation={confirmation()}
        onClose={() => setConfirmation(null)}
        onDone={() => {
          refetch();
          pointerControls.refetch();
        }}
      />
    </>
  );
}

export default function DeploymentDetail() {
  const params = useParams<{ projectId: string; deploymentId: string }>();
  return <DeploymentView slug={params.projectId} id={params.deploymentId} />;
}
