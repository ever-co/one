import {
  A,
  api,
  can,
  gitNote,
  problemMessage,
  useLiveQuery,
  useNavigate,
  useParams,
} from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  buttonVariants,
  Card,
  CardContent,
  type Column,
  ConfirmByName,
  Copyable,
  DataTable,
  EmptyState,
  Field,
  Input,
  Loaded,
  type MenuItem,
  NativeSelect,
  PageHeader,
  Section,
  StatusChip,
  Switch,
  toast,
} from "@ever-one/ui";
import Layers from "lucide-solid/icons/layers";
import Lock from "lucide-solid/icons/lock";
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { resourceHref } from "../form";
import { PlacementPicker, targets } from "../placement";
import { placedOn } from "../rollout";
import {
  type Environment,
  environments,
  labelList,
  PROJECT_NOT_FOUND,
  q,
  type Resource,
  resources,
  topics,
} from "../shared";
import { byEnvironment, compareEnvironments, countByGroup, type Difference } from "../summary";

const KIND_WORDS: Record<string, string> = {
  production: "Production",
  preview: "Preview",
  development: "Development",
  custom: "Custom",
};

/**
 * Two environments side by side (spec 046 decision 8): what one has and the other does not, and
 * where the same resource runs a different image or replica count. Read from the resources' specs.
 */
function Compare(props: { slug: string; envs: Environment[]; resources: Resource[] }) {
  const navigate = useNavigate();
  const names = () => props.envs.map((e) => e.name);
  const [left, setLeft] = createSignal(
    props.envs.find((e) => e.kind === "production")?.name ?? props.envs[0]?.name ?? "",
  );
  const [right, setRight] = createSignal(props.envs.find((e) => e.name !== left())?.name ?? "");
  const [same, setSame] = createSignal(false);
  const rows = createMemo(() => {
    const of = (env: string) => props.resources.filter((r) => r.environment === env);
    return compareEnvironments(of(left()), of(right()));
  });
  const shown = () => rows().filter((r) => same() || r.state !== "same");
  // The environments a row's resource is in, in the order From, To.
  const inEnvs = (row: Difference) =>
    row.state === "left" ? [left()] : row.state === "right" ? [right()] : [left(), right()];
  const ORDER: Record<Difference["state"], number> = { differs: 0, left: 1, right: 2, same: 3 };
  const columns: Column<Difference>[] = [
    {
      id: "name",
      header: "Resource",
      card: "title",
      sortBy: (row) => row.name,
      cell: (row) => (
        <A
          href={resourceHref(props.slug, inEnvs(row)[0] ?? left(), row.name)}
          class="font-medium hover:text-primary hover:underline"
        >
          {row.name}
        </A>
      ),
    },
    { id: "kind", header: "Kind", sortBy: (row) => row.kind, cell: (row) => row.kind },
    {
      id: "difference",
      header: "Difference",
      sortBy: (row) => ORDER[row.state],
      cell: (row) => (
        <Show
          when={row.state === "differs"}
          fallback={
            <StatusChip
              tone={row.state === "same" ? "success" : "info"}
              label={
                row.state === "same" ? "Same" : `Only in ${row.state === "left" ? left() : right()}`
              }
            />
          }
        >
          <span class="flex flex-col gap-0.5">
            <For each={row.changes}>{(change) => <span class="font-mono">{change}</span>}</For>
          </span>
        </Show>
      ),
    },
  ];
  const menu = (row: Difference): MenuItem[] =>
    inEnvs(row).map((env) => ({
      label: `Open in ${env}`,
      onSelect: () => navigate(resourceHref(props.slug, env, row.name)),
    }));
  return (
    <Section
      title="Compare environments"
      description="What one environment runs and the other does not, and where the same resource differs."
    >
      <div class="mb-4 flex flex-wrap items-end gap-3">
        <div class="min-w-40">
          <Field label="From" for="compare-left">
            <NativeSelect
              id="compare-left"
              value={left()}
              onChange={(e) => setLeft(e.currentTarget.value)}
            >
              <For each={names()}>{(n) => <option value={n}>{n}</option>}</For>
            </NativeSelect>
          </Field>
        </div>
        <div class="min-w-40">
          <Field label="To" for="compare-right">
            <NativeSelect
              id="compare-right"
              value={right()}
              onChange={(e) => setRight(e.currentTarget.value)}
            >
              <For each={names()}>{(n) => <option value={n}>{n}</option>}</For>
            </NativeSelect>
          </Field>
        </div>
        <div class="pb-2">
          <Switch checked={same()} onChange={setSame} label="Show identical" />
        </div>
      </div>
      <Show
        when={left() !== right()}
        fallback={<p class="text-sm text-muted-foreground">Pick two different environments.</p>}
      >
        <Show
          when={shown().length > 0}
          fallback={
            <p class="text-sm text-muted-foreground">
              <Show when={rows().length > 0} fallback="Neither environment has resources.">
                {left()} and {right()} run the same resources with the same images and replicas.
              </Show>
            </p>
          }
        >
          <DataTable
            rows={shown()}
            columns={columns}
            caption={`Differences between ${left()} and ${right()}`}
            rowName={(row) => row.name}
            rowMenu={menu}
          />
        </Show>
      </Show>
    </Section>
  );
}

// ── /projects/:projectId/environments ───────────────────────────────────────

function EnvironmentList(props: { slug: string }) {
  const [list, { refetch }] = useLiveQuery(() => environments(props.slug), topics);
  // Every resource of the project, for each environment's counts and the comparison.
  const [all] = useLiveQuery(() => resources(props.slug, {}), topics);
  const grouped = () => byEnvironment(all.error ? [] : (all() ?? []));
  const [name, setName] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const canManage = () => can("resources:environments");
  // Someone who may not read compute sees a placement as its target's id.
  const [targetList] = createResource(() => targets().catch(() => []));

  /** Sets (or clears) where new resources of the environment are placed. */
  const place = async (env: Environment, target: string) => {
    try {
      await api.patch(`/v1/resources/environments/${q(env.id)}`, {
        default_placement: target ? { target } : null,
      });
      toast(
        target ? `New resources in ${env.name} are placed there` : `${env.name} has no default`,
        { tone: "success", description: "Resources that are already placed stay where they are." },
      );
    } catch (e) {
      toast("Not changed", { tone: "danger", description: problemMessage(e) });
    }
    // Either way the select shows what is saved.
    refetch();
  };

  const create = async (wanted: string) => {
    setBusy(true);
    try {
      const env = await api.post<Environment>("/v1/resources/environments", {
        project: props.slug,
        name: wanted,
      });
      toast(`Environment ${env.name} created`, { tone: "success", description: gitNote(env.git) });
      setName("");
      refetch();
    } catch (e) {
      toast("Not created", { tone: "danger", description: problemMessage(e) });
    }
    setBusy(false);
  };

  const [deleting, setDeleting] = createSignal<Environment | null>(null);
  const remove = async (env: Environment) => {
    try {
      const gone = await api.delete<{ git?: Environment["git"] }>(
        `/v1/resources/environments/${q(env.id)}`,
      );
      toast(`Environment ${env.name} deleted`, {
        tone: "success",
        description: gitNote(gone?.git),
      });
      refetch();
      return true;
    } catch (e) {
      toast("Not deleted", { tone: "danger", description: problemMessage(e) });
      return false;
    }
  };

  const toggle = async (env: Environment) => {
    try {
      await api.patch(`/v1/resources/environments/${q(env.id)}`, { protected: !env.protected });
      refetch();
    } catch (e) {
      toast("Not changed", { tone: "danger", description: problemMessage(e) });
    }
  };

  return (
    <Loaded resource={list} subject="environments" onRetry={refetch} notFound={PROJECT_NOT_FOUND}>
      {(envs) => (
        <>
          <Show
            when={envs().length > 0}
            fallback={
              <EmptyState
                icon={<Layers class="h-5 w-5" />}
                title="No environments"
                description="Every project gets production, preview and development. Add a custom one, such as staging, for anything in between."
                action={
                  <Show when={canManage()}>
                    <Button onClick={() => void create("staging")}>Add staging</Button>
                  </Show>
                }
                local={`ever-one env create --project ${props.slug} staging`}
                docs={{ page: "platform/environments" }}
              />
            }
          >
            <ul class="mb-6 grid gap-4 @3xl/main:grid-cols-2 @6xl/main:grid-cols-3">
              <For each={envs()}>
                {(env) => {
                  const items = () => grouped().get(env.name) ?? [];
                  const counts = () => countByGroup(items());
                  return (
                    <li>
                      <Card class="flex h-full flex-col">
                        <CardContent class="flex flex-1 flex-col gap-3 pt-5">
                          <div class="flex flex-wrap items-center gap-2">
                            <h2 class="text-base font-semibold">{env.name}</h2>
                            <Badge>{KIND_WORDS[env.kind] ?? env.kind}</Badge>
                            <Show when={env.protected}>
                              <Badge tone="warning">
                                <Lock class="h-3 w-3" /> Protected
                              </Badge>
                            </Show>
                          </div>
                          <div class="flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground">
                            <Show when={items().length > 0} fallback={<span>No resources</span>}>
                              <span>
                                {items().length} resource{items().length === 1 ? "" : "s"}
                              </span>
                              <Show when={counts().running > 0}>
                                <StatusChip tone="success" label={`${counts().running} running`} />
                              </Show>
                              <Show when={counts().attention > 0}>
                                <StatusChip tone="danger" label={`${counts().attention} failing`} />
                              </Show>
                              <Show when={counts().waiting > 0}>
                                <StatusChip
                                  tone="neutral"
                                  icon="dashed"
                                  label={`${counts().waiting} waiting for a target`}
                                />
                              </Show>
                            </Show>
                          </div>
                          <dl class="space-y-1 text-xs">
                            <div class="flex justify-between gap-3">
                              <dt class="text-muted-foreground">Defined in</dt>
                              <dd>{env.source === "ever.yml" ? "ever.yml" : "Ever One"}</dd>
                            </div>
                          </dl>
                          {/* Where new resources of the environment are placed (spec 024 / H03). */}
                          <div class="space-y-1 text-xs">
                            <Show
                              when={canManage()}
                              fallback={
                                <p class="flex justify-between gap-3">
                                  <span class="text-muted-foreground">New resources run on</span>
                                  <span class="truncate font-mono">
                                    {placedOn(env.default_placement, targetList() ?? []) ??
                                      "no default target"}
                                  </span>
                                </p>
                              }
                            >
                              <label class="text-muted-foreground" for={`env-placement-${env.id}`}>
                                New resources run on
                              </label>
                              <PlacementPicker
                                id={`env-placement-${env.id}`}
                                value={env.default_placement?.target ?? ""}
                                targets={targetList() ?? []}
                                none="No default target"
                                onChange={(target) => void place(env, target)}
                              />
                            </Show>
                          </div>
                          <Show when={labelList(env.labels).length > 0}>
                            <div class="flex flex-wrap gap-1">
                              <For each={labelList(env.labels)}>{(l) => <Badge>{l}</Badge>}</For>
                            </div>
                          </Show>
                          <Copyable value={env.id} label="environment id" />
                          <div class="mt-auto flex flex-wrap items-center gap-2 border-t border-border pt-3">
                            <A
                              href={`/projects/${q(props.slug)}/resources?env=${q(env.name)}`}
                              class={buttonVariants({ variant: "secondary", size: "sm" })}
                            >
                              Resources
                              <span class="sr-only"> in {env.name}</span>
                            </A>
                            <Show when={can("approvals:read")}>
                              <A
                                href={`/approvals/rules/${env.id}`}
                                class={buttonVariants({ variant: "ghost", size: "sm" })}
                              >
                                Approvals
                                <span class="sr-only"> of {env.name}</span>
                              </A>
                            </Show>
                            <Show when={canManage()}>
                              <Button size="sm" variant="ghost" onClick={() => void toggle(env)}>
                                {env.protected ? "Unprotect" : "Protect"}
                                <span class="sr-only"> {env.name}</span>
                              </Button>
                              <Show when={env.kind === "custom"}>
                                <Button size="sm" variant="ghost" onClick={() => setDeleting(env)}>
                                  Delete
                                  <span class="sr-only"> {env.name}</span>
                                </Button>
                              </Show>
                            </Show>
                          </div>
                        </CardContent>
                      </Card>
                    </li>
                  );
                }}
              </For>
            </ul>
            <Show when={envs().length > 1}>
              <Compare slug={props.slug} envs={envs()} resources={all.error ? [] : (all() ?? [])} />
            </Show>
          </Show>
          <Show when={canManage()}>
            <Section
              title="Add an environment"
              description="A custom environment, such as staging: [a-z][a-z0-9-], up to 31 characters. On an Ever Zero project it is committed to ever.yml first."
            >
              <form
                class="flex max-w-xl flex-wrap items-end gap-3"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (name().trim()) void create(name().trim());
                }}
              >
                <div class="min-w-56 flex-1">
                  <Field label="Name" for="env-name">
                    <Input
                      id="env-name"
                      placeholder="staging"
                      value={name()}
                      onInput={(e) => setName(e.currentTarget.value)}
                    />
                  </Field>
                </div>
                <Button type="submit" loading={busy()} disabled={!name().trim()}>
                  Add
                </Button>
                <Show when={!envs().some((e) => e.name === "staging")}>
                  <Button variant="ghost" type="button" onClick={() => void create("staging")}>
                    Add staging
                  </Button>
                </Show>
              </form>
            </Section>
          </Show>
          <Show when={deleting()}>
            {(env) => (
              <ConfirmByName
                open
                onOpenChange={(open) => {
                  if (!open) setDeleting(null);
                }}
                title={`Delete the environment ${env().name}?`}
                name={env().name}
                cli={`ever-one env delete ${env().id}`}
                onConfirm={() => remove(env())}
              >
                <p>
                  Only an environment that holds no resources can be deleted; move or delete its
                  resources first. Deleting an environment cannot be undone.
                </p>
                <Show when={env().source === "ever.yml"}>
                  <p>It is removed from ever.yml in the project's repository first.</p>
                </Show>
              </ConfirmByName>
            )}
          </Show>
        </>
      )}
    </Loaded>
  );
}

export default function ProjectEnvironments() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        docs="platform/environments"
        local="ever-one env list --project <project>"
        title="Environments"
        description="Production, preview, development and the custom environments of this project."
        icon={<Layers class="h-4 w-4" />}
      />
      <Show when={params.projectId} keyed>
        {(slug) => <EnvironmentList slug={slug} />}
      </Show>
    </>
  );
}
