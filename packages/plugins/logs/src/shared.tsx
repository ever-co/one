import {
  createFeed,
  type LiveEvent,
  liveStatus,
  subscribe,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Badge,
  type BadgeTone,
  Button,
  Card,
  CardContent,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loading,
  LoadMore,
  NativeSelect,
  ProblemState,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import ScrollText from "lucide-solid/icons/scroll-text";
import { createEffect, createSignal, For, type JSX, on, onCleanup, Show } from "solid-js";

// ── API shapes ──────────────────────────────────────────────────────────────

type Level = "debug" | "info" | "warn" | "error";

/**
 * How a request was served below its normal path: `safe-template`, `claims-stripped`,
 * `heal-fallback`, `skeleton`, `offline-agent`, or a newer kind, shown as sent. `detail` is there
 * only where the platform keeps message bodies (R79).
 */
interface Degradation {
  kind: string;
  detail?: string;
}

interface LogEntry {
  id?: string;
  requestId: string;
  route: string;
  tier: string;
  cacheHit: boolean;
  provenance: { model?: string; version?: string; seed?: unknown; dataVersion?: string };
  timestamp: string;
  level: Level;
  source: string;
  deploymentId?: string;
  env?: string;
  message?: string;
  /** Absent on a clean entry. */
  degradation?: Degradation[];
  /** The project's slug; on team-wide lists only. */
  project?: string;
}

export interface ProjectRef {
  id: string;
  slug: string;
}

// ── filters ─────────────────────────────────────────────────────────────────

export interface Filters {
  level: string;
  source: string;
  deployment: string;
  range: string;
  since: string;
  until: string;
  /** `true`: degraded entries only; `false`: clean ones only; empty: both. */
  degraded: string;
}

const LEVELS: { value: Level; label: string; tone: BadgeTone }[] = [
  { value: "debug", label: "Debug", tone: "neutral" },
  { value: "info", label: "Info", tone: "info" },
  { value: "warn", label: "Warn", tone: "warning" },
  { value: "error", label: "Error", tone: "danger" },
];

const SOURCES = ["request", "build", "runtime", "console", "system"];

const RANGES: { value: string; label: string; ms?: number }[] = [
  { value: "", label: "Any time" },
  { value: "15m", label: "Last 15 minutes", ms: 15 * 60_000 },
  { value: "1h", label: "Last hour", ms: 3_600_000 },
  { value: "24h", label: "Last 24 hours", ms: 86_400_000 },
  { value: "7d", label: "Last 7 days", ms: 7 * 86_400_000 },
  { value: "custom", label: "Custom range" },
];

export function useFilters(): [() => Filters, (patch: Partial<Filters>) => void] {
  const [params, setParams] = useSearchParams();
  const read = (key: keyof Filters) => {
    const value = params[key];
    return typeof value === "string" ? value : "";
  };
  const filters = (): Filters => ({
    level: read("level"),
    source: read("source"),
    deployment: read("deployment"),
    range: read("range"),
    since: read("since"),
    until: read("until"),
    degraded: read("degraded"),
  });
  const update = (patch: Partial<Filters>) =>
    setParams(
      Object.fromEntries(Object.entries(patch).map(([key, value]) => [key, value || undefined])),
    );
  return [filters, update];
}

function query(params: Record<string, string | null | undefined>): string {
  const q = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) if (value) q.set(key, value);
  return q.toString();
}

function logsUrl(filters: Filters, project: string | undefined, cursor: string | null): string {
  const preset = RANGES.find((r) => r.value === filters.range)?.ms;
  const since =
    filters.range === "custom"
      ? filters.since
      : preset
        ? new Date(Date.now() - preset).toISOString()
        : "";
  return `/v1/logs?${query({
    project,
    deployment: filters.deployment,
    level: filters.level,
    source: filters.source,
    since,
    until: filters.range === "custom" ? filters.until : "",
    degraded: filters.degraded,
    limit: "100",
    cursor,
  })}`;
}

const rank = (level: string) => LEVELS.findIndex((l) => l.value === level);

const isDegraded = (entry: LogEntry) => (entry.degradation?.length ?? 0) > 0;

/** Whether a tailed entry belongs in the list the filters describe. */
function matches(entry: LogEntry, filters: Filters): boolean {
  if (filters.level && rank(entry.level) < rank(filters.level)) return false;
  if (filters.source && entry.source !== filters.source) return false;
  if (filters.deployment && entry.deploymentId !== filters.deployment) return false;
  if (filters.degraded && isDegraded(entry) !== (filters.degraded === "true")) return false;
  return true;
}

const entryKey = (e: LogEntry) =>
  e.id ?? `${e.timestamp}|${e.requestId}|${e.source}|${e.message ?? ""}`;

const filtered = (f: Filters) =>
  Boolean(f.level || f.source || f.deployment || f.range || f.degraded);

/** What to try when the filters match nothing. */
const widenHint = (f: Filters) =>
  f.degraded
    ? "Widen the time range, lower the level, or set Degraded back to All entries."
    : "Widen the time range or lower the level.";

/** `datetime-local` ⇄ RFC 3339. */
function toLocalInput(iso: string): string {
  const d = new Date(iso);
  if (!iso || Number.isNaN(d.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function fromLocalInput(value: string): string {
  const d = new Date(value);
  return value && !Number.isNaN(d.getTime()) ? d.toISOString() : "";
}

export function FilterBar(props: {
  filters: Filters;
  onChange: (patch: Partial<Filters>) => void;
  children?: JSX.Element;
}) {
  return (
    <Card class="mb-4">
      <CardContent class="pt-5">
        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-5">
          <Field label="Level" for="log-level">
            <NativeSelect
              id="log-level"
              value={props.filters.level}
              onChange={(e) => props.onChange({ level: e.currentTarget.value })}
            >
              <option value="">All levels</option>
              <option value="info">Info and above</option>
              <option value="warn">Warnings and errors</option>
              <option value="error">Errors only</option>
            </NativeSelect>
          </Field>
          <Field label="Source" for="log-source">
            <NativeSelect
              id="log-source"
              value={props.filters.source}
              onChange={(e) => props.onChange({ source: e.currentTarget.value })}
            >
              <option value="">All sources</option>
              <For each={SOURCES}>{(s) => <option value={s}>{s}</option>}</For>
            </NativeSelect>
          </Field>
          <Field label="Deployment" for="log-deployment">
            <Input
              id="log-deployment"
              placeholder="Any deployment"
              autocomplete="off"
              spellcheck={false}
              value={props.filters.deployment}
              onChange={(e) => props.onChange({ deployment: e.currentTarget.value.trim() })}
            />
          </Field>
          <Field label="Time" for="log-range">
            <NativeSelect
              id="log-range"
              value={props.filters.range}
              onChange={(e) => props.onChange({ range: e.currentTarget.value })}
            >
              <For each={RANGES}>{(r) => <option value={r.value}>{r.label}</option>}</For>
            </NativeSelect>
          </Field>
          <Field label="Degraded" for="log-degraded">
            <NativeSelect
              id="log-degraded"
              value={props.filters.degraded}
              onChange={(e) => props.onChange({ degraded: e.currentTarget.value })}
            >
              <option value="">All entries</option>
              <option value="true">Degraded only</option>
              <option value="false">Clean only</option>
            </NativeSelect>
          </Field>
        </div>
        <Show when={props.filters.range === "custom"}>
          <div class="mt-3 grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <Field label="From" for="log-since">
              <Input
                id="log-since"
                type="datetime-local"
                value={toLocalInput(props.filters.since)}
                onChange={(e) => props.onChange({ since: fromLocalInput(e.currentTarget.value) })}
              />
            </Field>
            <Field label="Until" for="log-until">
              <Input
                id="log-until"
                type="datetime-local"
                value={toLocalInput(props.filters.until)}
                onChange={(e) => props.onChange({ until: fromLocalInput(e.currentTarget.value) })}
              />
            </Field>
          </div>
        </Show>
        <div class="mt-4 flex flex-wrap items-center justify-between gap-3">
          <div>{props.children}</div>
          <Show when={filtered(props.filters)}>
            <Button
              size="sm"
              variant="ghost"
              onClick={() =>
                props.onChange({
                  level: "",
                  source: "",
                  deployment: "",
                  range: "",
                  since: "",
                  until: "",
                  degraded: "",
                })
              }
            >
              Clear filters
            </Button>
          </Show>
        </div>
      </CardContent>
    </Card>
  );
}

// ── the table ───────────────────────────────────────────────────────────────

function LevelBadge(props: { level: string }) {
  const view = () => LEVELS[rank(props.level)] ?? { label: props.level, tone: "neutral" as const };
  return <Badge tone={view().tone}>{view().label}</Badge>;
}

const shortId = (id: string) => id.replace(/^dpl_/, "").slice(-8);

/** Each way the entry was degraded: its kind, as sent, and the detail when one was kept. */
function DegradationCell(props: { degradation?: Degradation[] }) {
  return (
    <Show when={props.degradation?.length ? props.degradation : undefined} fallback="—">
      {(list) => (
        <ul class="flex flex-col items-start gap-1">
          <For each={list()}>
            {(d) => (
              <li class="flex flex-col items-start gap-0.5">
                <Badge tone="warning">{d.kind}</Badge>
                <Show when={d.detail}>
                  {(detail) => (
                    <span class="text-xs text-muted-foreground break-words">{detail()}</span>
                  )}
                </Show>
              </li>
            )}
          </For>
        </ul>
      )}
    </Show>
  );
}

export function LogTable(props: {
  project?: string;
  filters: Filters;
  /** The live topic while the tail is on. */
  tailTopic: string | null;
  onFilter: (patch: Partial<Filters>) => void;
}) {
  const feed = createFeed<LogEntry>({
    url: (cursor) => logsUrl(props.filters, props.project, cursor),
    key: entryKey,
  });
  const [received, setReceived] = createSignal(0);

  createEffect(
    on(
      () => props.tailTopic,
      (topic) => {
        setReceived(0);
        if (!topic) return;
        const off = subscribe(topic, (event: LiveEvent) => {
          if (event.type !== "logs.appended") return;
          const entries = (event.data as { entries?: LogEntry[] } | null)?.entries;
          if (!Array.isArray(entries)) {
            void feed.refresh();
            return;
          }
          const fresh = entries
            .filter((e) => matches(e, props.filters))
            .sort((a, b) => Date.parse(b.timestamp) - Date.parse(a.timestamp));
          if (fresh.length === 0) return;
          feed.prepend(fresh);
          setReceived((n) => n + fresh.length);
        });
        onCleanup(off);
      },
    ),
  );

  return (
    <Show
      when={!feed.error()}
      fallback={
        <ProblemState
          error={feed.error()}
          subject="logs"
          onRetry={feed.retry}
          notFound={
            props.project
              ? {
                  title: "Project not found",
                  description: "It may have been deleted, or it belongs to another team.",
                }
              : undefined
          }
        />
      }
    >
      <Show when={props.tailTopic}>
        <p class="mb-3 flex items-center gap-2 text-xs text-muted-foreground" aria-live="polite">
          <span class="relative flex h-2 w-2">
            <span class="absolute inline-flex h-full w-full animate-ping rounded-full bg-success opacity-60" />
            <span class="relative inline-flex h-2 w-2 rounded-full bg-success" />
          </span>
          <Show when={received() > 0} fallback={<span>No live output</span>}>
            <span>
              {received()} new {received() === 1 ? "entry" : "entries"} since the tail started
            </span>
          </Show>
          <Show when={liveStatus() !== "live"}>
            <span>· connecting to the live stream…</span>
          </Show>
        </p>
      </Show>
      <Show when={feed.ready()} fallback={<Loading />}>
        <Show
          when={feed.items().length > 0}
          fallback={
            <EmptyState
              icon={<ScrollText class="h-5 w-5" />}
              title={filtered(props.filters) ? "No logs match these filters" : "No logs yet"}
              description={
                filtered(props.filters)
                  ? widenHint(props.filters)
                  : "Requests, builds and runtime output show up here once something is deployed."
              }
            />
          }
        >
          <Table>
            <THead>
              <tr>
                <Th>Time</Th>
                <Show when={!props.project}>
                  <Th>Project</Th>
                </Show>
                <Th>Level</Th>
                <Th>Source</Th>
                <Th>Route</Th>
                <Th>Tier</Th>
                <Th>Cache</Th>
                <Th>Degraded</Th>
                <Th>Deployment</Th>
                <Th>Message</Th>
              </tr>
            </THead>
            <tbody>
              <For each={feed.items()}>
                {(e) => (
                  <Tr>
                    <Td class="whitespace-nowrap tabular-nums text-muted-foreground">
                      {formatDateTime(e.timestamp)}
                    </Td>
                    <Show when={!props.project}>
                      <Td class="font-medium">{e.project ?? "—"}</Td>
                    </Show>
                    <Td>
                      <LevelBadge level={e.level} />
                    </Td>
                    <Td>{e.source}</Td>
                    <Td>
                      <code class="text-xs">{e.route || "—"}</code>
                    </Td>
                    <Td class="text-muted-foreground">{e.tier || "—"}</Td>
                    <Td>
                      <Badge tone={e.cacheHit ? "success" : "neutral"}>
                        {e.cacheHit ? "Hit" : "Miss"}
                      </Badge>
                    </Td>
                    <Td class="max-w-xs">
                      <DegradationCell degradation={e.degradation} />
                    </Td>
                    <Td>
                      <Show when={e.deploymentId} fallback="—">
                        {(id) => (
                          <button
                            type="button"
                            class="font-mono text-xs text-primary hover:underline"
                            title="Show only this deployment's logs"
                            onClick={() => props.onFilter({ deployment: id() })}
                          >
                            {shortId(id())}
                          </button>
                        )}
                      </Show>
                    </Td>
                    <Td class="max-w-md">
                      <span class="font-mono text-xs break-all" title={`Request ${e.requestId}`}>
                        {e.message ?? "—"}
                      </span>
                    </Td>
                  </Tr>
                )}
              </For>
            </tbody>
          </Table>
          <LoadMore feed={feed} />
        </Show>
      </Show>
    </Show>
  );
}
