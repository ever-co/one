/**
 * The page of an adopted thing (spec 080 decisions 22–23): a tab on the resource page of every
 * `adopted` resource. What the scan found about it (state, facts, links, notes), its history, and
 * the verbs its adoption recorded as buttons: `status` and `logs` read; `start`, `stop`, `restart`
 * and `reload` change what runs, so they ask first and are sent with a name of their own
 * (`Idempotency-Key`), and they need `discovery:operate`. Only what its place says it carries out
 * now is a button; what it does not is listed with the place's own words for what would allow it,
 * and a place that will not act on it at all says why, with one reading action, "Check again" (its
 * status), which asks the place again and clears the refusal when the place now finds it.
 */
import {
  A,
  can,
  idempotencyKey,
  me,
  type ResourceTabProps,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Dialog,
  EmptyState,
  formatDateTime,
  Loaded,
  Section,
  StatusChip,
  toast,
} from "@ever-one/ui";
import PackageCheck from "lucide-solid/icons/package-check";
import {
  createMemo,
  createResource,
  createSignal,
  ErrorBoundary,
  For,
  type JSX,
  Show,
} from "solid-js";
import { discovery, reasonOf } from "./api";
import {
  type Adoption,
  eventWords,
  factRows,
  type Item,
  type ItemDetail,
  type ItemEvent,
  type Kind,
  kindTitle,
  linksOf,
  list,
  nameOf,
  notesList,
  notOfferedNow,
  type Place,
  placeHref,
  placeWord,
  record,
  relWords,
  roleOf,
  roleWords,
  text,
  whatItIs,
} from "./model";
import { byWeight, noteLabel } from "./notes";
import { FactValue, Guard, ItemState, NoteLine, Words } from "./parts";
import {
  type ActProblem,
  actKey,
  actProblem,
  changes,
  logLines,
  notOffered,
  stateAnswer,
  verbButtons,
  verbLabel,
} from "./verbs";

const when = (at: unknown) => formatDateTime(typeof at === "string" ? at : null);

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <>
      <dt class="text-muted-foreground">{props.label}</dt>
      <dd class="min-w-0 break-words">{props.children}</dd>
    </>
  );
}

/** What the place answered to the last verb. */
interface Answered {
  verb: string;
  out: unknown;
}

/** What an answer turned off: reading, changes, or everything (the adoption was released). */
interface Off {
  read?: string;
  control?: string;
  released?: boolean;
}

/** The verbs as buttons, what the place answered, and why a button is off. */
function Verbs(props: {
  adoption: Adoption;
  name: string;
  place: string;
  onChanged: () => void;
  /** Reads the adoption again (what its place said of it may have changed). */
  onRechecked: () => void;
}) {
  // What an answer turned off holds for the reading of the adoption it came with: when the adoption
  // is read again (its live topic, "Check again", or a refusal met through a button), the buttons
  // follow that reading, and the next press asks the place again. The person's own permissions
  // still come from the session.
  const [off, setOff] = createSignal<(Off & { on: Adoption }) | null>(null);
  const offNow = (): Off => {
    const o = off();
    return o && o.on === props.adoption ? o : {};
  };
  const readOff = () => offNow().read ?? null;
  const controlOff = () => offNow().control ?? null;
  const released = () => offNow().released === true;
  const turnOff = (p: ActProblem) => {
    const now: Off =
      p.disable === "all"
        ? p.title === "Not adopted any more"
          ? { released: true }
          : { read: p.text }
        : p.disable === "changes"
          ? { control: p.text }
          : {};
    setOff({ ...offNow(), ...now, on: props.adoption });
  };
  const [busy, setBusy] = createSignal<string | null>(null);
  // `refusal`: its place will not act on it; said by the refused view once the adoption is read
  // again, so this alert stays only while the page does not show that view.
  const [problem, setProblem] = createSignal<(ActProblem & { refusal?: boolean }) | null>(null);
  const [answer, setAnswer] = createSignal<Answered | null>(null);
  const [confirming, setConfirming] = createSignal<string | null>(null);
  // The refusal (by when it was recorded) a status answer showed is over, until the adoption is
  // read again; and whether the last look found it refused still.
  const [cleared, setCleared] = createSignal<string | null>(null);
  const [stillRefused, setStillRefused] = createSignal(false);
  // Its place will not act on it: its reason instead of buttons that would each be refused, and one
  // reading action, "Check again": `status` hands the place its map first, so the answer clears the
  // refusal when the place finds the object now, or says it again.
  const refused = () =>
    released() || cleared() === text(props.adoption.place_refused_at)
      ? ""
      : text(props.adoption.place_refused);
  const canCheck = () => list(props.adoption.verbs).includes("status");
  const buttons = createMemo(() =>
    released()
      ? []
      : refused()
        ? canCheck()
          ? [{ verb: "status", label: "Check again", changes: false, disabled: readOff() }]
          : []
        : verbButtons(props.adoption.verbs, {
            canOperate: can("discovery:operate"),
            readOff: readOff(),
            controlOff: controlOff(),
          }),
  );
  // Why a refused adoption cannot be checked again here: its place does not offer `status`.
  const noCheck = () => {
    if (!refused() || canCheck()) return "";
    const why = list(props.adoption.not_offered)
      .map(record)
      .find((n) => n.verb === "status");
    return why
      ? `It cannot be checked again here: ${text(why.why)}`
      : "It cannot be checked again here: it does not answer to status at its place. Acting on another adoption there, or adopting or releasing one, asks its place again.";
  };
  const reasons = () => [...new Set(buttons().flatMap((b) => (b.disabled ? [b.disabled] : [])))];
  const others = () => (refused() ? "" : notOffered(props.adoption.verbs));
  const unoffered = () => (released() || refused() ? [] : notOfferedNow(props.adoption));

  /** "Check again": the adoption's status, asked of a place that refused it. */
  const checkAgain = async () => {
    const was = text(props.adoption.place_refused_at);
    setBusy("status");
    setProblem(null);
    setStillRefused(false);
    try {
      const out = await discovery.inspect(text(props.adoption.id), "status");
      // Asked and answered: the place took its map with this adoption in it.
      setCleared(was);
      setAnswer({ verb: "status", out });
    } catch (e) {
      const p = actProblem("status", e);
      if (reasonOf(e) === "aliases_refused") {
        // The same answer: the reason stays, and so does the one action.
        setStillRefused(true);
      } else {
        setProblem(p);
        turnOff(p);
      }
    } finally {
      setBusy(null);
      props.onRechecked();
    }
  };

  const run = async (verb: string) => {
    if (refused()) {
      await checkAgain();
      return;
    }
    setBusy(verb);
    setProblem(null);
    try {
      const out = changes(verb)
        ? await discovery.act(text(props.adoption.id), verb, actKey(idempotencyKey()))
        : await discovery.inspect(
            text(props.adoption.id),
            verb,
            verb === "logs" ? { lines: 200 } : undefined,
          );
      setAnswer({ verb, out });
      if (changes(verb)) {
        toast(`${verbLabel(verb)}: done`, {
          tone: "success",
          description: `${props.name} is ${stateAnswer(out).state || "asked"} on the ${props.place}.`,
        });
        props.onChanged();
      }
    } catch (e) {
      const p = actProblem(verb, e);
      if (reasonOf(e) === "aliases_refused") {
        // Its place will not act on it, and the platform recorded why: nothing is turned off; the
        // adoption is read again, so the page shows the refused view with its reason and "Check
        // again".
        setProblem({ ...p, refusal: true });
        props.onRechecked();
      } else {
        setProblem(p);
        turnOff(p);
      }
    } finally {
      setBusy(null);
    }
  };

  const said = () => {
    const p = problem();
    return p && !(p.refusal && refused()) ? p : null;
  };

  return (
    <Section
      title="Where it runs"
      description={`Asked of the ${props.place} itself. Reading changes nothing; the other buttons change what runs there and ask first.`}
    >
      <Show when={refused()}>
        <div class="mb-4" data-place-refused>
          <Alert tone="warning" title="Its place will not act on it">
            {refused()}
            <Show when={stillRefused()}>
              <span class="block text-xs" data-checked-again>
                Checked again: its place still will not act on it.
              </span>
            </Show>
          </Alert>
        </div>
      </Show>
      <Show
        when={buttons().length > 0}
        fallback={
          <Show
            when={!refused()}
            fallback={
              <p class="text-sm text-muted-foreground" data-no-check>
                {noCheck()}
              </p>
            }
          >
            <p class="text-sm text-muted-foreground">
              {released()
                ? "This adoption was released: nothing can be asked of it here."
                : unoffered().length > 0
                  ? "It answers to nothing here now: its place does not offer any of its verbs."
                  : "It answers to nothing here: its place could not carry out any verb when it was adopted."}
            </p>
          </Show>
        }
      >
        <fieldset class="flex flex-wrap gap-2" aria-label="What to ask it">
          <For each={buttons()}>
            {(b) => (
              <Button
                size="sm"
                variant={b.changes ? "secondary" : "ghost"}
                disabled={b.disabled !== null || busy() !== null}
                loading={busy() === b.verb}
                title={b.disabled ?? undefined}
                data-verb={b.verb}
                onClick={() => (b.changes ? setConfirming(b.verb) : void run(b.verb))}
              >
                {b.label}
              </Button>
            )}
          </For>
        </fieldset>
        <Show when={reasons().length > 0}>
          <ul class="mt-2 space-y-1 text-xs text-muted-foreground" data-disabled-reasons>
            <For each={reasons()}>{(r) => <li>{r}</li>}</For>
          </ul>
        </Show>
      </Show>
      <Show when={unoffered().length > 0}>
        <ul class="mt-2 space-y-1 text-xs text-muted-foreground" data-not-offered>
          <For each={unoffered()}>
            {(n) => (
              <li>
                Not offered here now: {n.verbs}. {n.why}
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={others()}>
        <p class="mt-2 text-xs text-muted-foreground">Not offered on this page yet: {others()}.</p>
      </Show>
      <Show when={said()}>
        {(p) => (
          <Alert tone={p().tone} class="mt-4" title={p().title}>
            {p().text}
          </Alert>
        )}
      </Show>
      <Show when={answer()}>
        {(a) => (
          <div class="mt-4" data-answer={a().verb}>
            <Show
              when={a().verb === "logs"}
              fallback={
                <p class="text-sm">
                  <span class="font-medium">{verbLabel(a().verb)}:</span>{" "}
                  <Words value={stateAnswer(a().out).state || "no state"} />
                  <Show when={stateAnswer(a().out).since}>
                    {(since) => <span class="text-muted-foreground"> since {when(since())}</span>}
                  </Show>
                  <Show when={stateAnswer(a().out).detail}>
                    {(detail) => (
                      <span class="block text-xs text-muted-foreground">
                        <Words value={detail()} />
                      </span>
                    )}
                  </Show>
                </p>
              }
            >
              <Show
                when={logLines(a().out).length > 0}
                fallback={<p class="text-sm text-muted-foreground">No log lines.</p>}
              >
                <pre class="max-h-96 overflow-auto rounded-md bg-surface-secondary p-3 font-mono text-xs leading-relaxed whitespace-pre-wrap break-words">
                  <For each={logLines(a().out)}>
                    {(line) => (
                      <>
                        <bdi>{line}</bdi>
                        {"\n"}
                      </>
                    )}
                  </For>
                </pre>
              </Show>
            </Show>
          </div>
        )}
      </Show>
      <Show when={confirming()}>
        {(verb) => (
          <Dialog
            open
            onOpenChange={(open) => {
              if (!open) setConfirming(null);
            }}
            title={`${verbLabel(verb())} ${props.name}?`}
            description={`Ever One asks the ${props.place} to ${verbLabel(verb()).toLowerCase()} it where it runs. Only this adopted thing is touched.`}
            footer={
              <>
                <Button variant="ghost" onClick={() => setConfirming(null)}>
                  Cancel
                </Button>
                <Button
                  onClick={() => {
                    // Read before the dialog goes: its accessor is stale after.
                    const chosen = verb();
                    setConfirming(null);
                    void run(chosen);
                  }}
                >
                  {verbLabel(verb())}
                </Button>
              </>
            }
          />
        )}
      </Show>
    </Section>
  );
}

/** What the scan found about it: state, what it is, facts, links, notes, history. */
function Found(props: { detail: ItemDetail; adoption: Adoption; kinds: Kind[]; others: Item[] }) {
  const item = () => props.detail;
  const notes = () => notesList(item());
  const links = createMemo(() => linksOf(item(), props.others));
  return (
    <>
      <Show when={notes().length > 0}>
        <Section title="Read first">
          <ul class="space-y-2">
            <For each={byWeight(notes())}>
              {(note) => (
                <NoteLine note={note} kind={text(item().kind)} place={text(item().source_kind)} />
              )}
            </For>
          </ul>
        </Section>
      </Show>
      <Section title="Connected to">
        <Show
          when={links().length > 0}
          fallback={<p class="text-sm text-muted-foreground">The scan found no links.</p>}
        >
          <ul class="flex flex-wrap gap-2" aria-label="Connected things">
            <For each={links()}>
              {(link) => (
                <li class="inline-flex items-center gap-1 rounded-full border border-border px-2.5 py-1 text-xs">
                  <span class="text-muted-foreground">{relWords(link.rel, link.direction)}</span>
                  <span class="font-medium">
                    <Words value={link.target ? nameOf(link.target) : link.key} />
                  </span>
                  <Show when={link.target}>
                    {(t) => (
                      <span class="text-muted-foreground">
                        · <Words value={kindTitle(t().kind, props.kinds)} />
                      </span>
                    )}
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </Show>
      </Section>
      <Section title="Facts">
        <Show
          when={factRows(item()).length > 0}
          fallback={<p class="text-sm text-muted-foreground">The scan reported no facts.</p>}
        >
          <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
            <For each={factRows(item())}>
              {(row) => (
                <Row label={row.label}>
                  <Guard itemKey={row.name} quiet>
                    <FactValue name={row.name} value={row.value} />
                  </Guard>
                </Row>
              )}
            </For>
          </dl>
        </Show>
      </Section>
      <Section title="History">
        <ol class="space-y-1.5 text-sm">
          <li class="flex flex-wrap items-baseline gap-x-3">
            <span class="whitespace-nowrap text-xs text-muted-foreground tabular-nums">
              {when(props.adoption.adopted_at)}
            </span>
            <span>
              Adopted as <Words value={props.adoption.name} />
            </span>
          </li>
          <For each={list(item().history) as ItemEvent[]}>
            {(event) => (
              <li class="flex flex-wrap items-baseline gap-x-3">
                <span class="whitespace-nowrap text-xs text-muted-foreground tabular-nums">
                  {when(event.at)}
                </span>
                <span>
                  <Words value={eventWords(event, noteLabel)} />
                </span>
              </li>
            )}
          </For>
        </ol>
      </Section>
    </>
  );
}

/** Everything the tab shows of one adoption. */
function InPlace(props: {
  adoption: Adoption;
  topics: () => string[];
  /** Reads the adoption again. */
  onAdoptionChanged: () => void;
}) {
  const itemId = createMemo(() => text(props.adoption.item));
  const [detail, { refetch }] = useLiveQuery(() => discovery.item(itemId()), props.topics);
  const [sources] = createResource(() => discovery.sources().catch(() => null));
  const [around] = createResource(itemId, () =>
    discovery
      .items({ kind: text(props.adoption.source_kind), id: text(props.adoption.source_id) }, false)
      .then((l) => l.rows)
      .catch(() => [] as Item[]),
  );
  const kinds = () => list(sources()?.kinds) as Kind[];
  const place = (): Place | undefined =>
    (list(sources()?.sources) as Place[]).find(
      (p) => p?.kind === props.adoption.source_kind && p?.id === props.adoption.source_id,
    );
  const word = () => placeWord(text(props.adoption.source_kind));
  const name = () => text(props.adoption.name).trim() || text(props.adoption.key);

  return (
    <Loaded resource={detail} subject="what was found about it" onRetry={refetch}>
      {(d) => (
        <>
          <Section title="Adopted in place">
            <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
              <Row label="State">
                <ItemState item={d()} />
              </Row>
              <Row label="What it is">
                <Words value={whatItIs(d(), kinds())} />
                <Show when={roleOf(d())}>
                  {(role) => (
                    <span class="text-muted-foreground">
                      {" "}
                      (<Words value={roleWords(role())} />)
                    </span>
                  )}
                </Show>
              </Row>
              <Row label="Where">
                <A
                  href={placeHref({
                    kind: text(props.adoption.source_kind),
                    id: text(props.adoption.source_id),
                  })}
                  class="text-primary hover:underline"
                >
                  <Words value={place()?.name ?? props.adoption.source_id} />
                </A>
                <span class="text-muted-foreground"> · a {word()}</span>
              </Row>
              <Row label="Found as">
                <code class="font-mono text-xs">
                  <Words value={d().key} />
                </code>
              </Row>
              <Row label="Last seen">{when(d().last_seen)}</Row>
              <Show when={d().gone_at}>
                <Row label="Gone since">
                  <StatusChip tone="warning" label={`Gone since ${when(d().gone_at)}`} />
                </Row>
              </Show>
            </dl>
            <p class="mt-3 text-xs text-muted-foreground">
              Adopting changed nothing on the {word()}: Ever One keeps a record that it is yours and
              asks the {word()} for what you press below. Release it under Discovered → Adopted.
            </p>
          </Section>
          <Verbs
            adoption={props.adoption}
            name={name()}
            place={word()}
            onChanged={() => refetch()}
            onRechecked={() => props.onAdoptionChanged()}
          />
          <Found detail={d()} adoption={props.adoption} kinds={kinds()} others={around() ?? []} />
        </>
      )}
    </Loaded>
  );
}

/**
 * The resource tab of an `adopted` resource. Inside its own boundary: data no guard expected says
 * so here, and the resource's other tabs stay.
 */
export default function AdoptedTab(props: ResourceTabProps) {
  const topics = () => (me() ? [`discovery:${me()?.workspace.id}`] : []);
  const [found, { refetch }] = useLiveQuery(
    () => discovery.adoptionOf(text(props.resource.id)),
    topics,
  );
  return (
    <Loaded resource={found} subject="where this runs" onRetry={refetch}>
      {(answer) => (
        <Show
          when={answer().adoption}
          fallback={
            <Show
              when={answer().released}
              fallback={
                <EmptyState
                  icon={<PackageCheck class="h-5 w-5" />}
                  title="Being adopted"
                  description="The adoption this resource is made for is still being recorded; this page fills in when it is done. If the adoption does not finish, this resource is removed within the hour."
                  action={
                    <A href="/discovery" class="text-sm text-primary hover:underline">
                      Discovered
                    </A>
                  }
                />
              }
            >
              <EmptyState
                icon={<PackageCheck class="h-5 w-5" />}
                title="Not adopted any more"
                description="The adoption this resource stood for was released, so it is no longer operated from here. What was found stays under Discovered."
                action={
                  <A href="/discovery" class="text-sm text-primary hover:underline">
                    Discovered
                  </A>
                }
              />
            </Show>
          }
        >
          {(adoption) => (
            <ErrorBoundary
              fallback={(_error, reset) => (
                <EmptyState
                  icon={<PackageCheck class="h-5 w-5" />}
                  title="Could not show where this runs"
                  description="Something its place reported could not be drawn."
                  action={
                    <Button variant="secondary" onClick={() => reset()}>
                      Try again
                    </Button>
                  }
                />
              )}
            >
              {/* Keyed by the adoption: a re-read of the same one keeps the tab's state. */}
              <Show when={text(adoption().id)} keyed>
                {(_id) => (
                  <InPlace
                    adoption={adoption()}
                    topics={topics}
                    onAdoptionChanged={() => void refetch()}
                  />
                )}
              </Show>
            </ErrorBoundary>
          )}
        </Show>
      )}
    </Loaded>
  );
}
