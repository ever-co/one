/**
 * An import (spec 081 §7.3): `/accounts/imports/new` plans one from a project file another platform
 * reads (dropped, chosen or pasted; read in the browser), and `/accounts/imports/:id` is an
 * import's own page, its plan and its apply, followed until it ends. A project file is sent again
 * with the apply: the file given on `new` is handed to its import's page, which keeps it in memory
 * (never in storage) only while it is open, the import is planned and the team is the same;
 * otherwise the page asks for it again.
 */
import {
  A,
  can,
  liveStatus,
  me,
  useBreadcrumb,
  useLiveQuery,
  useNavigate,
  useParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  buttonVariants,
  EmptyState,
  FileDrop,
  Input,
  Label,
  Loaded,
  Loading,
  PageHeader,
  StatusChip,
  Textarea,
} from "@ever-one/ui";
import Import from "lucide-solid/icons/import";
import Lock from "lucide-solid/icons/lock";
import { createEffect, createMemo, createSignal, type JSX, onCleanup, Show } from "solid-js";
import { type Applied, accounts, say } from "../api";
import { ImportPlan } from "../import-plan";
import { type Import as AnImport, fileBody, importView, MAX_FILE_BYTES } from "../model";
import { focusSoon } from "../parts";

type ProjectFile = { name: string; content_base64: string };

/**
 * The project file just planned, on its way to its import's page: one file at most, which the page
 * takes as it opens (the slot is then empty).
 */
let handed: { id: string; file: ProjectFile } | null = null;

function take(id: string): ProjectFile | null {
  const file = handed?.id === id ? handed.file : null;
  handed = null;
  return file;
}

/** While an import may still move on and the stream is down, it is read this often. */
export const POLL_MS = 5000;
/** How many times in a row (10 minutes): then the page offers to read it again. */
export const POLL_READS = 120;

/**
 * The states an import may still leave by itself: `applying` until its flow ends, and `failed`,
 * which a retried flow still turns into `applied`. `applied` and `discarded` are its end, and a
 * `planned` import waits for someone to apply it.
 */
const MOVING = new Set(["applying", "failed"]);

export default function ImportPage() {
  const params = useParams<{ id?: string }>();
  return (
    <Show
      when={params.id}
      keyed
      fallback={
        <MayImport>
          <NewImport />
        </MayImport>
      }
    >
      {/* Keyed: another import is another page, with no file of the one before. */}
      {(id) => <ImportView id={id} />}
    </Show>
  );
}

/**
 * Planning an import needs `accounts:import`. Opened by its address without it, the page refuses
 * with a way back instead of showing a form the server would refuse, as the list refuses
 * `?connect=1` to who may not connect. It waits for the session, so a member who may import never
 * sees the refusal flash.
 */
function MayImport(props: { children: JSX.Element }) {
  return (
    <Show when={me()} fallback={<Loading />}>
      <Show when={can("accounts:import")} fallback={<ImportRefused />}>
        {props.children}
      </Show>
    </Show>
  );
}

function ImportRefused() {
  useBreadcrumb(() => [{ label: "Import a file" }]);
  return (
    <div class="mx-auto max-w-3xl">
      <EmptyState
        level={1}
        icon={<Lock class="h-5 w-5" />}
        title="You don't have access"
        description="Your role in this team can't import a project file. Ask a team admin for access."
        action={
          <A href="/accounts" class={buttonVariants({ variant: "secondary" })}>
            Back to connected accounts
          </A>
        }
      />
    </div>
  );
}

/** Plans an import of a project file. */
function NewImport() {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  const [content, setContent] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  useBreadcrumb(() => [{ label: "Import a file" }]);
  let left = false;
  onCleanup(() => {
    left = true;
  });

  const size = () => new TextEncoder().encode(content()).length;
  const waits = () => {
    if (!name().trim()) return "Name the file (its name tells which platform's it is).";
    if (!content().trim()) return "Drop, choose or paste the file.";
    if (size() > MAX_FILE_BYTES) return "A project file is at most 1 MiB.";
    return "";
  };

  const plan = async () => {
    if (busy() || waits()) return;
    setBusy(true);
    setProblem(null);
    try {
      const file = fileBody(name().trim(), content());
      const team = me()?.workspace.id;
      const planned = await accounts.plan({ file });
      // Answered after the person left this page, or switched team: they stay where they are, and
      // the file is not kept for it. The import stays planned, and its page asks for the file.
      if (left || me()?.workspace.id !== team) return;
      handed = { id: planned.import, file };
      navigate(`/accounts/imports/${encodeURIComponent(planned.import)}`);
    } catch (e) {
      setProblem(say(e) || "The file could not be planned.");
      // The button was disabled while it waited: the focus goes back to it.
      focusSoon("#import-plan");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div class="mx-auto max-w-3xl">
      <PageHeader
        title="Import a project file"
        description="Another platform's project file, read and planned: nothing is created until you import."
        icon={<Import class="h-5 w-5" />}
        local="ever-one import project ./project.json --plan"
        docs="platform/connected-accounts"
      />
      <div class="space-y-4">
        <FileDrop
          what="a project file"
          onText={(text, fileName) => {
            setContent(text);
            setName(fileName);
          }}
          onError={setProblem}
        />
        <div>
          <Label for="import-file-name">File name</Label>
          <Input
            id="import-file-name"
            value={name()}
            placeholder="project.json"
            autocomplete="off"
            onInput={(e) => setName(e.currentTarget.value)}
          />
        </div>
        <div>
          <Label for="import-file-text">Or paste it</Label>
          <Textarea
            id="import-file-text"
            class="min-h-40 font-mono text-xs"
            value={content()}
            spellcheck={false}
            onInput={(e) => setContent(e.currentTarget.value)}
          />
        </div>
        <Show when={problem()}>
          {(p) => (
            <Alert tone="danger" title="Not planned">
              {p()}
            </Alert>
          )}
        </Show>
        <div class="flex flex-wrap items-center gap-3">
          <Button
            id="import-plan"
            loading={busy()}
            disabled={waits() !== ""}
            onClick={() => void plan()}
          >
            Plan the import
          </Button>
          <Show when={waits()}>
            {(why) => <p class="text-sm text-muted-foreground">{why()}</p>}
          </Show>
        </div>
      </div>
    </div>
  );
}

/** An import's page: its plan, its apply, its state. */
function ImportView(props: { id: string }) {
  const topics = () => {
    const workspace = me()?.workspace.id;
    return workspace ? [`accounts:${workspace}`] : [];
  };
  const [read, { refetch }] = useLiveQuery(() => accounts.import(props.id), topics);
  // The apply's answer, and the read it answered over.
  const [applied, setApplied] = createSignal<{
    answer: Applied;
    over: AnImport | undefined;
  } | null>(null);
  const [file, setFile] = createSignal(take(props.id));
  const [fileProblem, setFileProblem] = createSignal<string | null>(null);
  // `latest` throws while the read is refused: the error is the page's to show, not the crumb's.
  const now = () => (read.error ? undefined : read.latest);
  // Without `accounts:import` the plan is shown read-only: no value field, no file, no apply.
  const mayImport = () => can("accounts:import");
  useBreadcrumb(() => [{ label: now()?.project || "Import" }]);

  // The apply's answer stands until the import is read again; from then on each read says where it
  // is, up to its end.
  const state = () => {
    const current = now();
    if (!current) return "";
    const a = applied();
    return a && a.over === current ? a.answer.state : current.state;
  };
  // The file is for the apply only: dropped once the import is past `planned`, and when the team is
  // switched. Leaving the page drops it with the page.
  createEffect(() => {
    const s = state();
    if (s && s !== "planned") setFile(null);
  });
  let team: string | undefined;
  createEffect(() => {
    const id = me()?.workspace.id;
    if (!id) return;
    if (team && id !== team) setFile(null);
    team = id;
  });
  // While the import may still move on and the stream is down, it is read every 5 s, at most
  // `POLL_READS` times for each state it is in; then the page stops and offers to read it again: an
  // apply stopped part way, or a failed flow never retried, moves no more. The poll starts again
  // only when the state's name changes (the memo), or on "Read it again": a read in the same state
  // goes on counting. Whether the stream is live is asked at each tick, which reads only while it
  // is down, so a stream that comes and goes, however often, never starts the count again.
  const phase = createMemo(state);
  const streaming = createMemo(() => liveStatus() === "live");
  const [round, setRound] = createSignal(0);
  const [paused, setPaused] = createSignal(false);
  createEffect(() => {
    round();
    setPaused(false);
    if (!MOVING.has(phase())) return;
    let reads = 0;
    const timer = setInterval(() => {
      if (streaming()) return;
      if (reads >= POLL_READS) {
        clearInterval(timer);
        setPaused(true);
        return;
      }
      reads += 1;
      refetch();
    }, POLL_MS);
    onCleanup(() => clearInterval(timer));
  });
  const readAgain = () => {
    refetch();
    setRound((n) => n + 1);
  };

  return (
    <div class="mx-auto max-w-3xl">
      <Loaded
        resource={read}
        subject="this import"
        onRetry={refetch}
        notFound={{
          title: "No such import",
          description: "It is not one of this team's imports, or the address is wrong.",
        }}
      >
        {(imp) => {
          const view = () => importView(state());
          const isFile = () => imp().sourceKind === "project_file";
          return (
            <>
              <PageHeader
                title={imp().project ? `Import ${imp().project}` : "Import"}
                description={
                  isFile()
                    ? `From the project file ${imp().fileName || ""}`.trim()
                    : "From a connected account. Nothing at the provider changes."
                }
                icon={<Import class="h-5 w-5" />}
                local={`ever-one import project ${imp().id}`}
                docs="platform/connected-accounts"
                actions={<StatusChip tone={view().tone} label={view().label} icon={view().icon} />}
              />
              <Show when={paused() && !streaming()}>
                <div
                  class="mb-6 flex flex-wrap items-center gap-3 text-sm text-muted-foreground"
                  data-import-paused
                >
                  <span>
                    The live stream is down, and this import was read every 5 seconds for 10 minutes
                    in the same state: it is not read any more.
                  </span>
                  <Button variant="secondary" size="sm" onClick={readAgain}>
                    Read it again
                  </Button>
                </div>
              </Show>
              <Show when={mayImport() && isFile() && state() === "planned" && !file()}>
                <section class="mb-6 space-y-2" aria-label="The project file">
                  <p class="text-sm">
                    The file is sent again with the apply, and this tab no longer has it: give it
                    again ({imp().fileName || "the same file"}).
                  </p>
                  <FileDrop
                    what="the same project file"
                    onText={(text, fileName) => {
                      setFileProblem(null);
                      setFile(fileBody(fileName, text));
                    }}
                    onError={setFileProblem}
                  />
                  <Show when={fileProblem()}>{(p) => <Alert tone="danger">{p()}</Alert>}</Show>
                </section>
              </Show>
              <Show
                when={imp().plan}
                fallback={<p class="text-sm text-muted-foreground">This import has no plan.</p>}
              >
                {(plan) => (
                  <ImportPlan
                    headingLevel={2}
                    importId={imp().id}
                    plan={plan()}
                    state={state()}
                    flow={imp().flow || applied()?.answer.flow || ""}
                    file={isFile() ? file() : null}
                    needsFile={isFile()}
                    readOnly={!mayImport()}
                    onReadAgain={refetch}
                    onApplied={(answer) => {
                      setApplied({ answer, over: now() });
                      setFile(null);
                      refetch();
                    }}
                  />
                )}
              </Show>
            </>
          );
        }}
      </Loaded>
    </div>
  );
}
