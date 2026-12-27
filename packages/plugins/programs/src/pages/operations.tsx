import {
  A,
  api,
  me,
  problemMessage,
  useLiveQuery,
  useNavigate,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  cancelProgram,
  ended,
  kindLabel,
  type ProgramView,
  STATUS_FILTERS,
  subjectHref,
  topicFor,
  waiting,
  words,
} from "@ever-one/programs";
import {
  Button,
  buttonVariants,
  type Column,
  copyText,
  DataTable,
  DensityToggle,
  Dialog,
  EmptyState,
  Field,
  type FilterChip,
  FilterChips,
  formatDateTime,
  Input,
  Loaded,
  type MenuItem,
  NativeSelect,
  PageHeader,
  parseSort,
  StatusChip,
  sortParam,
  Textarea,
  toast,
} from "@ever-one/ui";
import Workflow from "lucide-solid/icons/workflow";
import { createMemo, createSignal, For, Show } from "solid-js";

/** The API returns at most this many; "Show more" raises the limit up to it. */
const MAX = 200;
const STEP = 50;

/** Asks why before it cancels: the reason goes to the audit log. */
function CancelDialog(props: { program: ProgramView | null; onClose: () => void }) {
  const [reason, setReason] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const send = async (program: ProgramView) => {
    setBusy(true);
    try {
      await cancelProgram(program.id, reason().trim() || undefined);
      toast("Cancel sent", { description: "The operation stops at its next step." });
      setReason("");
      props.onClose();
    } catch (error) {
      toast("Could not cancel", { description: problemMessage(error), tone: "danger" });
    }
    setBusy(false);
  };
  return (
    <Show when={props.program}>
      {(program) => (
        <Dialog
          open
          onOpenChange={(open) => {
            if (!open) props.onClose();
          }}
          title={`Cancel ${kindLabel(program().kind).toLowerCase()}?`}
          description="It stops at its next step. If it has its own clean-up (releasing a builder, removing what it half-created), that runs first."
          footer={
            <>
              <Button variant="ghost" onClick={() => props.onClose()}>
                Keep it running
              </Button>
              <Button variant="destructive" loading={busy()} onClick={() => void send(program())}>
                Cancel the operation
              </Button>
            </>
          }
        >
          <Field label="Why (optional)" for="cancel-reason" hint="Kept in the audit log.">
            <Textarea
              id="cancel-reason"
              rows={2}
              maxLength={500}
              value={reason()}
              onInput={(e) => setReason(e.currentTarget.value)}
            />
          </Field>
        </Dialog>
      )}
    </Show>
  );
}

type Filters = { status?: string; kind?: string; subject?: string; sort?: string };

/** The workspace's long-running operations, newest first, live, filtered in the address. */
export default function OperationsPage() {
  const [search, setSearch] = useSearchParams<Filters>();
  const navigate = useNavigate();
  const status = () => (typeof search.status === "string" ? search.status : "");
  const kind = () => (typeof search.kind === "string" ? search.kind : "");
  const subject = () => (typeof search.subject === "string" ? search.subject : "");
  const [limit, setLimit] = createSignal(STEP);
  const [canceling, setCanceling] = createSignal<ProgramView | null>(null);
  const [subjectText, setSubjectText] = createSignal(subject());

  const query = () => {
    const params = new URLSearchParams({ limit: String(limit()) });
    if (status()) params.set("status", status());
    if (kind()) params.set("kind", kind());
    if (subject()) params.set("subject", subject());
    return params.toString();
  };
  const [programs, { refetch }] = useLiveQuery(
    () => api.get<ProgramView[]>(`/v1/programs?${query()}`),
    () => {
      const workspace = me()?.workspace?.id;
      return workspace ? [topicFor(workspace)] : [];
    },
  );
  // The kinds the person can filter by: those on screen, and the one filtered by.
  const kinds = createMemo(() => {
    const seen = new Set((programs.error ? [] : (programs() ?? [])).map((p) => p.kind));
    if (kind()) seen.add(kind());
    return [...seen].sort();
  });
  const filtered = () => Boolean(status() || kind() || subject());
  const sort = () => parseSort(typeof search.sort === "string" ? search.sort : null);
  const chips = (): FilterChip[] => {
    const list: FilterChip[] = [];
    const statusLabel = STATUS_FILTERS.find((f) => f.value === status())?.label;
    if (status()) list.push({ id: "status", label: `Status: ${statusLabel ?? status()}` });
    if (kind()) list.push({ id: "kind", label: `Kind: ${kindLabel(kind())}` });
    if (subject()) list.push({ id: "subject", label: `Acting on: ${subject()}` });
    return list;
  };
  const clearAll = () => {
    setSubjectText("");
    set({ status: "", kind: "", subject: "" });
  };
  const set = (patch: Filters) => {
    setLimit(STEP);
    setSearch(
      Object.fromEntries(
        Object.entries(patch).map(([key, value]) => [key, value || undefined]),
      ) as Filters,
    );
  };

  const menu = (p: ProgramView): MenuItem[] => {
    const items: MenuItem[] = [
      { label: "Open", onSelect: () => navigate(`/operations/${p.id}`) },
      {
        label: "Copy its id",
        onSelect: () => {
          void copyText(p.id).then((ok) =>
            ok
              ? toast("Copied", { description: p.id })
              : toast("Could not copy", { description: p.id, tone: "danger" }),
          );
        },
      },
    ];
    if (p.subject && p.subject !== subject()) {
      const s = p.subject;
      items.push({
        label: "Only operations on this",
        onSelect: () => {
          setSubjectText(s);
          set({ subject: s });
        },
      });
    }
    if (!ended(p.status) && p.signals.includes("cancel")) {
      items.push({
        label: "Cancel…",
        danger: true,
        separatorBefore: true,
        onSelect: () => setCanceling(p),
      });
    }
    return items;
  };

  const columns: Column<ProgramView>[] = [
    {
      id: "kind",
      header: "Operation",
      card: "title",
      sortBy: (p) => kindLabel(p.kind),
      cell: (p) => (
        <>
          <A href={`/operations/${p.id}`} data-row-opener class="font-medium hover:underline">
            {kindLabel(p.kind)}
          </A>
          <p class="font-mono text-[11px] text-muted-foreground">{p.kind}</p>
        </>
      ),
    },
    {
      id: "subject",
      header: "Acting on",
      sortBy: (p) => p.subject ?? "",
      cell: (p) => (
        <Show when={p.subject} fallback={<span class="text-muted-foreground">The team</span>}>
          {(s) => (
            <Show when={subjectHref(s())} fallback={<span class="font-mono">{s()}</span>}>
              {(href) => (
                <A href={href()} class="font-mono text-primary hover:underline">
                  {s()}
                </A>
              )}
            </Show>
          )}
        </Show>
      ),
    },
    {
      id: "status",
      header: "Status",
      sortBy: (p) => p.status,
      cell: (p) => (
        <div class="flex flex-col items-start gap-1">
          <StatusChip domain="program" state={p.status} />
          <Show when={waiting(p)}>
            {(why) => <span class="text-muted-foreground">{why()}</span>}
          </Show>
          <Show when={p.status === "failed" && p.last_error}>
            {(error) => <span class="line-clamp-2 text-destructive">{error()}</span>}
          </Show>
        </div>
      ),
    },
    { id: "step", header: "Step", cell: (p) => words(p.label), sortBy: (p) => words(p.label) },
    {
      id: "started",
      header: "Started",
      align: "right",
      class: "whitespace-nowrap tabular-nums text-muted-foreground",
      sortBy: (p) => Date.parse(p.created_at),
      sortFirst: "desc",
      cell: (p) => formatDateTime(p.created_at),
    },
  ];

  return (
    <>
      <PageHeader
        docs="platform/operations"
        title="Operations"
        description="Long-running work in this team: rollouts, builds, maintenance. Each survives restarts and resumes where it stopped."
        icon={<Workflow class="h-4 w-4" />}
        local="ever-one programs list"
      />
      <div class="mb-4 flex flex-wrap items-end gap-3">
        <div class="min-w-44">
          <Field label="Status" for="ops-status">
            <NativeSelect
              id="ops-status"
              value={status()}
              onChange={(e) => set({ status: e.currentTarget.value })}
            >
              <For each={STATUS_FILTERS}>{(f) => <option value={f.value}>{f.label}</option>}</For>
            </NativeSelect>
          </Field>
        </div>
        <div class="min-w-44">
          <Field label="Kind" for="ops-kind">
            <NativeSelect
              id="ops-kind"
              value={kind()}
              onChange={(e) => set({ kind: e.currentTarget.value })}
            >
              <option value="">All kinds</option>
              <For each={kinds()}>{(k) => <option value={k}>{kindLabel(k)}</option>}</For>
            </NativeSelect>
          </Field>
        </div>
        <form
          class="flex min-w-56 flex-1 items-end gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            set({ subject: subjectText().trim() });
          }}
        >
          <div class="flex-1">
            <Field label="Acting on" for="ops-subject">
              <Input
                id="ops-subject"
                placeholder="A resource id, such as res_01…"
                value={subjectText()}
                onInput={(e) => setSubjectText(e.currentTarget.value)}
              />
            </Field>
          </div>
          <Button type="submit" variant="secondary">
            Filter
          </Button>
        </form>
      </div>
      <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
        <FilterChips
          chips={chips()}
          onRemove={(id) => {
            if (id === "subject") setSubjectText("");
            set({ [id]: "" } as Filters);
          }}
          onClear={clearAll}
        />
        <DensityToggle class="ml-auto" />
      </div>
      <CancelDialog
        program={canceling()}
        onClose={() => {
          setCanceling(null);
          refetch();
        }}
      />
      <Loaded resource={programs} subject="operations" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <Show
                when={filtered()}
                fallback={
                  <EmptyState
                    icon={<Workflow class="h-5 w-5" />}
                    title="No operations yet"
                    description="Rollouts, builds and maintenance appear here while they run and after they end. Deploy something in a project to start the first one."
                    action={
                      <A href="/" class={buttonVariants()}>
                        Open projects
                      </A>
                    }
                    local="ever-one programs list"
                    docs={{ page: "platform/operations" }}
                  />
                }
              >
                <EmptyState
                  icon={<Workflow class="h-5 w-5" />}
                  title="No operations match"
                  description="Nothing in this team has that status, kind and subject."
                  action={
                    <Button variant="secondary" onClick={clearAll}>
                      Clear the filters
                    </Button>
                  }
                />
              </Show>
            }
          >
            <DataTable
              rows={list()}
              columns={columns}
              caption="Operations, newest first"
              sort={sort()}
              onSortChange={(next) => setSearch({ sort: sortParam(next) })}
              onRowClick={(p) => navigate(`/operations/${p.id}`)}
              rowName={(p) => `${kindLabel(p.kind)} ${p.id}`}
              rowMenu={menu}
              partial={list().length >= limit()}
            />
            <Show
              when={list().length >= limit() && limit() < MAX}
              fallback={
                <Show when={list().length >= MAX}>
                  <p class="mt-3 text-center text-xs text-muted-foreground">
                    The newest {MAX} are shown. Filter by status, kind or subject to find older
                    ones.
                  </p>
                </Show>
              }
            >
              <div class="mt-4 flex justify-center">
                <Button variant="secondary" onClick={() => setLimit(Math.min(MAX, limit() + STEP))}>
                  Show more
                </Button>
              </div>
            </Show>
          </Show>
        )}
      </Loaded>
    </>
  );
}
