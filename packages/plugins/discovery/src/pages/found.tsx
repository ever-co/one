import {
  A,
  asOf,
  can,
  foundHeadersFor,
  installedPlugins,
  liveStatus,
  me,
  useBreadcrumb,
  useLiveQuery,
  useNavigate,
  useParams,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  buttonVariants,
  cn,
  EmptyState,
  Loaded,
  PageHeader,
  Switch,
  TabPanel,
  Tabs,
  toast,
} from "@ever-one/ui";
import RefreshCw from "lucide-solid/icons/refresh-cw";
import ScanSearch from "lucide-solid/icons/scan-search";
import {
  createEffect,
  createMemo,
  createResource,
  createSignal,
  ErrorBoundary,
  For,
  onCleanup,
  Show,
} from "solid-js";
import { AdoptedList } from "../adopted";
import { discovery, MAX_PAGES, members, scanProblem } from "../api";
import { FoundList, OnlineChip } from "../found-list";
import { PlaceHistory } from "../history";
import { ItemPanel } from "../item-panel";
import { PlaceMapView } from "../map-view";
import {
  adoptable,
  type Item,
  type Kind,
  lastScanWords,
  list,
  type Place,
  placeAttention,
  placeHref,
  placeWord,
  record,
  type SourcesAnswer,
  text,
} from "../model";
import { Words } from "../parts";
import { AdoptFlow } from "../plan-sheet";
import { foundPlace } from "../regions";

/** The places of the sources answer that are well formed (a kind and an id). */
function places(answer: SourcesAnswer): Place[] {
  return list(answer.sources).filter(
    (p): p is Place =>
      p !== null &&
      typeof p === "object" &&
      typeof (p as Place).kind === "string" &&
      typeof (p as Place).id === "string",
  );
}

/** The most rows one list reads (`MAX_PAGES` pages of 500). */
const MAX_ROWS = MAX_PAGES * 500;

const SCAN_REASON = "Scanning needs the discovery:scan permission. Ask a team admin for it.";

/** The tabs of a place, in order; each but the first is a `?tab=` of its own. */
const TABS = ["found", "map", "adopted", "history"];
const ADOPT_REASON =
  "Adopting and releasing need the discovery:adopt permission. Ask a team admin for it.";

/** The places to pick from, by source kind, each with its state and last scan. */
function PlacePicker(props: { answer: SourcesAnswer; current: Place; now: number }) {
  const kinds = () => {
    const titles = new Map<string, string>();
    for (const place of places(props.answer)) {
      titles.set(place.kind, text(place.title ?? place.kind));
    }
    return [...titles.entries()];
  };
  return (
    <nav aria-label="Places" class="mb-6 space-y-3">
      <For each={kinds()}>
        {([kind, title]) => (
          <div>
            <h2 class="mb-1.5 text-xs font-medium tracking-wide text-subtle-foreground uppercase">
              {title}
            </h2>
            <ul class="grid gap-2 sm:grid-cols-2 xl:grid-cols-3">
              <For each={places(props.answer).filter((p) => p.kind === kind)}>
                {(place) => {
                  const current = () =>
                    place.kind === props.current.kind && place.id === props.current.id;
                  return (
                    <li>
                      <A
                        href={placeHref(place)}
                        aria-current={current() ? "page" : undefined}
                        class={cn(
                          "block rounded-lg border bg-card px-3 py-2.5 text-sm transition-colors hover:border-primary/40 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none",
                          current() ? "border-primary ring-1 ring-primary/30" : "border-border",
                        )}
                      >
                        <span class="flex items-center justify-between gap-2">
                          <span class="truncate font-medium">
                            <Words value={place.name} />
                          </span>
                          <OnlineChip online={place.online} />
                        </span>
                        <span class="mt-1 block text-xs text-muted-foreground">
                          {lastScanWords(place.last_scan, props.now)}
                        </span>
                      </A>
                    </li>
                  );
                }}
              </For>
            </ul>
          </div>
        )}
      </For>
    </nav>
  );
}

/** "Live updates are paused" while the stream is down: what is shown is as of the last update. */
function Freshness() {
  return (
    <Show when={liveStatus() === "offline"}>
      <p class="mb-4 text-xs text-muted-foreground" aria-live="polite">
        Live updates are paused. Showing what was found as of{" "}
        {asOf()?.toLocaleTimeString() ?? "the page's last load"}.
      </p>
    </Show>
  );
}

/** The place's found items and adoptions, with the controls that act on them. */
function PlaceView(props: { answer: SourcesAnswer; place: Place; topics: () => string[] }) {
  const [searchParams, setSearchParams] = useSearchParams<{ tab?: string }>();
  const tab = () =>
    searchParams.tab && TABS.includes(searchParams.tab) && searchParams.tab !== "found"
      ? searchParams.tab
      : "found";
  const [showGone, setShowGone] = createSignal(false);
  // The place's identity only: a re-read of the places list is not a new query.
  const ref = createMemo(() => ({ kind: props.place.kind, id: props.place.id }), undefined, {
    equals: (a, b) => a.kind === b.kind && a.id === b.id,
  });
  const [items, { refetch: refetchItems }] = useLiveQuery(
    () => discovery.items(ref(), showGone()),
    props.topics,
  );
  const [adoptions, { refetch: refetchAdoptions }] = useLiveQuery(
    () => discovery.adoptions(),
    props.topics,
  );
  const [team] = createResource(members);
  const [selected, setSelected] = createSignal<Set<string>>(new Set());
  const [open, setOpen] = createSignal<Item | null>(null);
  const [adopting, setAdopting] = createSignal<string[] | null>(null);
  const [scanning, setScanning] = createSignal(false);
  const [scanError, setScanError] = createSignal<string | null>(null);
  const [now, setNow] = createSignal(Date.now());
  // "scanned 3 minutes ago" keeps true while the page is open.
  const tick = setInterval(() => setNow(Date.now()), 30_000);
  onCleanup(() => clearInterval(tick));
  const canScan = () => can("discovery:scan");
  const canAdopt = () => can("discovery:adopt");
  const kinds = () => list(props.answer.kinds) as Kind[];
  const foundRows = () => items.latest?.rows ?? [];
  const adoptionRows = () => adoptions.latest?.rows ?? [];

  // What can no longer be adopted (adopted meanwhile, gone) is unticked when the list is read again.
  createEffect(() => {
    const current = items.latest?.rows;
    if (!current) return;
    const still = new Set(
      [...selected()].filter((id) => current.some((i) => i.id === id && adoptable(i, kinds()))),
    );
    if (still.size !== selected().size) setSelected(still);
  });
  // The panel follows the item when the list is read again (its facts may have changed).
  createEffect(() => {
    const shown = open();
    const current = items.latest?.rows;
    if (!shown || !current) return;
    const fresh = current.find((i) => i.id === shown.id);
    if (fresh && fresh !== shown) setOpen(fresh);
  });

  const toggle = (id: string, on: boolean) => {
    const next = new Set(selected());
    if (on) next.add(id);
    else next.delete(id);
    setSelected(next);
  };

  const scan = async () => {
    setScanning(true);
    setScanError(null);
    try {
      const done = await discovery.scan(ref());
      setNow(Date.now());
      toast("Scanned", {
        tone: "success",
        description: lastScanWords(done, Date.now()).replace(/^scanned just now, /, ""),
      });
      refetchItems();
    } catch (e) {
      setScanError(scanProblem(e));
    } finally {
      setScanning(false);
    }
  };

  const adopted = (id: string[] | null) => setAdopting(id);
  const word = () => placeWord(props.place.kind);
  // Account servers use the accounts plugin's own action. Provider snapshots are inventory only.
  const showAdopt = () => word() !== "account";

  return (
    <>
      <PageHeader
        title={`Found on ${text(props.place.name)}`}
        description={
          word() === "account"
            ? "Resources in this account, grouped by type. Scanning only reads the provider’s inventory."
            : `What runs on this ${word()}, grouped by what each thing is for. A scan only reads: nothing is created, changed or restarted.`
        }
        icon={<ScanSearch class="h-4 w-4" />}
        actions={
          <div class="flex flex-col items-end gap-1">
            <Button
              variant="secondary"
              disabled={!canScan()}
              loading={scanning()}
              onClick={() => void scan()}
            >
              <RefreshCw class="h-4 w-4" /> Scan now
            </Button>
            <Show when={!canScan()}>
              <span class="max-w-60 text-right text-xs text-muted-foreground">{SCAN_REASON}</span>
            </Show>
          </div>
        }
      />
      {/* Other plugins' cards for this place (an account's state and controls, spec 081 §11). */}
      <For each={foundHeadersFor(installedPlugins(), props.place.kind, can)}>
        {(header) => (
          <ErrorBoundary fallback={null}>
            <header.component place={foundPlace(props.place)} />
          </ErrorBoundary>
        )}
      </For>
      <PlacePicker answer={props.answer} current={props.place} now={now()} />
      <Show when={scanError()}>
        {(text) => (
          <Alert tone="warning" class="mb-4" title="Not scanned">
            {text()}
          </Alert>
        )}
      </Show>
      <Show when={placeAttention(props.place.last_scan)}>
        {(attention) => (
          <Alert tone="warning" class="mb-4" title="Every scan stays partial">
            The agent may not open {attention().socket}, so it reads no container on this {word()},
            and nothing it found there before is taken as gone. Give the agent's user access to that
            socket (for example, add it to the group that owns the socket), restart the agent, then
            scan again.
          </Alert>
        )}
      </Show>
      <Show when={showAdopt() && !canAdopt()}>
        <Alert tone="info" class="mb-4" title="Read only">
          You can see everything that was found. {ADOPT_REASON}
        </Alert>
      </Show>
      <Freshness />
      <Tabs
        value={tab()}
        onChange={(value) =>
          setSearchParams({ tab: TABS.includes(value) && value !== "found" ? value : undefined })
        }
        tabs={[
          { value: "found", label: "Found" },
          { value: "map", label: "Map" },
          {
            value: "adopted",
            label: `Adopted${adoptions.latest ? ` (${adoptions.latest.rows.length}${adoptions.latest.truncated ? "+" : ""})` : ""}`,
          },
          { value: "history", label: "History" },
        ]}
      >
        <TabPanel value="found" class="mt-4">
          <div class="mb-4 flex flex-wrap items-center justify-between gap-3">
            <Switch checked={showGone()} onChange={setShowGone} label="Show gone" />
            <Show when={showAdopt()}>
              <div class="flex items-center gap-3">
                <Show when={!canAdopt()}>
                  <span class="text-xs text-muted-foreground">Adopting needs discovery:adopt</span>
                </Show>
                <Button
                  disabled={!canAdopt() || selected().size === 0}
                  onClick={() => adopted([...selected()])}
                >
                  Adopt{selected().size > 0 ? ` (${selected().size})` : ""}
                </Button>
              </div>
            </Show>
          </div>
          <Loaded resource={items} subject="what was found" onRetry={refetchItems}>
            {(found) => (
              <Show
                when={found().rows.length > 0}
                fallback={
                  <EmptyState
                    icon={<ScanSearch class="h-5 w-5" />}
                    title={props.place.last_scan ? "Nothing found" : "Not scanned yet"}
                    description={
                      props.place.last_scan
                        ? `The last scan found nothing on this ${word()} that it can read.`
                        : `Scan it to see what runs there. The scan only reads; nothing on the ${word()} changes.`
                    }
                    action={
                      <Button
                        disabled={!canScan()}
                        loading={scanning()}
                        onClick={() => void scan()}
                      >
                        Scan now
                      </Button>
                    }
                    docs={{ page: "platform/discovery" }}
                  />
                }
              >
                <Show when={found().truncated}>
                  <Alert
                    tone="warning"
                    class="mb-4"
                    title={`Showing the first ${MAX_ROWS.toLocaleString("en")}`}
                  >
                    This place lists more than that.{" "}
                    {showGone()
                      ? "Turn off Show gone to narrow the list."
                      : "What is not shown is not counted in the groups."}
                  </Alert>
                </Show>
                <FoundList
                  place={foundPlace(props.place)}
                  items={found().rows}
                  kinds={kinds()}
                  adoptions={adoptionRows()}
                  selected={selected()}
                  onToggle={toggle}
                  canAdopt={canAdopt()}
                  adoptReason={ADOPT_REASON}
                  onOpen={setOpen}
                />
              </Show>
            )}
          </Loaded>
        </TabPanel>
        <TabPanel value="map" class="mt-4">
          <Loaded resource={items} subject="what was found" onRetry={refetchItems}>
            {(found) => <PlaceMapView items={found().rows} kinds={kinds()} onOpen={setOpen} />}
          </Loaded>
        </TabPanel>
        <TabPanel value="history" class="mt-4">
          <PlaceHistory place={ref()} topics={props.topics} members={team() ?? []} />
        </TabPanel>
        <TabPanel value="adopted" class="mt-4">
          <Loaded resource={adoptions} subject="adoptions" onRetry={refetchAdoptions}>
            {(all) => (
              <>
                <Show when={all().truncated}>
                  <Alert
                    tone="warning"
                    class="mb-4"
                    title={`Showing the first ${MAX_ROWS.toLocaleString("en")}`}
                  >
                    The team has more adoptions than one list reads.
                  </Alert>
                </Show>
                <AdoptedList
                  adoptions={all().rows}
                  places={places(props.answer)}
                  kinds={kinds()}
                  members={team() ?? []}
                  canAdopt={canAdopt()}
                  adoptReason={ADOPT_REASON}
                  onReleased={() => {
                    refetchAdoptions();
                    refetchItems();
                  }}
                />
              </>
            )}
          </Loaded>
        </TabPanel>
      </Tabs>
      <Show when={open()}>
        {(item) => (
          <ItemPanel
            item={item()}
            place={foundPlace(props.place)}
            items={foundRows()}
            kinds={kinds()}
            adoptions={adoptionRows()}
            topics={props.topics}
            canAdopt={canAdopt()}
            adoptReason={ADOPT_REASON}
            onOpen={setOpen}
            onAdopt={(i) => {
              setOpen(null);
              adopted([i.id]);
            }}
            onClose={() => setOpen(null)}
          />
        )}
      </Show>
      <Show when={adopting()} keyed>
        {(ids) => (
          <AdoptFlow
            ids={ids}
            items={foundRows()}
            kinds={kinds()}
            placeKind={props.place.kind}
            onDone={(done) => {
              setAdopting(null);
              if (done) {
                setSelected(new Set<string>());
                refetchItems();
                refetchAdoptions();
              }
            }}
          />
        )}
      </Show>
    </>
  );
}

// ── /discovery and /discovery/:kind/:id ─────────────────────────────────────

/** A route parameter as the place's id: the router hands it percent-encoded, as in the address. */
export function decodeParam(value: string | undefined): string | undefined {
  if (value === undefined) return undefined;
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

/** The last line of defence: one place whose data no guard expected never blanks the page. */
function CouldNotDraw(props: { onRetry: () => void }) {
  return (
    <EmptyState
      icon={<ScanSearch class="h-5 w-5" />}
      title="Could not draw this place"
      description="Something it reported could not be shown. The other places are not affected."
      action={
        <Button variant="secondary" onClick={() => props.onRetry()}>
          Try again
        </Button>
      }
    />
  );
}

/**
 * Found on a place (spec 080 decision 28): what a scan found there, in groups, and adopting it
 * in place. `/discovery` opens the first place; a place's own address is `/discovery/<kind>/<id>`.
 */
export default function FoundPage() {
  const params = useParams<{ kind?: string; id?: string }>();
  const navigate = useNavigate();
  const topics = () => (me() ? [`discovery:${me()?.workspace.id}`] : []);
  const [sources, { refetch }] = useLiveQuery(() => discovery.sources(), topics);
  const place = createMemo(() => {
    const all = sources.latest ? places(sources.latest) : [];
    const kind = decodeParam(params.kind);
    const id = decodeParam(params.id);
    if (kind && id) return all.find((p) => p.kind === kind && p.id === id) ?? null;
    return all[0] ?? null;
  });
  const placeKey = () => {
    const p = place();
    return p ? `${p.kind}:${p.id}` : null;
  };
  useBreadcrumb(() =>
    params.id && place() ? [{ label: text(place()?.name) || (decodeParam(params.id) ?? "") }] : [],
  );

  return (
    <Loaded resource={sources} subject="discovered places" onRetry={refetch} problemLevel={1}>
      {(answer) => (
        <>
          <Show when={list(answer().unavailable).length > 0}>
            <Alert tone="warning" class="mb-4" title="Some places could not be listed">
              {list(answer().unavailable)
                .map((u) => {
                  const kind = record(u).kind;
                  const known = list(answer().source_kinds).find((k) => record(k).kind === kind);
                  return text(record(known).title) || text(kind);
                })
                .join(", ")}{" "}
              did not answer. Their places show again once they do.
            </Alert>
          </Show>
          <Show
            when={place()}
            fallback={
              <Show
                when={places(answer()).length === 0}
                fallback={
                  <EmptyState
                    level={1}
                    icon={<ScanSearch class="h-5 w-5" />}
                    title="Place not found"
                    description="It may have been removed, or it belongs to another team."
                    action={
                      <Button variant="secondary" onClick={() => navigate("/discovery")}>
                        All places
                      </Button>
                    }
                  />
                }
              >
                <PageHeader
                  title="Discovered"
                  description="What already runs on your servers, and adopting it where it runs."
                  icon={<ScanSearch class="h-4 w-4" />}
                />
                <EmptyState
                  icon={<ScanSearch class="h-5 w-5" />}
                  title="No place to look at yet"
                  description="Three steps: connect a server, see what runs on it, adopt what is yours. Connect a server with the Ever One agent first; it is scanned as soon as its agent links, and nothing on it changes."
                  action={
                    <A href="/infrastructure/servers" class={buttonVariants({})}>
                      Connect a server
                    </A>
                  }
                  docs={{ page: "platform/discovery" }}
                />
              </Show>
            }
          >
            {/* Keyed by the place's identity: a new place starts afresh, a re-read keeps state. */}
            <Show when={placeKey()} keyed>
              {(_key) => (
                <ErrorBoundary
                  fallback={(_error, reset) => (
                    <CouldNotDraw
                      onRetry={() => {
                        reset();
                        refetch();
                      }}
                    />
                  )}
                >
                  <PlaceView answer={answer()} place={place() as Place} topics={topics} />
                </ErrorBoundary>
              )}
            </Show>
          </Show>
        </>
      )}
    </Loaded>
  );
}
