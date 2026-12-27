import {
  api,
  can,
  problemMessage,
  type ResourceTabProps,
  useLiveQuery,
  useNavigate,
} from "@ever-one/plugin-sdk";
import { Alert, Button, CodeView, EmptyState, Loaded, Section, Switch, toast } from "@ever-one/ui";
import Hammer from "lucide-solid/icons/hammer";
import { createSignal, Show } from "solid-js";
import { BuildTable, buildTopics, Fact } from "./image-builds";
import {
  type Build,
  type BuildPage,
  buildEnded,
  buildHref,
  type DetectPreview,
  shortCommit,
  strategyLabel,
} from "./model";
import { useClock } from "./shared";

// ── the resource's Build tab (spec 032 / H11) ───────────────────────────────

/** The resource's `build` block, as far as the tab shows it. */
interface BuildSettings {
  strategy?: string;
  dockerfile_path?: string;
  context?: string;
  target?: string;
  platforms?: string[];
}

function settingsOf(spec: Record<string, unknown>): BuildSettings {
  const build = spec.build;
  return build && typeof build === "object" ? (build as BuildSettings) : {};
}

/** A started deploy (`POST /v1/deployments/resources/<id>`). */
interface StartedDeploy {
  deployment: { id: string; status: string };
  queued: boolean;
}

/** What the detector makes of the source, and the Dockerfile a `detect` build writes. */
function Preview(props: { preview: DetectPreview }) {
  const plan = () => props.preview.analysis?.plan ?? {};
  const a = () => props.preview.analysis ?? {};
  return (
    <div class="space-y-3">
      <dl>
        <Fact term="Commit">
          <span class="font-mono">{props.preview.commit.slice(0, 7)}</span>
        </Fact>
        <Fact term="Language">{plan().language ?? "not detected"}</Fact>
        <Show when={a().framework ?? null}>
          {(framework) => <Fact term="Framework">{framework()}</Fact>}
        </Show>
        <Show when={plan().package_manager ?? null}>
          {(pm) => <Fact term="Package manager">{pm()}</Fact>}
        </Show>
        <Show when={plan().build ?? null}>
          {(cmd) => (
            <Fact term="Build command">
              <code class="text-xs">{cmd()}</code>
            </Fact>
          )}
        </Show>
        <Show when={plan().start ?? null}>
          {(cmd) => (
            <Fact term="Start command">
              <code class="text-xs">{cmd()}</code>
            </Fact>
          )}
        </Show>
        <Show when={a().port ?? null}>{(port) => <Fact term="Port">{port()}</Fact>}</Show>
      </dl>
      <Show
        when={props.preview.dockerfile}
        fallback={
          <Alert tone="warning" title="No Dockerfile from this source">
            {props.preview.dockerfile_error ?? "The detector could not write one."}
          </Alert>
        }
      >
        {(text) => <CodeView label="Dockerfile the detect strategy builds" text={text()} />}
      </Show>
    </div>
  );
}

export default function BuildTab(props: ResourceTabProps) {
  const id = () => props.resource.id;
  const navigate = useNavigate();
  const settings = () => settingsOf(props.resource.spec);
  const [builds, { refetch }] = useLiveQuery(
    () => api.get<BuildPage>(`/v1/builds?resource=${encodeURIComponent(id())}`),
    buildTopics,
  );
  const list = () => (builds.error ? [] : (builds()?.builds ?? []));
  const now = useClock(() => list().some((b) => !buildEnded(b)));
  const latest = (): Build | undefined => list()[0];
  const [noCache, setNoCache] = createSignal(false);
  const [starting, setStarting] = createSignal(false);
  const [deploying, setDeploying] = createSignal(false);
  const [preview, setPreview] = createSignal<DetectPreview | null>(null);
  const [detecting, setDetecting] = createSignal(false);
  const [detectError, setDetectError] = createSignal<string | null>(null);

  const detect = async () => {
    setDetecting(true);
    setDetectError(null);
    try {
      setPreview(await api.post<DetectPreview>("/v1/builds/detect", { resource: id() }));
    } catch (error) {
      setPreview(null);
      setDetectError(problemMessage(error));
    } finally {
      setDetecting(false);
    }
  };

  const start = async () => {
    setStarting(true);
    try {
      const body: Record<string, unknown> = { resource: id() };
      if (noCache()) body.no_cache = true;
      const started = await api.post<Build>("/v1/builds", body);
      toast(started.reused_from ? "Build reused" : "Build started", {
        description: started.reused_from
          ? "An identical build already made these images."
          : `${strategyLabel(started.strategy)} at ${shortCommit(started.source)}`,
        tone: "success",
      });
      refetch();
      navigate(buildHref(started.id));
    } catch (error) {
      toast("Could not start the build", { description: problemMessage(error), tone: "danger" });
    } finally {
      setStarting(false);
    }
  };

  const deploy = async (build: Build) => {
    setDeploying(true);
    try {
      const body: Record<string, unknown> = {};
      if (build.source?.commit) body.commit = build.source.commit;
      const started = await api.post<StartedDeploy>(
        `/v1/deployments/resources/${encodeURIComponent(id())}`,
        body,
      );
      toast(started.queued ? "Deploy queued" : "Deploy started", {
        description: `The image of ${shortCommit(build.source)} is reused, not built again.`,
        tone: "success",
      });
      navigate(
        `/projects/${encodeURIComponent(props.project)}/deployments/${encodeURIComponent(started.deployment.id)}`,
      );
    } catch (error) {
      toast("Could not deploy", { description: problemMessage(error), tone: "danger" });
    } finally {
      setDeploying(false);
    }
  };

  return (
    <div class="space-y-6">
      <Section
        title="How it builds"
        description="The resource's build settings; change them in its spec."
        actions={
          <div class="flex flex-wrap items-center gap-2">
            <Button variant="secondary" disabled={detecting()} onClick={() => void detect()}>
              Preview detection
            </Button>
            <Show when={can("builds:create")}>
              <Button disabled={starting()} onClick={() => void start()}>
                <Hammer class="h-4 w-4" /> Build now
              </Button>
            </Show>
          </div>
        }
      >
        <dl>
          <Fact term="Strategy">{strategyLabel(settings().strategy ?? "dockerfile")}</Fact>
          <Show when={(settings().strategy ?? "dockerfile") === "dockerfile"}>
            <Fact term="Dockerfile">
              <span class="font-mono">{settings().dockerfile_path ?? "Dockerfile"}</span>
            </Fact>
          </Show>
          <Show when={settings().target}>{(target) => <Fact term="Stage">{target()}</Fact>}</Show>
          <Fact term="Platforms">{(settings().platforms ?? ["linux/amd64"]).join(", ")}</Fact>
        </dl>
        <Show when={can("builds:create")}>
          <div class="mt-3">
            <Switch
              checked={noCache()}
              onChange={setNoCache}
              label="Build without the cache (and without reusing an identical build)"
            />
          </div>
        </Show>
        <Show when={detectError()}>
          {(why) => (
            <Alert tone="danger" class="mt-3" title="The source could not be read">
              {why()}
            </Alert>
          )}
        </Show>
        <Show when={preview()}>
          {(p) => (
            <div class="mt-4">
              <Preview preview={p()} />
            </div>
          )}
        </Show>
      </Section>
      <Section
        title="Builds"
        description="This resource's image builds, newest first. States update live."
        actions={
          <Show
            when={
              latest()?.status === "succeeded" && can("deployments:create") ? latest() : undefined
            }
          >
            {(b) => (
              <Button variant="secondary" disabled={deploying()} onClick={() => void deploy(b())}>
                Deploy {shortCommit(b().source)}
              </Button>
            )}
          </Show>
        }
      >
        <Loaded resource={builds} subject="builds" onRetry={refetch}>
          {(page) => (
            <Show
              when={page().builds.length > 0}
              fallback={
                <EmptyState
                  level={2}
                  icon={<Hammer class="h-5 w-5" />}
                  title="No builds yet"
                  description="A build makes the resource's image from its source; a deploy starts one too."
                />
              }
            >
              <BuildTable builds={page().builds} now={now()} />
            </Show>
          )}
        </Loaded>
      </Section>
    </div>
  );
}
