import {
  A,
  api,
  can,
  classifyProblem,
  me,
  problemMessage,
  type ResourceTabProps,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  buttonVariants,
  CopyAsCli,
  Copyable,
  EmptyState,
  Field,
  formatDateTime,
  Loading,
  NativeSelect,
  ProblemState,
  Section,
  StatusChip,
  toast,
} from "@ever-one/ui";
import GitBranch from "lucide-solid/icons/git-branch";
import { createResource, createSignal, type JSX, Match, Show, Switch } from "solid-js";
import {
  type Binding,
  bindingHealth,
  byUrgency,
  type Connection,
  connectionStatus,
  type Detected,
  deliveryWords,
  detectedFacts,
  findingTone,
  gitSource,
  hostLabel,
  refWords,
  shortSha,
} from "./model";
import { ImagePanel, UploadPanel } from "./other-sources";
import { type Picked, SourcePicker } from "./picker";

const topics = () => (me() ? [`sources:${me()?.workspace.id}`] : []);

function Fact(props: { term: string; children: JSX.Element }) {
  return (
    <div class="flex items-start justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <dt class="shrink-0 text-muted-foreground">{props.term}</dt>
      <dd class="min-w-0 text-right">{props.children}</dd>
    </div>
  );
}

/** The binding's health and how it learns of commits, checked against the host now. */
function BindingCard(props: { binding: Binding; onCheck: () => void; checking: boolean }) {
  const b = () => props.binding;
  const health = () => bindingHealth(b().health);
  const conn = () => connectionStatus(b().connection.status);
  return (
    <Section
      title="Source"
      description="Where this resource's code comes from, and whether the host still answers."
      actions={
        <Button size="sm" variant="secondary" loading={props.checking} onClick={props.onCheck}>
          Check now
        </Button>
      }
    >
      <div class="mb-3 flex flex-wrap items-center gap-2">
        <StatusChip tone={health().tone} label={health().label} />
        <Show when={b().health_reason}>
          {(why) => <span class="text-sm text-muted-foreground">{why()}</span>}
        </Show>
      </div>
      <dl>
        <Fact term="Repository">
          <span class="font-mono">{b().repo}</span>
        </Fact>
        <Fact term="Follows">{refWords(b().ref)}</Fact>
        <Show when={b().root_dir}>
          {(dir) => (
            <Fact term="Directory">
              <span class="font-mono">{dir()}</span>
            </Fact>
          )}
        </Show>
        <Fact term="Connection">
          <span class="inline-flex flex-wrap items-center justify-end gap-2">
            {b().connection.label || b().connection.id} ({hostLabel(b().connection.host)})
            <StatusChip tone={conn().tone} label={conn().label} />
          </span>
        </Fact>
        <Fact term="Head of the branch">
          <Show when={b().head} fallback={<span class="text-muted-foreground">not read</span>}>
            {(sha) => <Copyable value={sha()} label="head commit" />}
          </Show>
        </Fact>
        <Fact term="Last commit seen">
          <span class="font-mono">{shortSha(b().last_seen_commit)}</span>
          <Show when={b().last_event_at}>
            {(at) => <span class="text-muted-foreground"> · {formatDateTime(at())}</span>}
          </Show>
        </Fact>
        <Fact term="New commits arrive by">
          {deliveryWords(b().delivery)}
          <Show when={b().delivery_reason}>
            {(why) => <p class="text-xs text-muted-foreground">{why()}</p>}
          </Show>
        </Fact>
        <Show when={b().webhook}>
          {(hook) => (
            <Fact term="Webhook">
              {hook().state}
              <Show when={hook().failed_deliveries > 0}>
                <span class="text-destructive">
                  {" "}
                  · {hook().failed_deliveries} failed deliveries
                </span>
              </Show>
            </Fact>
          )}
        </Show>
        <Fact term="Deploys automatically on">
          {b().auto === "off" ? "nothing (manual)" : b().auto}
        </Fact>
      </dl>
      <Show when={b().clone.warning}>
        {(warning) => (
          <Alert tone="warning" class="mt-3" title="Clones are not narrowed to this repository">
            {warning()}
          </Alert>
        )}
      </Show>
    </Section>
  );
}

/**
 * The scan (spec 029 over spec 032's `builds.detect`): what the detector makes of the bound
 * repository at its newest commit — language, framework, commands, port, what it wants attached —
 * and the Dockerfile the `detect` strategy writes from it. Reads the repository as the person;
 * changes nothing.
 */
function ScanCard(props: { resource: string }) {
  const [scanning, setScanning] = createSignal(false);
  const [result, setResult] = createSignal<Detected>();
  const [failure, setFailure] = createSignal<string>();
  const scan = async () => {
    setScanning(true);
    setFailure(undefined);
    try {
      setResult(await api.post<Detected>("/v1/builds/detect", { resource: props.resource }));
    } catch (e) {
      setResult(undefined);
      setFailure(problemMessage(e));
    }
    setScanning(false);
  };
  return (
    <Section
      title="What the repository is"
      description="Scan the repository at its newest commit: the language, framework, commands and port the build would use. Nothing is changed."
      actions={
        <Button size="sm" variant="secondary" loading={scanning()} onClick={() => void scan()}>
          {result() ? "Scan again" : "Scan"}
        </Button>
      }
    >
      <Show when={failure()}>
        {(why) => (
          <Alert tone="danger" title="The scan did not finish">
            {why()}
          </Alert>
        )}
      </Show>
      <Show
        when={result()}
        fallback={
          <Show when={!failure()}>
            <p class="text-sm text-muted-foreground">Not scanned yet.</p>
          </Show>
        }
      >
        {(d) => (
          <div class="space-y-3">
            <dl>
              {detectedFacts(d()).map((f) => (
                <Fact term={f.term}>
                  <span class="font-mono">{f.value}</span>
                </Fact>
              ))}
            </dl>
            <Show when={d().analysis.findings.length > 0}>
              <ul class="space-y-2" aria-label="What the scan found">
                {byUrgency(d().analysis.findings).map((f) => (
                  <li class="flex items-start gap-2 text-sm">
                    <StatusChip tone={findingTone(f.level)} label={f.level} />
                    <span>
                      <span class="font-mono">{f.subject}</span>: {f.fix}
                    </span>
                  </li>
                ))}
              </ul>
            </Show>
            <Show
              when={d().dockerfile}
              fallback={
                <Show when={d().dockerfile_error}>
                  {(why) => (
                    <Alert tone="warning" title="No Dockerfile can be written yet">
                      {why()}
                    </Alert>
                  )}
                </Show>
              }
            >
              {(text) => (
                <details class="rounded-md border border-border">
                  <summary class="cursor-pointer px-3 py-2 text-sm">
                    The Dockerfile the build would write
                  </summary>
                  <pre class="overflow-x-auto border-t border-border p-3 text-xs">{text()}</pre>
                </details>
              )}
            </Show>
          </div>
        )}
      </Show>
    </Section>
  );
}

/**
 * A resource's Source tab (spec 029 / H08): the binding's health when the resource builds from Git,
 * and the picker that sets or changes its repository and branch.
 */
export default function SourceTab(props: ResourceTabProps) {
  const id = () => props.resource.id;
  const [binding, { refetch }] = useLiveQuery(
    () =>
      api
        .get<Binding>(`/v1/sources/resources/${encodeURIComponent(id())}`)
        .catch((e) => (classifyProblem(e) === "not-found" ? null : Promise.reject(e))),
    topics,
  );
  const [connections] = createResource(() =>
    api
      .get<Connection[]>("/v1/sources/connections")
      .then((l) => l.filter((c) => c.status === "ok")),
  );
  const [checking, setChecking] = createSignal(false);
  const [changing, setChanging] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const source = () =>
    props.resource.spec.source as
      | { kind?: string; upload_id?: string; repository?: string; tag?: string }
      | undefined;
  const [mode, setMode] = createSignal<string>(
    source()?.kind === "upload" || source()?.kind === "image" ? (source()?.kind ?? "git") : "git",
  );

  const check = async () => {
    setChecking(true);
    refetch();
    setTimeout(() => setChecking(false), 800);
  };

  const bind = async (picked: Picked) => {
    setBusy(true);
    try {
      await api.patch(`/v1/resources/${encodeURIComponent(id())}`, {
        spec: { ...props.resource.spec, source: gitSource(picked) },
      });
      toast("Source set", {
        tone: "success",
        description: `${picked.repo}, branch ${picked.branch}. The binding is set up in a moment.`,
      });
      setChanging(false);
      props.refetch();
      setTimeout(refetch, 1500);
    } catch (e) {
      toast("Source not set", { tone: "danger", description: problemMessage(e) });
    }
    setBusy(false);
  };

  const picker = (submitLabel: string) => (
    <Show when={connections()} fallback={<Loading />}>
      {(list) => (
        <Show
          when={list().length > 0}
          fallback={
            <EmptyState
              icon={<GitBranch class="h-5 w-5" />}
              title="No Git connection yet"
              description="Connect a Git host in Team settings, then come back to choose this resource's repository."
              action={
                <A href="/settings/git" class={buttonVariants()}>
                  Connect a Git host
                </A>
              }
              docs={{ page: "platform/sources" }}
            />
          }
        >
          <SourcePicker
            connections={list()}
            submitLabel={submitLabel}
            busy={busy()}
            onPick={(p) => void bind(p)}
          />
        </Show>
      )}
    </Show>
  );

  return (
    <Show
      when={!binding.error}
      fallback={<ProblemState error={binding.error} subject="the source" onRetry={refetch} />}
    >
      <Show
        when={binding.state !== "unresolved" && !(binding.loading && binding() === undefined)}
        fallback={<Loading />}
      >
        <Show
          when={binding()}
          fallback={
            <Section
              title="Where the code comes from"
              description={
                source()?.kind === "git"
                  ? "The source is set; its binding is being set up. This page updates when it is ready."
                  : source()?.kind === "upload"
                    ? `This resource builds from an uploaded folder (${source()?.upload_id ?? ""}). Upload a newer one, or choose another source.`
                    : source()?.kind === "image"
                      ? `This resource runs ${source()?.repository ?? "an image"}${source()?.tag ? `:${source()?.tag}` : ""}. Choose another image or source.`
                      : "Build from a Git repository (and redeploy on every push), from an uploaded folder, or run a container image."
              }
            >
              <Show
                when={can("resources:write")}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    Your role cannot change this resource.
                  </p>
                }
              >
                <div class="space-y-4">
                  <Field label="Source" for="source-mode">
                    <NativeSelect
                      id="source-mode"
                      value={mode()}
                      onChange={(e) => setMode(e.currentTarget.value)}
                    >
                      <option value="git">A Git repository</option>
                      <option value="upload">An uploaded folder</option>
                      <option value="image">A container image</option>
                    </NativeSelect>
                  </Field>
                  <Switch>
                    <Match when={mode() === "git"}>{picker("Use this source")}</Match>
                    <Match when={mode() === "upload"}>
                      <UploadPanel
                        resource={id()}
                        spec={props.resource.spec}
                        onDone={() => props.refetch()}
                      />
                    </Match>
                    <Match when={mode() === "image"}>
                      <ImagePanel
                        resource={id()}
                        spec={props.resource.spec}
                        onDone={() => props.refetch()}
                      />
                    </Match>
                  </Switch>
                </div>
              </Show>
            </Section>
          }
        >
          {(b) => (
            <>
              <BindingCard binding={b()} onCheck={() => void check()} checking={checking()} />
              <Show when={can("builds:read")}>
                <ScanCard resource={id()} />
              </Show>
              <Show when={can("resources:write")}>
                <Show
                  when={changing()}
                  fallback={
                    <Button variant="secondary" onClick={() => setChanging(true)}>
                      Change the repository or branch
                    </Button>
                  }
                >
                  <Section title="Change the source">{picker("Use this source")}</Section>
                </Show>
              </Show>
              <CopyAsCli class="mt-4" command={`ever-one sources check ${id()}`} />
            </>
          )}
        </Show>
      </Show>
    </Show>
  );
}
