import { api, can, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  EmptyState,
  Field,
  formatDateTime,
  Loaded,
  Section,
  StatusChip,
  Textarea,
  toast,
} from "@ever-one/ui";
import GitCompare from "lucide-solid/icons/git-compare";
import { createSignal, For, type JSX, Show } from "solid-js";
import { type Deployment, failed, resourceDeploymentsUrl, shortRelease, topics } from "./shared";

// ── a resource's pipeline on its deployment's page (spec 031) ───────────────

/** The steps the pipeline went through, in order, each with when it began. */
export function Phases(props: { deployment: Deployment }) {
  return (
    <Show when={(props.deployment.phases ?? []).length > 0}>
      <Section title="Steps" description="What the pipeline did, in order.">
        <ol class="space-y-1 text-sm">
          <For each={props.deployment.phases}>
            {(phase, i) => (
              <li class="flex items-center justify-between gap-4 border-b border-border py-2 last:border-0">
                <span class="flex items-center gap-2">
                  <span class="w-5 text-right tabular-nums text-muted-foreground">{i() + 1}.</span>
                  <code class="text-xs">{phase.label}</code>
                </span>
                <span class="tabular-nums text-muted-foreground">{formatDateTime(phase.at)}</span>
              </li>
            )}
          </For>
        </ol>
      </Section>
    </Show>
  );
}

/** What a person should know about it: its snapshots, a `post` command that failed. */
export function Notes(props: { deployment: Deployment }) {
  return (
    <Show when={(props.deployment.notes ?? []).length > 0}>
      <Section title="Notes">
        <ul class="list-disc space-y-1 pl-5 text-sm">
          <For each={props.deployment.notes}>{(note) => <li>{note}</li>}</For>
        </ul>
      </Section>
    </Show>
  );
}

/**
 * A deployment waiting for a person's yes (decision 13): who holds `deployments:approve` approves
 * or rejects it, with an optional comment. The requester cannot approve their own, and the API
 * says so if they try.
 */
export function Approval(props: { deployment: Deployment; onDone: () => void }) {
  const [comment, setComment] = createSignal("");
  const [busy, setBusy] = createSignal<"approve" | "reject" | null>(null);
  const decide = async (verb: "approve" | "reject") => {
    setBusy(verb);
    try {
      const body = comment().trim() ? { comment: comment().trim() } : {};
      await api.post(`/v1/deployments/${encodeURIComponent(props.deployment.id)}/${verb}`, body);
      toast(verb === "approve" ? "Deployment approved" : "Deployment rejected", {
        tone: "success",
      });
      setComment("");
      props.onDone();
    } catch (error) {
      failed(verb === "approve" ? "Could not approve" : "Could not reject", error);
    } finally {
      setBusy(null);
    }
  };
  return (
    <Show when={props.deployment.status === "waiting_approval"}>
      <Alert tone="warning" class="mb-6" title="Waiting for approval">
        <Show
          when={can("deployments:approve")}
          fallback={<p>Someone who can approve deployments has to say yes before it goes on.</p>}
        >
          <div class="mt-2 space-y-3">
            <Field label="Comment (optional)" for="approval-comment">
              <Textarea
                id="approval-comment"
                rows={2}
                maxLength={1000}
                value={comment()}
                onInput={(e) => setComment(e.currentTarget.value)}
              />
            </Field>
            <div class="flex flex-wrap gap-2">
              <Button
                loading={busy() === "approve"}
                disabled={busy() !== null}
                onClick={() => void decide("approve")}
              >
                Approve
              </Button>
              <Button
                variant="destructive"
                loading={busy() === "reject"}
                disabled={busy() !== null}
                onClick={() => void decide("reject")}
              >
                Reject
              </Button>
            </div>
          </div>
        </Show>
      </Alert>
    </Show>
  );
}

// ── what changed ────────────────────────────────────────────────────────────

interface Change {
  name: string;
  change: "added" | "removed" | "changed";
}

interface ImageRef {
  registry?: string;
  repository?: string;
  tag?: string;
  digest?: string;
}

interface ProcessChange extends Change {
  image?: { from: ImageRef | null; to: ImageRef | null };
  env?: Change[];
  fields?: string[];
}

export interface ReleaseDiff {
  from: string;
  to: string;
  processes: ProcessChange[];
  routes: Change[];
  volumes: Change[];
  jobs: Change[];
}

const image = (i: ImageRef | null | undefined) =>
  !i
    ? "—"
    : `${i.repository ?? "?"}${i.digest ? `@${i.digest.replace(/^sha256:/, "").slice(0, 12)}` : i.tag ? `:${i.tag}` : ""}`;

const CHANGE: Record<Change["change"], { label: string; tone: "success" | "danger" | "info" }> = {
  added: { label: "Added", tone: "success" },
  removed: { label: "Removed", tone: "danger" },
  changed: { label: "Changed", tone: "info" },
};

function ChangeLine(props: { change: Change; children?: JSX.Element }) {
  return (
    <li class="py-1">
      <span class="flex flex-wrap items-center gap-2">
        <StatusChip
          tone={CHANGE[props.change.change].tone}
          label={CHANGE[props.change.change].label}
        />
        <code class="text-xs">{props.change.name}</code>
      </span>
      {props.children}
    </li>
  );
}

function Changes(props: { title: string; items: Change[] }) {
  return (
    <Show when={props.items.length > 0}>
      <h3 class="mt-3 text-xs font-medium uppercase tracking-wide text-muted-foreground">
        {props.title}
      </h3>
      <ul class="text-sm">
        <For each={props.items}>{(c) => <ChangeLine change={c} />}</For>
      </ul>
    </Show>
  );
}

/** Every part of a diff is empty: the two releases run the same thing. */
const same = (d: ReleaseDiff) =>
  d.processes.length + d.routes.length + d.volumes.length + d.jobs.length === 0;

/** The release this one replaced: the newest older deployment of the resource that went ready. */
export function previousRelease(d: Deployment, history: Deployment[]): string | undefined {
  const created = Date.parse(d.createdAt);
  return history.find(
    (o) =>
      o.id !== d.id &&
      o.status === "ready" &&
      o.releaseId &&
      o.releaseId !== d.releaseId &&
      Date.parse(o.createdAt) < created,
  )?.releaseId;
}

/**
 * What changed from the release that served before (decision 21): images, variables (a secret only
 * as "changed"), fields, routes, volumes and jobs. Never a value of a secret: the API sends none.
 */
export function WhatChanged(props: { deployment: Deployment }) {
  return (
    <Show when={props.deployment.resourceId}>
      {(resource) => (
        <Show when={props.deployment.releaseId}>
          {(release) => (
            <Section title="What changed">
              <History resource={resource()} deployment={props.deployment} release={release()} />
            </Section>
          )}
        </Show>
      )}
    </Show>
  );
}

function History(props: { resource: string; deployment: Deployment; release: string }) {
  const [history, { refetch }] = useLiveQuery(
    () => api.get<{ items: Deployment[] }>(`${resourceDeploymentsUrl(props.resource)}?limit=50`),
    topics,
  );
  return (
    <Loaded resource={history} subject="the resource's deployments" onRetry={refetch}>
      {(page) => (
        <Show
          when={previousRelease(props.deployment, page().items)}
          fallback={
            <p class="text-sm text-muted-foreground">
              This is the resource's first release: there is nothing to compare it with.
            </p>
          }
        >
          {(from) => <Comparison from={from()} to={props.release} />}
        </Show>
      )}
    </Loaded>
  );
}

function Comparison(props: { from: string; to: string }) {
  const [diff, { refetch }] = useLiveQuery(
    () =>
      api.get<ReleaseDiff>(
        `/v1/deployments/releases/${encodeURIComponent(props.from)}/diff?to=${encodeURIComponent(props.to)}`,
      ),
    topics,
  );
  return (
    <>
      <p class="mb-2 text-sm text-muted-foreground">
        From <code class="text-xs">{shortRelease(props.from)}</code> to{" "}
        <code class="text-xs">{shortRelease(props.to)}</code>.
      </p>
      <Loaded resource={diff} subject="the comparison" onRetry={refetch}>
        {(diff) => (
          <Show
            when={!same(diff())}
            fallback={
              <EmptyState
                icon={<GitCompare class="h-5 w-5" />}
                title="Nothing changed"
                description="This release runs the same workload as the one before it."
              />
            }
          >
            <Show when={diff().processes.length > 0}>
              <h3 class="text-xs font-medium uppercase tracking-wide text-muted-foreground">
                Processes
              </h3>
              <ul class="text-sm">
                <For each={diff().processes}>
                  {(p) => (
                    <ChangeLine change={p}>
                      <ul class="ml-6 text-muted-foreground">
                        <Show when={p.image}>
                          {(i) => (
                            <li>
                              Image <code class="text-xs">{image(i().from)}</code> →{" "}
                              <code class="text-xs">{image(i().to)}</code>
                            </li>
                          )}
                        </Show>
                        <For each={p.env ?? []}>
                          {(v) => (
                            <li>
                              Variable <code class="text-xs">{v.name}</code>{" "}
                              {CHANGE[v.change].label.toLowerCase()}
                            </li>
                          )}
                        </For>
                        <Show when={(p.fields ?? []).length > 0}>
                          <li>Also changed: {(p.fields ?? []).join(", ")}</li>
                        </Show>
                      </ul>
                    </ChangeLine>
                  )}
                </For>
              </ul>
            </Show>
            <Changes title="Routes" items={diff().routes} />
            <Changes title="Volumes" items={diff().volumes} />
            <Changes title="Jobs" items={diff().jobs} />
          </Show>
        )}
      </Loaded>
    </>
  );
}
