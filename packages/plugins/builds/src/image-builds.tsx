import { A, api, me } from "@ever-one/plugin-sdk";
import { formatDateTime, StatusChip, Table, Td, THead, Th, Tr } from "@ever-one/ui";
import { createEffect, createSignal, For, type JSX, onCleanup, Show } from "solid-js";
import {
  appendLog,
  type Build,
  buildDurationMs,
  buildEnded,
  buildHref,
  formatDuration,
  type LogLine,
  type LogPage,
  lastSeq,
  refText,
  shortCommit,
  strategyLabel,
} from "./model";

// ── image builds (spec 032 / H11): what the build page, the Build tab and /builds share ─────────

/** The live topic a workspace's build events go to (`build.queued`, `build.succeeded`, …). */
export const buildTopics = () => (me() ? [`builds:${me()?.workspace.id}`] : []);

/** A build's status in the console's one status vocabulary. */
export function BuildStatus(props: { status: string }) {
  return <StatusChip domain="build" state={props.status} />;
}

/** One fact of a build: a term and what it is. */
export function Fact(props: { term: string; children: JSX.Element }) {
  return (
    <div class="flex items-start justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <dt class="shrink-0 text-muted-foreground">{props.term}</dt>
      <dd class="min-w-0 text-right break-all">{props.children}</dd>
    </div>
  );
}

/** How long it ran, `so far` while it runs. */
export function BuildDuration(props: { build: Build; now: number }) {
  return (
    <span class="tabular-nums">
      {formatDuration(buildDurationMs(props.build, props.now))}
      <Show when={!buildEnded(props.build) && props.build.started_at}>
        <span class="text-muted-foreground"> so far</span>
      </Show>
    </span>
  );
}

/** Builds, newest first: each opens its own page. `resource` shows the resource's id column. */
export function BuildTable(props: { builds: Build[]; now: number; resource?: boolean }) {
  return (
    <Table>
      <THead>
        <tr>
          <Th>Build</Th>
          <Show when={props.resource}>
            <Th>Resource</Th>
          </Show>
          <Th>Status</Th>
          <Th>Strategy</Th>
          <Th>Duration</Th>
          <Th align="right">Started</Th>
        </tr>
      </THead>
      <tbody>
        <For each={props.builds}>
          {(build) => (
            <Tr>
              <Td>
                <A
                  href={buildHref(build.id)}
                  class="font-mono font-medium hover:text-primary hover:underline"
                >
                  {shortCommit(build.source)}
                </A>
                <Show when={refText(build.source)}>
                  {(ref) => <span class="text-muted-foreground"> · {ref()}</span>}
                </Show>
                <Show when={build.reused_from}>
                  <span class="block text-xs text-muted-foreground">Reused, not built again</span>
                </Show>
              </Td>
              <Show when={props.resource}>
                <Td>
                  <code class="text-xs text-muted-foreground">{build.resource_id}</code>
                </Td>
              </Show>
              <Td>
                <BuildStatus status={build.status} />
              </Td>
              <Td class="text-muted-foreground">{strategyLabel(build.strategy)}</Td>
              <Td>
                <BuildDuration build={build} now={props.now} />
              </Td>
              <Td align="right" class="text-muted-foreground">
                {formatDateTime(build.created_at)}
              </Td>
            </Tr>
          )}
        </For>
      </tbody>
    </Table>
  );
}

/** How often a running build's log is read again. */
const FOLLOW_MS = 2_000;
/** The most lines one read asks for. */
const PAGE_LINES = 1_000;

/**
 * A build's log, redacted by the builder, read as it comes: each read asks for the lines after the
 * last one held, again every two seconds while the build runs, and once more after it ended.
 */
export function BuildLog(props: { build: string; ended: boolean }) {
  const [lines, setLines] = createSignal<LogLine[]>([]);
  const [failed, setFailed] = createSignal(false);
  const [dropped, setDropped] = createSignal(0);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let stopped = false;
  let reading = false;
  // A read asked while one is in flight (the build just ended): it runs when that one is done.
  let again = false;

  const read = async (): Promise<void> => {
    if (stopped) return;
    if (reading) {
      again = true;
      return;
    }
    reading = true;
    try {
      for (;;) {
        const page = await api.get<LogPage>(
          `/v1/builds/${encodeURIComponent(props.build)}/logs?after=${lastSeq(lines())}&limit=${PAGE_LINES}`,
        );
        if (stopped) return;
        setFailed(false);
        setDropped(page.dropped ?? 0);
        setLines((held) => appendLog(held, page));
        if (page.lines.length < PAGE_LINES) break;
      }
    } catch {
      setFailed(true);
    } finally {
      reading = false;
    }
    if (again && !stopped) {
      again = false;
      await read();
    }
  };

  createEffect(() => {
    const ended = props.ended;
    clearTimeout(timer);
    const tick = async () => {
      await read();
      if (!ended && !stopped) timer = setTimeout(tick, FOLLOW_MS);
    };
    void tick();
  });
  onCleanup(() => {
    stopped = true;
    clearTimeout(timer);
  });

  return (
    <div>
      <Show when={failed()}>
        <p class="mb-2 text-sm text-destructive">
          The log could not be read just now; it is read again shortly.
        </p>
      </Show>
      <Show
        when={lines().length > 0}
        fallback={
          <p class="rounded-lg border border-dashed border-border px-3 py-4 text-sm text-muted-foreground">
            {props.ended
              ? "This build wrote no log."
              : "The log shows here as the build writes it."}
          </p>
        }
      >
        <pre
          role="log"
          aria-label="Build log"
          class="max-h-[60vh] overflow-auto rounded-lg bg-surface-secondary p-3 font-mono text-xs leading-relaxed whitespace-pre-wrap break-all"
        >
          <For each={lines()}>
            {(l) => (
              <span class={l.part === "marker" ? "block italic text-muted-foreground" : "block"}>
                {l.line}
              </span>
            )}
          </For>
        </pre>
        <Show when={dropped() > 0}>
          <p class="mt-1 text-xs text-muted-foreground">
            {dropped()} lines in the middle were not kept: a log keeps its first 5,000 lines and its
            last 45,000.
          </p>
        </Show>
      </Show>
    </div>
  );
}
