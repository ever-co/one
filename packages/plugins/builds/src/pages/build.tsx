import { A, api, can, problemMessage, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Copyable,
  Dialog,
  formatDateTime,
  Loaded,
  PageHeader,
  Section,
  toast,
} from "@ever-one/ui";
import Hammer from "lucide-solid/icons/hammer";
import { createMemo, createSignal, For, Show } from "solid-js";
import { BuildDuration, BuildLog, BuildStatus, buildTopics, Fact } from "../image-builds";
import {
  type Build,
  buildEnded,
  buildHref,
  cancellable,
  imageList,
  refText,
  shortCommit,
  strategyLabel,
  triggerLabel,
} from "../model";
import { useClock } from "../shared";

// ── /builds/:buildId ────────────────────────────────────────────────────────

function CancelDialog(props: { build: Build; onClose: () => void; onCanceled: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const cancel = async () => {
    setBusy(true);
    try {
      await api.post(`/v1/builds/${encodeURIComponent(props.build.id)}/cancel`, {});
      toast("Build canceled", {
        description: "Its builder slot is free again.",
        tone: "success",
      });
      props.onCanceled();
    } catch (error) {
      toast("Could not cancel the build", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title="Cancel this build?"
      description="Only this build stops; a deployment waiting for it fails. An ended build stays as it ended."
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Keep building
          </Button>
          <Button variant="destructive" disabled={busy()} onClick={() => void cancel()}>
            Cancel build
          </Button>
        </>
      }
    />
  );
}

export default function BuildPage() {
  const params = useParams();
  const [build, { refetch }] = useLiveQuery(
    () => api.get<Build>(`/v1/builds/${encodeURIComponent(params.buildId ?? "")}`),
    buildTopics,
  );
  const loaded = () => (build.error ? undefined : build());
  const now = useClock(() => Boolean(loaded() && !buildEnded(loaded() as Build)));
  const [canceling, setCanceling] = createSignal(false);
  const title = createMemo(() => {
    const b = loaded();
    return b ? `Build ${shortCommit(b.source)}` : "Build";
  });

  return (
    <>
      <PageHeader
        docs="platform/builds"
        title={title()}
        description={loaded() ? `${strategyLabel(loaded()?.strategy)} · ${params.buildId}` : ""}
        icon={<Hammer class="h-4 w-4" />}
        actions={
          <Show when={loaded() && cancellable(loaded() as Build) && can("builds:create")}>
            <Button variant="secondary" onClick={() => setCanceling(true)}>
              Cancel build
            </Button>
          </Show>
        }
      />
      <Loaded
        resource={build}
        subject="build"
        onRetry={refetch}
        notFound={{
          title: "Build not found",
          description: "It may belong to another team, or the link is wrong.",
        }}
      >
        {(b) => (
          <div class="space-y-6">
            <Show when={b().error}>
              {(error) => (
                <Alert tone="danger" title="The build failed">
                  <p class="mt-1 whitespace-pre-wrap break-words">{error()}</p>
                </Alert>
              )}
            </Show>
            <div class="grid gap-6 lg:grid-cols-2">
              <Section title="What was built">
                <dl>
                  <Fact term="Status">
                    <BuildStatus status={b().status} />
                  </Fact>
                  <Fact term="Commit">
                    <Show
                      when={b().source?.commit}
                      fallback={<span class="text-muted-foreground">—</span>}
                    >
                      {(sha) => <Copyable value={sha()} label="commit" />}
                    </Show>
                  </Fact>
                  <Show when={refText(b().source)}>
                    {(ref) => <Fact term="Read at">{ref()}</Fact>}
                  </Show>
                  <Fact term="Strategy">{strategyLabel(b().strategy)}</Fact>
                  <Fact term="Platforms">{b().platforms.join(", ") || "—"}</Fact>
                  <Fact term="Started by">{triggerLabel(b().trigger)}</Fact>
                  <Show when={b().reused_from}>
                    {(from) => (
                      <Fact term="Reused from">
                        <A
                          href={buildHref(from())}
                          class="font-mono hover:text-primary hover:underline"
                        >
                          {from()}
                        </A>
                      </Fact>
                    )}
                  </Show>
                  <Show when={b().no_cache}>
                    <Fact term="Cache">Not used (a fresh build)</Fact>
                  </Show>
                </dl>
              </Section>
              <Section title="Where and when">
                <dl>
                  <Fact term="Builder">
                    {b().builder ?? (b().executor ? b().executor : "not placed yet")}
                  </Fact>
                  <Fact term="Queued">{formatDateTime(b().created_at)}</Fact>
                  <Fact term="Started">{formatDateTime(b().started_at)}</Fact>
                  <Fact term="Ended">{formatDateTime(b().ended_at)}</Fact>
                  <Fact term="Duration">
                    <BuildDuration build={b()} now={now()} />
                  </Fact>
                  <Fact term="Time limit">{Math.round(b().timeout_secs / 60)} min</Fact>
                </dl>
              </Section>
            </div>
            <Section
              title="Images"
              description="Pushed by digest to the workspace's registry, one per process."
            >
              <Show
                when={imageList(b().images).length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    {buildEnded(b())
                      ? "This build pushed no image."
                      : "The images show here once the build pushed them."}
                  </p>
                }
              >
                <dl>
                  <For each={imageList(b().images)}>
                    {([process, image]) => (
                      <Fact term={process}>
                        <Copyable value={image} label={`${process} image`} />
                      </Fact>
                    )}
                  </For>
                </dl>
              </Show>
              <Show when={b().signature_ref || b().sbom_summary}>
                <dl class="mt-3">
                  <Show when={b().signature_ref}>
                    {(sig) => (
                      <Fact term="Signature">
                        <Copyable value={sig()} label="signature" />
                      </Fact>
                    )}
                  </Show>
                  <Show when={b().sbom_summary}>
                    {(sbom) => (
                      <Fact term="SBOM">
                        {sbom().packages ?? 0} packages ({sbom().format ?? "spdx-json"})
                      </Fact>
                    )}
                  </Show>
                </dl>
              </Show>
            </Section>
            <Section title="Log" description="Redacted by the builder: no secret's value is kept.">
              <BuildLog build={b().id} ended={buildEnded(b())} />
            </Section>
          </div>
        )}
      </Loaded>
      <Show when={canceling() && loaded()}>
        {(b) => (
          <CancelDialog
            build={b()}
            onClose={() => setCanceling(false)}
            onCanceled={() => {
              setCanceling(false);
              refetch();
            }}
          />
        )}
      </Show>
    </>
  );
}
