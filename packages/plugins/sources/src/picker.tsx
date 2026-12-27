import { api, problemMessage } from "@ever-one/plugin-sdk";
import { Button, Field, Input, NativeSelect } from "@ever-one/ui";
import { createEffect, createResource, createSignal, For, on, Show } from "solid-js";
import {
  buildHints,
  type Connection,
  childDirs,
  hostLabel,
  parentDir,
  type RefInfo,
  type SourceRepo,
  type TreeEntry,
} from "./model";

const q = encodeURIComponent;

/**
 * Browse a repository's directories at a branch (spec 029 decision 14, over `list_tree`) and pick
 * the one a resource builds from; each directory shows the build files it holds.
 */
function TreeBrowser(props: {
  connection: string;
  repo: string;
  branch: string;
  start: string;
  onPick: (dir: string) => void;
  onClose: () => void;
}) {
  const [dir, setDir] = createSignal(props.start);
  const [tree] = createResource(
    () => ({ connection: props.connection, repo: props.repo, branch: props.branch }),
    ({ connection, repo, branch }) =>
      api.get<TreeEntry[]>(
        `/v1/sources/connections/${q(connection)}/tree?repo=${q(repo)}&ref=${q(branch)}&limit=2000`,
      ),
  );
  const entries = () => (tree.error ? [] : (tree() ?? []));
  return (
    <fieldset class="space-y-3 rounded-md border border-border p-3">
      <legend class="sr-only">Directories</legend>
      <div class="flex flex-wrap items-center justify-between gap-2">
        <p class="font-mono text-xs">
          {props.repo}/{dir() || ""}
        </p>
        <div class="flex gap-2">
          <Button
            size="sm"
            variant="ghost"
            disabled={!dir()}
            onClick={() => setDir(parentDir(dir()))}
          >
            Up
          </Button>
          <Button size="sm" variant="ghost" onClick={() => props.onClose()}>
            Close
          </Button>
        </div>
      </div>
      <Show when={tree.error}>
        <p class="text-sm text-destructive">{problemMessage(tree.error)}</p>
      </Show>
      <Show when={tree.loading}>
        <p class="text-sm text-muted-foreground">Reading the repository…</p>
      </Show>
      <ul class="max-h-48 space-y-1 overflow-y-auto">
        <For each={childDirs(entries(), dir())}>
          {(child) => (
            <li>
              <button
                type="button"
                class="w-full rounded px-2 py-1 text-left font-mono text-xs hover:bg-muted focus-visible:outline focus-visible:outline-2"
                onClick={() => setDir(child)}
              >
                {child.slice(dir() ? dir().length + 1 : 0)}/
              </button>
            </li>
          )}
        </For>
      </ul>
      <Show when={buildHints(entries(), dir()).length > 0}>
        <p class="text-xs text-muted-foreground">Holds {buildHints(entries(), dir()).join(", ")}</p>
      </Show>
      <Button size="sm" onClick={() => props.onPick(dir())}>
        Build from {dir() ? dir() : "the root"}
      </Button>
    </fieldset>
  );
}

/** What the picker chose: a connection, a repository (`owner/name`) and a branch. */
export interface Picked {
  connection: string;
  repo: string;
  branch: string;
  root_dir: string;
}

/**
 * Pick a repository and a branch through one of the team's Git connections: the connection, then a
 * search over what it can read, then the branch (the repository's default first) and, for a
 * monorepo, the directory the resource builds from.
 */
export function SourcePicker(props: {
  connections: Connection[];
  initial?: Partial<Picked>;
  submitLabel: string;
  busy?: boolean;
  onPick: (picked: Picked) => void;
}) {
  const [connection, setConnection] = createSignal(
    props.initial?.connection ?? props.connections[0]?.id ?? "",
  );
  const [query, setQuery] = createSignal("");
  const [search, setSearch] = createSignal("");
  const [repo, setRepo] = createSignal(props.initial?.repo ?? "");
  const [branch, setBranch] = createSignal(props.initial?.branch ?? "");
  const [rootDir, setRootDir] = createSignal(props.initial?.root_dir ?? "");
  const [browsing, setBrowsing] = createSignal(false);

  const [repos] = createResource(
    () => (connection() ? { connection: connection(), search: search() } : null),
    ({ connection: id, search: text }) =>
      api.get<SourceRepo[]>(
        `/v1/sources/connections/${q(id)}/repos${text ? `?query=${q(text)}` : ""}`,
      ),
  );
  const [branches] = createResource(
    () => (connection() && repo() ? { connection: connection(), repo: repo() } : null),
    ({ connection: id, repo: name }) =>
      api.get<RefInfo[]>(`/v1/sources/connections/${q(id)}/branches?repo=${q(name)}`),
  );
  // A typed repository has no default branch from a listing: start on main or master if it has one.
  createEffect(
    on(
      () => branches(),
      (list) => {
        if (branch() || !list) return;
        const usual = list.find((b) => b.name === "main") ?? list.find((b) => b.name === "master");
        if (usual) setBranch(usual.name);
      },
    ),
  );
  // A newly chosen repository starts on its default branch.
  createEffect(
    on(repo, (name) => {
      const found = (repos() ?? []).find((r) => `${r.owner}/${r.name}` === name);
      if (found && !props.initial?.branch) setBranch(found.default_branch);
    }),
  );
  // What the connection lists; a plain Git server lists nothing and the path is typed.
  const listed = () => (repos.error ? [] : (repos() ?? []));
  const [typed, setTyped] = createSignal(props.initial?.repo ?? "");
  const takeTyped = () => {
    const path = typed()
      .trim()
      .replace(/^\/+|\/+$/g, "")
      .replace(/\.git$/, "");
    if (path !== repo()) {
      setRepo(path);
      setBranch("");
    }
  };
  const ready = () => Boolean(connection() && repo() && branch());

  return (
    <form
      class="space-y-4"
      onSubmit={(e) => {
        e.preventDefault();
        if (ready()) {
          props.onPick({
            connection: connection(),
            repo: repo(),
            branch: branch(),
            root_dir: rootDir(),
          });
        }
      }}
    >
      <Field label="Connection" for="source-connection">
        <NativeSelect
          id="source-connection"
          value={connection()}
          onChange={(e) => {
            setConnection(e.currentTarget.value);
            setRepo("");
            setBranch("");
          }}
        >
          <For each={props.connections}>
            {(c) => (
              <option value={c.id}>
                {c.label || c.login || c.id} ({hostLabel(c.host)})
              </option>
            )}
          </For>
        </NativeSelect>
      </Field>
      <div class="flex items-end gap-2">
        <div class="flex-1">
          <Field label="Find a repository" for="source-search" hint="Part of its name.">
            <Input
              id="source-search"
              value={query()}
              onInput={(e) => setQuery(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  setSearch(query().trim());
                }
              }}
            />
          </Field>
        </div>
        <Button variant="secondary" class="mb-[22px]" onClick={() => setSearch(query().trim())}>
          Search
        </Button>
      </div>
      <Show
        when={listed().length > 0}
        fallback={
          <Field
            label="Repository"
            for="source-repo-typed"
            hint={
              repos.loading
                ? "Reading what the connection can see…"
                : "This connection does not list repositories (or found none): type the path, such as acme/web, then pick its branch."
            }
            error={repos.error ? problemMessage(repos.error) : null}
          >
            <Input
              id="source-repo-typed"
              placeholder="owner/name"
              autocomplete="off"
              spellcheck={false}
              value={typed()}
              onInput={(e) => setTyped(e.currentTarget.value)}
              onBlur={() => takeTyped()}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  takeTyped();
                }
              }}
            />
          </Field>
        }
      >
        <Field label="Repository" for="source-repo">
          <NativeSelect
            id="source-repo"
            value={repo()}
            onChange={(e) => {
              setRepo(e.currentTarget.value);
              setBranch("");
            }}
          >
            <option value="">Choose a repository</option>
            <For each={listed()}>
              {(r) => (
                <option value={`${r.owner}/${r.name}`}>
                  {r.owner}/{r.name}
                  {r.private ? " (private)" : ""}
                </option>
              )}
            </For>
          </NativeSelect>
        </Field>
      </Show>
      <div class="grid gap-4 sm:grid-cols-2">
        <Field
          label="Branch"
          for="source-branch"
          error={branches.error ? problemMessage(branches.error) : null}
        >
          <NativeSelect
            id="source-branch"
            value={branch()}
            disabled={!repo()}
            onChange={(e) => setBranch(e.currentTarget.value)}
          >
            <option value="">{repo() ? "Choose a branch" : "Choose a repository first"}</option>
            <For each={branches.error ? [] : (branches() ?? [])}>
              {(b) => <option value={b.name}>{b.name}</option>}
            </For>
          </NativeSelect>
        </Field>
        <Field
          label="Directory (optional)"
          for="source-root"
          hint="For a repository with several apps: where this one lives, such as apps/web."
        >
          <div class="flex gap-2">
            <Input
              id="source-root"
              placeholder="apps/web"
              value={rootDir()}
              onInput={(e) => setRootDir(e.currentTarget.value)}
            />
            <Button
              variant="secondary"
              disabled={!(repo() && branch())}
              onClick={() => setBrowsing(!browsing())}
            >
              Browse
            </Button>
          </div>
        </Field>
      </div>
      <Show when={browsing() && repo() && branch()}>
        <TreeBrowser
          connection={connection()}
          repo={repo()}
          branch={branch()}
          start={rootDir()
            .trim()
            .replace(/^\/+|\/+$/g, "")}
          onPick={(dir) => {
            setRootDir(dir);
            setBrowsing(false);
          }}
          onClose={() => setBrowsing(false)}
        />
      </Show>
      <Button type="submit" loading={props.busy} disabled={!ready()}>
        {props.submitLabel}
      </Button>
    </form>
  );
}
