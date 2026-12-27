/**
 * Screen 1, the repository (spec 083 plan §8): one field, its address or a name. A name without `/`
 * searches public repositories (300 ms after the last key), on the host picked when several search;
 * "Continue" reads the repository (the server gives a whole detection at most a minute) and records
 * the flow. When the workspace has Git connections, "Your repositories" lists what each can read,
 * and a repository picked there is read through its connection.
 */
import { A, problemMessage } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  type Column,
  DataTable,
  Field,
  Input,
  NativeSelect,
  ProblemState,
  Skeleton,
  TabPanel,
  Tabs,
} from "@ever-one/ui";
import { createResource, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import { deployFlow, kindOf, sources, statusOf } from "./api";
import { list, record, text } from "./flow";
import { type Detected, detectedOf, GIT_SETTINGS } from "./model";

/** The wait after the last key before a name is searched. */
export const SEARCH_DEBOUNCE_MS = 300;

/** Whether what was typed is a name to search rather than an address. */
export const isName = (typed: string) => {
  const t = typed.trim();
  return t.length >= 2 && !/[/:@]/.test(t);
};

interface Found {
  repository: string;
  owner: string;
  name: string;
  branch: string;
}

/** A Git connection of the workspace that reads repositories (not a public-only one). */
interface Connection {
  id: string;
  host: string;
  label: string;
}

/** A repository a connection can read. */
interface Readable {
  owner: string;
  name: string;
  branch: string;
  private: boolean;
}

type Said = { text: string; href?: string; link?: string };

/** A refusal of the detection, in words, and where its fix is made. */
function refusal(error: unknown): Said {
  const kind = kindOf(error);
  switch (statusOf(error)) {
    case 401:
      return { text: "Your session ended: sign in again. Nothing was read." };
    case 403:
      return {
        text: "Reading a repository takes the permission deploy-flow:read (the action deploy-flow.detect). Ask a team admin for it.",
      };
    case 429:
      return { text: "Too many repositories read this minute: try again in a minute." };
    case 501:
      return { text: problemMessage(error) };
    case 503:
      return {
        text: "The Git host did not answer, or limits reads without an account: try again, or connect your account.",
        href: GIT_SETTINGS,
        link: "Connect a Git host",
      };
    default:
      return kind === null && statusOf(error) === null
        ? { text: "Ever One could not be reached: nothing was read." }
        : { text: problemMessage(error) };
  }
}

/** What a refusal says, with the link to its fix. */
function SaidAlert(props: { said: Said | null }) {
  return (
    <Show when={props.said}>
      {(s) => (
        <Alert tone="danger">
          {s().text}
          <Show when={s().href}>
            {(href) => (
              <>
                {" "}
                <A href={href()} class="font-medium underline-offset-4 hover:underline">
                  {s().link}
                </A>
              </>
            )}
          </Show>
        </Alert>
      )}
    </Show>
  );
}

export function RepositoryStep(props: { onDetected: (detected: Detected) => void }) {
  // The connections that read repositories; none (or none readable) shows no "Your repositories".
  const [connections] = createResource(async (): Promise<Connection[]> => {
    const answer = await sources.connections();
    if (answer === null) return [];
    return list(answer)
      .map(record)
      .filter((c) => text(c.status) === "ok" && text(c.kind) !== "none" && text(c.id))
      .map((c) => ({
        id: text(c.id),
        host: text(c.host),
        label: text(c.label) || text(c.login) || text(c.host),
      }));
  });
  const [tab, setTab] = createSignal("address");
  const readable = () => connections() ?? [];

  return (
    <Show when={readable().length > 0} fallback={<AddressStep onDetected={props.onDetected} />}>
      <Tabs
        value={tab()}
        onChange={setTab}
        tabs={[
          { value: "address", label: "Address or search" },
          { value: "yours", label: "Your repositories" },
        ]}
      >
        <TabPanel value="address" class="pt-4">
          <AddressStep onDetected={props.onDetected} />
        </TabPanel>
        <TabPanel value="yours" class="pt-4">
          <YourRepositories connections={readable()} onDetected={props.onDetected} />
        </TabPanel>
      </Tabs>
    </Show>
  );
}

/** The address field, and the public search of a name typed in it. */
function AddressStep(props: { onDetected: (detected: Detected) => void }) {
  const [address, setAddress] = createSignal("");
  const [query, setQuery] = createSignal("");
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));
  const typed = (value: string) => {
    setAddress(value);
    setSaid(null);
    clearTimeout(timer);
    timer = setTimeout(() => setQuery(isName(value) ? value.trim() : ""), SEARCH_DEBOUNCE_MS);
  };
  // The hosts that search, the one a search without a host tries first at the top (plan §8).
  const [hosts] = createResource(async () => {
    const answer = await deployFlow.searchHosts();
    if (answer === null) return [];
    return list(record(answer).hosts)
      .map(record)
      .map((h) => ({ id: text(h.id), label: text(h.label) || text(h.id) }))
      .filter((h) => h.id);
  });
  const [host, setHost] = createSignal("");
  const [found, { refetch }] = createResource(
    () => (query() ? { q: query(), host: host() } : null),
    async ({ q, host }): Promise<Found[]> => {
      const answer = record(await deployFlow.search(q, host || undefined));
      return list(answer.repositories).map((raw) => {
        const r = record(raw);
        return {
          repository: text(r.repository),
          owner: text(r.owner),
          name: text(r.name),
          branch: text(r.default_branch),
        };
      });
    },
  );

  const [reading, setReading] = createSignal(false);
  const [said, setSaid] = createSignal<Said | null>(null);
  const detect = async (event?: Event) => {
    event?.preventDefault();
    const repository = address().trim();
    if (!repository || reading()) return;
    setReading(true);
    setSaid(null);
    try {
      const detected = detectedOf(await deployFlow.detect(repository));
      if (!detected.found) {
        setSaid({
          text: "Not found, or private: connect the Git host that holds it, then continue again.",
          href: GIT_SETTINGS,
          link: "Connect a Git host",
        });
        return;
      }
      props.onDetected(detected);
    } catch (error) {
      setSaid(refusal(error));
    } finally {
      setReading(false);
    }
  };

  const searchState = () => {
    if (!query()) return "idle";
    if (found.loading) return "searching";
    if (found.error) {
      const kind = kindOf(found.error);
      if (kind === "search-rate-limited" || kind === "host-unavailable") return "limited";
      if (kind === "host-unsupported") return "unsupported";
      return "error";
    }
    return (found() ?? []).length > 0 ? "results" : "none";
  };
  /**
   * What the live region says of the search: its state in a few words, never the list itself, which
   * a screen reader would read whole at each change.
   */
  const announced = () => {
    switch (searchState()) {
      case "searching":
        return "Searching";
      case "results": {
        const n = (found() ?? []).length;
        return n === 1 ? "1 public repository found" : `${n} public repositories found`;
      }
      case "none":
        return "No public repository found";
      case "limited":
        return "Search limited by the Git host";
      case "unsupported":
        return "Search is not available here";
      case "error":
        return "Search failed";
      default:
        return "";
    }
  };
  const pick = (repo: Found) => {
    setAddress(repo.repository);
    setQuery("");
    document.getElementById("repository")?.focus();
  };
  const columns: Column<Found>[] = [
    {
      id: "name",
      header: "Repository",
      card: "title",
      cell: (repo) => (
        <button
          type="button"
          class="break-all text-left font-medium text-primary underline-offset-4 hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:min-h-11"
          onClick={() => pick(repo)}
        >
          {repo.owner}/{repo.name}
        </button>
      ),
    },
    { id: "branch", header: "Default branch", cell: (repo) => repo.branch || "—" },
    { id: "visibility", header: "Visibility", cell: () => "public" },
  ];

  return (
    <form class="space-y-4" onSubmit={(e) => void detect(e)}>
      <Field
        label="Repository address or name"
        for="repository"
        hint="An address (https://git.example.com/acme/shop), host:owner/name, an image, or a name to search public repositories."
      >
        <Input
          id="repository"
          autofocus
          autocomplete="off"
          spellcheck={false}
          value={address()}
          onInput={(e) => typed(e.currentTarget.value)}
        />
      </Field>
      <Show when={(hosts() ?? []).length > 1}>
        <Field label="Git host to search" for="search-host">
          <NativeSelect
            id="search-host"
            value={host() || (hosts()?.[0]?.id ?? "")}
            onChange={(e) => setHost(e.currentTarget.value)}
          >
            <For each={hosts()}>{(h) => <option value={h.id}>{h.label}</option>}</For>
          </NativeSelect>
        </Field>
      </Show>
      <p class="sr-only" aria-live="polite" data-testid="search-said">
        {announced()}
      </p>
      <div>
        <Switch>
          <Match when={searchState() === "searching"}>
            <div class="space-y-2" aria-hidden="true">
              <Skeleton class="h-9 w-full" />
              <Skeleton class="h-9 w-full" />
              <Skeleton class="h-9 w-2/3" />
            </div>
          </Match>
          <Match when={searchState() === "results"}>
            <DataTable
              caption="Public repositories"
              rows={found() ?? []}
              columns={columns}
              rowKey={(repo) => repo.repository}
            />
          </Match>
          <Match when={searchState() === "none"}>
            <p class="text-sm text-muted-foreground">
              Nothing public matches. Paste the address, or{" "}
              <A href={GIT_SETTINGS} class="text-primary underline-offset-4 hover:underline">
                connect a Git host
              </A>
              .
            </p>
          </Match>
          <Match when={searchState() === "limited"}>
            <p class="text-sm text-muted-foreground">
              The host limits reads without an account.{" "}
              <A href={GIT_SETTINGS} class="text-primary underline-offset-4 hover:underline">
                Connect your account
              </A>
              , or paste the address.
            </p>
          </Match>
          <Match when={searchState() === "unsupported"}>
            <p class="text-sm text-muted-foreground">
              No Git host here searches public repositories: paste the address.
            </p>
          </Match>
          <Match when={searchState() === "error"}>
            <ProblemState
              class="py-4"
              error={found.error}
              subject="public repositories"
              onRetry={() => void refetch()}
            />
          </Match>
        </Switch>
      </div>
      <SaidAlert said={said()} />
      <div class="flex flex-wrap items-center gap-3">
        <Button type="submit" loading={reading()} disabled={!address().trim()}>
          Continue
        </Button>
        <Show when={reading()}>
          <span class="text-sm text-muted-foreground">
            Reading the repository, at most a minute
          </span>
        </Show>
      </div>
    </form>
  );
}

/**
 * The repositories a connection of the workspace can read, filtered by name; one picked is read
 * through that connection, so a private one is read and the plan registers push to deploy.
 */
function YourRepositories(props: {
  connections: Connection[];
  onDetected: (detected: Detected) => void;
}) {
  const [connection, setConnection] = createSignal(props.connections[0]?.id ?? "");
  const [filter, setFilter] = createSignal("");
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));
  const [repos, { refetch }] = createResource(
    () => (connection() ? { connection: connection(), query: filter() } : null),
    async ({ connection, query }): Promise<Readable[]> =>
      list(await sources.repos(connection, query)).map((raw) => {
        const r = record(raw);
        return {
          owner: text(r.owner),
          name: text(r.name),
          branch: text(r.default_branch),
          private: r.private === true,
        };
      }),
  );
  const host = () => props.connections.find((c) => c.id === connection())?.host ?? "";
  const addressOf = (repo: Readable) => `${host()}:${repo.owner}/${repo.name}`;

  const [reading, setReading] = createSignal<string | null>(null);
  const [said, setSaid] = createSignal<Said | null>(null);
  const deploy = async (repo: Readable) => {
    if (reading()) return;
    const repository = addressOf(repo);
    setReading(repository);
    setSaid(null);
    try {
      const detected = detectedOf(await deployFlow.detect(repository, connection()));
      if (!detected.found) {
        setSaid({ text: "This connection no longer reads that repository: pick another." });
        return;
      }
      props.onDetected(detected);
    } catch (error) {
      setSaid(refusal(error));
    } finally {
      setReading(null);
    }
  };
  const columns: Column<Readable>[] = [
    {
      id: "name",
      header: "Repository",
      card: "title",
      cell: (repo) => (
        <span class="break-all font-medium">
          {repo.owner}/{repo.name}
        </span>
      ),
    },
    { id: "branch", header: "Default branch", cell: (repo) => repo.branch || "—" },
    {
      id: "visibility",
      header: "Visibility",
      cell: (repo) => (repo.private ? "private" : "public"),
    },
    {
      id: "deploy",
      header: "Deploy",
      hideHeader: true,
      align: "right",
      cell: (repo) => (
        <Button
          size="sm"
          variant="secondary"
          loading={reading() === addressOf(repo)}
          disabled={reading() !== null}
          onClick={() => void deploy(repo)}
        >
          Deploy<span class="sr-only"> {`${repo.owner}/${repo.name}`}</span>
        </Button>
      ),
    },
  ];

  return (
    <div class="space-y-4">
      <div class="grid gap-3 @xl/main:grid-cols-2">
        <Show when={props.connections.length > 1}>
          <Field label="Connection" for="connection">
            <NativeSelect
              id="connection"
              value={connection()}
              onChange={(e) => setConnection(e.currentTarget.value)}
            >
              <For each={props.connections}>
                {(c) => (
                  <option value={c.id}>
                    {c.label === c.host ? c.host : `${c.label} (${c.host})`}
                  </option>
                )}
              </For>
            </NativeSelect>
          </Field>
        </Show>
        <Field label="Filter by name" for="repo-filter">
          <Input
            id="repo-filter"
            autocomplete="off"
            spellcheck={false}
            onInput={(e) => {
              const value = e.currentTarget.value;
              clearTimeout(timer);
              timer = setTimeout(() => setFilter(value.trim()), SEARCH_DEBOUNCE_MS);
            }}
          />
        </Field>
      </div>
      <Switch>
        <Match when={repos.error}>
          <ProblemState
            class="py-4"
            error={repos.error}
            subject="this connection's repositories"
            onRetry={() => void refetch()}
          />
        </Match>
        <Match when={repos.loading}>
          <div class="space-y-2" aria-hidden="true">
            <Skeleton class="h-9 w-full" />
            <Skeleton class="h-9 w-full" />
          </div>
        </Match>
        <Match when={(repos() ?? []).length === 0}>
          <p class="text-sm text-muted-foreground">
            {filter()
              ? "No repository of this connection matches."
              : "This connection reads no repository."}
          </p>
        </Match>
        <Match when={(repos() ?? []).length > 0}>
          <DataTable
            caption="Your repositories"
            rows={repos() ?? []}
            columns={columns}
            rowKey={addressOf}
          />
        </Match>
      </Switch>
      <SaidAlert said={said()} />
      <Show when={reading()}>
        <p class="text-sm text-muted-foreground">Reading the repository, at most a minute</p>
      </Show>
    </div>
  );
}
