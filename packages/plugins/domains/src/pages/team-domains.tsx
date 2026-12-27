import {
  A,
  ApiProblem,
  api,
  can,
  classifyProblem,
  problemMessage,
  refusalCode,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Button,
  Card,
  CardContent,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  toast,
} from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import Copy from "lucide-solid/icons/copy";
import Globe from "lucide-solid/icons/globe";
import RefreshCw from "lucide-solid/icons/refresh-cw";
import X from "lucide-solid/icons/x";
import { createMemo, createSignal, For, Show } from "solid-js";
import { Certificates } from "../certificates";
import { DnsProviders } from "../dns-providers";
import { ServingSettings } from "../serving-settings";
import {
  attach,
  type Domain,
  detach,
  type Method,
  type ProjectSummary,
  path,
  projectTopics,
  StatusBadge,
  topics,
} from "../shared";

const RECORD_TYPE: Record<Method, string> = { "dns-txt": "TXT", "dns-cname": "CNAME" };

/** Runs a DNS check and says what came of it. A resolver hiccup is not a failure. */
async function verify(name: string): Promise<void> {
  try {
    const domain = await api.post<Domain>(path(name, "/verify"));
    if (domain.status === "verified") {
      toast(`${name} is verified`, {
        description: "You can attach it to projects now.",
        tone: "success",
      });
    } else if (domain.status === "failed") {
      toast("The record wasn't found yet", {
        description:
          "DNS changes can take a while to spread. Check again once the record is in place.",
      });
    } else {
      toast("Check started", { description: "The status updates here when it finishes." });
    }
  } catch (error) {
    if (error instanceof ApiProblem && error.kind === "verification-unavailable") {
      toast("DNS could not be checked right now", {
        description: "Nothing failed. Try again in a minute.",
      });
    } else if (classifyProblem(error) === "not-configured") {
      toast("DNS checks aren't configured on this installation", { tone: "danger" });
    } else {
      toast("Could not check the domain", { description: problemMessage(error), tone: "danger" });
    }
  }
}

function CopyValue(props: { label: string; value: string }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(props.value);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {
      toast("Could not copy", { description: "Select the text and copy it instead." });
    }
  };
  return (
    <div class="flex min-w-0 items-start gap-1">
      <code class="min-w-0 flex-1 rounded-md bg-surface-secondary px-2 py-1.5 text-xs break-all">
        {props.value}
      </code>
      <Button
        size="icon"
        variant="ghost"
        aria-label={`Copy the record ${props.label}`}
        onClick={() => void copy()}
      >
        <Show when={copied()} fallback={<Copy class="h-3.5 w-3.5" />}>
          <Check class="h-3.5 w-3.5" />
        </Show>
      </Button>
    </div>
  );
}

/** The DNS record that proves ownership, with copy buttons and a check. */
function DnsRecord(props: { domain: Domain; onChange: () => void }) {
  const [checking, setChecking] = createSignal(false);
  const check = async () => {
    setChecking(true);
    await verify(props.domain.name);
    setChecking(false);
    props.onChange();
  };
  return (
    <div class="rounded-lg border border-border p-4">
      <div class="mb-3 flex flex-wrap items-start justify-between gap-3">
        <p class="text-sm text-muted-foreground">
          Create this record at your DNS provider, then check.
        </p>
        <Show when={can("domains:write")}>
          <Button size="sm" variant="secondary" loading={checking()} onClick={() => void check()}>
            <RefreshCw class="h-3.5 w-3.5" /> Check now
          </Button>
        </Show>
      </div>
      <div class="grid gap-3 sm:grid-cols-[4rem_minmax(0,1fr)_minmax(0,1fr)]">
        <div>
          <p class="mb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
            Type
          </p>
          <code class="text-xs">{RECORD_TYPE[props.domain.challenge.method] ?? "TXT"}</code>
        </div>
        <div class="min-w-0">
          <p class="mb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
            Name
          </p>
          <CopyValue label="name" value={props.domain.challenge.record_name} />
        </div>
        <div class="min-w-0">
          <p class="mb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
            Value
          </p>
          <CopyValue label="value" value={props.domain.challenge.record_value} />
        </div>
      </div>
      <Show when={props.domain.status === "failed"}>
        <p class="mt-3 text-xs text-destructive">
          The last check didn't find this record. DNS changes can take a while to spread.
        </p>
      </Show>
    </div>
  );
}

function AttachedProject(props: {
  domain: string;
  project: ProjectSummary | undefined;
  projectId: string;
  committed: boolean;
  onChange: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const label = () => props.project?.name ?? props.projectId;
  return (
    <span class="inline-flex items-center gap-1.5 rounded-full border border-border bg-card py-0.5 pr-1 pl-2.5 text-xs">
      <Show when={props.project} fallback={label()}>
        {(p) => (
          <A
            href={`/projects/${encodeURIComponent(p().slug)}/domains`}
            class="font-medium hover:underline"
          >
            {p().name}
          </A>
        )}
      </Show>
      <Show when={!props.committed}>
        <span class="text-subtle-foreground" title="Not yet committed to the project's repository">
          · not in Git yet
        </span>
      </Show>
      <Show when={can("domains:write") && props.project}>
        {(p) => (
          <button
            type="button"
            class="rounded-full p-0.5 text-muted-foreground hover:bg-surface-secondary hover:text-foreground disabled:opacity-50"
            aria-label={`Detach from ${label()}`}
            disabled={busy()}
            onClick={async () => {
              setBusy(true);
              if (await detach(props.domain, p().slug)) props.onChange();
              setBusy(false);
            }}
          >
            <X class="h-3 w-3" />
          </button>
        )}
      </Show>
    </span>
  );
}

function AttachDialog(props: {
  domain: Domain | null;
  projects: ProjectSummary[];
  onClose: () => void;
  onAttached: () => void;
}) {
  const [picked, setPicked] = createSignal<Set<string>>(new Set());
  const [busy, setBusy] = createSignal(false);
  const candidates = () => {
    const attached = new Set(props.domain?.attached.map((a) => a.project_id) ?? []);
    return props.projects.filter((p) => !attached.has(p.id) && p.status !== "archived");
  };
  const toggle = (slug: string) => {
    const next = new Set(picked());
    if (next.has(slug)) next.delete(slug);
    else next.add(slug);
    setPicked(next);
  };
  const close = () => {
    setPicked(new Set<string>());
    props.onClose();
  };
  const submit = async () => {
    const name = props.domain?.name;
    if (!name || picked().size === 0) return;
    setBusy(true);
    const ok = await attach(name, [...picked()]);
    setBusy(false);
    if (ok) {
      props.onAttached();
      close();
    }
  };
  return (
    <Dialog
      open={props.domain !== null}
      onOpenChange={(open) => !open && close()}
      title={`Attach ${props.domain?.name ?? ""}`}
      description="Each project gets the domain in its config, committed to its repository."
      footer={
        <>
          <Button variant="secondary" onClick={close}>
            Cancel
          </Button>
          <Button loading={busy()} disabled={picked().size === 0} onClick={() => void submit()}>
            Attach
          </Button>
        </>
      }
    >
      <Show
        when={candidates().length > 0}
        fallback={
          <p class="text-sm text-muted-foreground">
            Every project already has this domain, or there are no projects yet.
          </p>
        }
      >
        <div class="max-h-72 space-y-1 overflow-y-auto">
          <For each={candidates()}>
            {(p) => (
              <label class="flex items-center gap-3 rounded-md px-2 py-1.5 text-sm hover:bg-surface-secondary">
                <input
                  type="checkbox"
                  checked={picked().has(p.slug)}
                  onChange={() => toggle(p.slug)}
                />
                <span class="font-medium">{p.name}</span>
                <span class="text-xs text-muted-foreground">{p.slug}</span>
              </label>
            )}
          </For>
        </div>
      </Show>
    </Dialog>
  );
}

function DomainCard(props: {
  domain: Domain;
  projects: Map<string, ProjectSummary>;
  onAttach: (domain: Domain) => void;
  onDelete: (domain: Domain) => void;
  onChange: () => void;
}) {
  return (
    <Card>
      <CardContent class="space-y-4 pt-5">
        <div class="flex flex-wrap items-start justify-between gap-3">
          <div class="min-w-0">
            <div class="flex flex-wrap items-center gap-2">
              <p class="truncate font-medium">{props.domain.name}</p>
              <StatusBadge status={props.domain.status} />
            </div>
            <p class="mt-1 text-xs text-muted-foreground">
              <Show
                when={props.domain.status === "verified"}
                fallback={`Last checked ${formatDateTime(props.domain.last_checked_at)}`}
              >
                Verified {formatDateTime(props.domain.verified_at)}
              </Show>
            </p>
          </div>
          <Show when={can("domains:write")}>
            <div class="flex gap-2">
              <Show when={props.domain.status === "verified"}>
                <Button size="sm" variant="secondary" onClick={() => props.onAttach(props.domain)}>
                  Attach to projects
                </Button>
              </Show>
              <Button size="sm" variant="ghost" onClick={() => props.onDelete(props.domain)}>
                Delete
              </Button>
            </div>
          </Show>
        </div>
        <Show when={props.domain.status !== "verified"}>
          <DnsRecord domain={props.domain} onChange={props.onChange} />
        </Show>
        <Show when={props.domain.status === "verified"}>
          <ServingSettings
            name={props.domain.name}
            hsts={props.domain.hsts ?? false}
            redirect={props.domain.redirect ?? "none"}
            onChange={props.onChange}
          />
        </Show>
        <Show when={props.domain.attached.length > 0}>
          <div class="flex flex-wrap items-center gap-2">
            <span class="text-xs text-muted-foreground">Attached to</span>
            <For each={props.domain.attached}>
              {(a) => (
                <AttachedProject
                  domain={props.domain.name}
                  project={props.projects.get(a.project_id)}
                  projectId={a.project_id}
                  committed={a.committed}
                  onChange={props.onChange}
                />
              )}
            </For>
          </div>
        </Show>
      </CardContent>
    </Card>
  );
}

function AddDomain(props: { onAdded: () => void }) {
  const [name, setName] = createSignal("");
  const [method, setMethod] = createSignal<Method>("dns-txt");
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await api.post<Domain>("/v1/domains", { name: name().trim(), method: method() });
      toast(`${name().trim()} added`, {
        description: "Create the DNS record shown, then check.",
        tone: "success",
      });
      setName("");
      props.onAdded();
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Section title="Add a domain" description="One you own. You'll get one DNS record to create.">
      <form class="grid gap-4 sm:grid-cols-[1fr_12rem_auto] sm:items-start" onSubmit={submit}>
        <Field label="Domain" for="domain-name" error={error()}>
          <Input
            id="domain-name"
            required
            maxLength={253}
            autocomplete="off"
            spellcheck={false}
            placeholder="www.example.com"
            value={name()}
            onInput={(e) => setName(e.currentTarget.value.toLowerCase())}
          />
        </Field>
        <Field label="Prove it with" for="domain-method">
          <NativeSelect
            id="domain-method"
            value={method()}
            onChange={(e) => setMethod(e.currentTarget.value as Method)}
          >
            <option value="dns-txt">A TXT record</option>
            <option value="dns-cname">A CNAME record</option>
          </NativeSelect>
        </Field>
        <Button type="submit" class="sm:mt-6" loading={busy()} disabled={!name().trim()}>
          Add domain
        </Button>
      </form>
    </Section>
  );
}

// ── /domains ────────────────────────────────────────────────────────────────

export default function TeamDomains() {
  const [domains, { refetch }] = useLiveQuery(() => api.get<Domain[]>("/v1/domains"), topics);
  const [projects] = useLiveQuery(
    () => api.get<{ projects: ProjectSummary[] }>("/v1/projects"),
    projectTopics,
  );
  const projectList = () => (projects.error ? [] : (projects()?.projects ?? []));
  const byId = createMemo(() => new Map(projectList().map((p) => [p.id, p])));
  const [attaching, setAttaching] = createSignal<Domain | null>(null);
  const [deleting, setDeleting] = createSignal<Domain | null>(null);
  const [busy, setBusy] = createSignal(false);

  const remove = async () => {
    const domain = deleting();
    if (!domain) return;
    setBusy(true);
    try {
      await api.delete(path(domain.name));
      toast(`${domain.name} deleted`);
      setDeleting(null);
      refetch();
    } catch (error) {
      toast(
        refusalCode(error) === "still-attached"
          ? "Detach it from every project first"
          : "Could not delete the domain",
        { description: problemMessage(error), tone: "danger" },
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <PageHeader
        docs="platform/domains"
        local="0 domains ls"
        title="Domains"
        description="Custom domains for your projects. Prove you own one over DNS, then attach it."
        icon={<Globe class="h-4 w-4" />}
      />
      <Show when={can("domains:write")}>
        <AddDomain onAdded={refetch} />
      </Show>
      <Loaded resource={domains} subject="domains" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                icon={<Globe class="h-5 w-5" />}
                title="No domains yet"
                description="Add a domain you own and it shows up here with the record to create."
              />
            }
          >
            <div class="space-y-4">
              <For each={list()}>
                {(d) => (
                  <DomainCard
                    domain={d}
                    projects={byId()}
                    onAttach={setAttaching}
                    onDelete={setDeleting}
                    onChange={refetch}
                  />
                )}
              </For>
            </div>
          </Show>
        )}
      </Loaded>
      <div class="mt-6">
        <DnsProviders />
        <Certificates />
      </div>
      <AttachDialog
        domain={attaching()}
        projects={projectList()}
        onClose={() => setAttaching(null)}
        onAttached={refetch}
      />
      <Dialog
        open={deleting() !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        title={`Delete ${deleting()?.name ?? ""}?`}
        description={
          (deleting()?.attached.length ?? 0) > 0
            ? "It is still attached to projects; detach it from each one first."
            : "Its verification is dropped; adding it again starts over."
        }
        footer={
          <>
            <Button variant="secondary" onClick={() => setDeleting(null)}>
              Cancel
            </Button>
            <Button variant="destructive" loading={busy()} onClick={() => void remove()}>
              Delete
            </Button>
          </>
        }
      />
    </>
  );
}
