import {
  A,
  api,
  can,
  problemMessage,
  useLiveQuery,
  useParams,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  buttonVariants,
  Card,
  CardContent,
  ConfirmByName,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Tabs,
  toast,
} from "@ever-one/ui";
import Boxes from "lucide-solid/icons/boxes";
import Download from "lucide-solid/icons/download";
import Plus from "lucide-solid/icons/plus";
import Trash from "lucide-solid/icons/trash";
import { createResource, createSignal, For, Show } from "solid-js";
import { CreateDialog } from "../create-dialog";
import { exportManifest, ImportDialog } from "../import-dialog";
import { cardOffer } from "../model";
import { PlaceDialog, PlanDialog, targets } from "../placement";
import { placedOn, rolloutNote, type TargetOption } from "../rollout";
import {
  environments,
  type Kind,
  kinds,
  labelList,
  PROJECT_NOT_FOUND,
  parseLabels,
  q,
  type Resource,
  ResourceHeader,
  resourceHref,
  resources,
  topics,
} from "../shared";

// ── /projects/:projectId/resources ──────────────────────────────────────────

/** Asks for the resource's name before it is deleted, and says what a delete means. */
function DeleteDialog(props: {
  resource: Resource | null;
  dataBearing: boolean;
  onClose: (deleted: boolean) => void;
}) {
  const remove = async (resource: Resource) => {
    try {
      // For a kind that holds data the typed name is also the consent to destroy it unexported, and
      // goes with it (`confirm`).
      await api.delete(
        `/v1/resources/${q(resource.id)}${
          props.dataBearing ? `?no_export=true&confirm=${q(resource.name)}` : ""
        }`,
      );
      toast(`${resource.name} deleted`, {
        tone: "success",
        description: "It stays under Deleted for 7 days and can be restored from there.",
      });
      props.onClose(true);
      return true;
    } catch (e) {
      toast("Not deleted", { tone: "danger", description: problemMessage(e) });
      return false;
    }
  };
  return (
    <Show when={props.resource}>
      {(resource) => (
        <ConfirmByName
          open
          onOpenChange={(open) => {
            if (!open) props.onClose(false);
          }}
          title={`Delete ${resource().name}?`}
          name={resource().name}
          cli={`ever-one resources delete ${resource().id}`}
          onConfirm={() => remove(resource())}
        >
          <p>
            The {resource().kind} <span class="font-medium text-foreground">{resource().name}</span>{" "}
            in {resource().environment} stops being part of this project. You can restore it for 7
            days; after that it is purged for good.
          </p>
          <Show when={props.dataBearing}>
            <p class="text-destructive">
              This kind holds data. The data is destroyed when the resource is purged: export it
              first if you need it.
            </p>
          </Show>
        </ConfirmByName>
      )}
    </Show>
  );
}

function ResourceCard(props: {
  slug: string;
  resource: Resource;
  /** The kinds, once read: until then the card offers nothing that acts. */
  kinds: readonly Kind[] | null;
  targets: readonly TargetOption[];
  onDelete: (resource: Resource) => void;
  onChange: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const [placing, setPlacing] = createSignal(false);
  const [planning, setPlanning] = createSignal(false);
  const deleted = () => Boolean(props.resource.deleted_at);
  // What it offers, by the Settings tab's rule: a Zero site runs on the Zero runtime and a
  // resource managed elsewhere runs where it was found; neither is placed or rolled out here, and
  // the latter is not deleted or restored by hand either.
  const offer = () => cardOffer(props.resource, props.kinds);
  const placeable = () => offer().placement;
  const target = () => placedOn(props.resource.placement, props.targets);
  const note = () => rolloutNote(props.resource.status.conditions);
  const restore = async () => {
    setBusy(true);
    try {
      await api.post(`/v1/resources/${q(props.resource.id)}/restore`, {});
      toast(`${props.resource.name} restored`, { tone: "success" });
      props.onChange();
    } catch (e) {
      toast("Not restored", { tone: "danger", description: problemMessage(e) });
    }
    setBusy(false);
  };
  return (
    <Card>
      <CardContent class="space-y-2 pt-5">
        <ResourceHeader
          resource={props.resource}
          actions={
            <Show
              when={deleted()}
              fallback={
                <div class="flex flex-wrap items-center justify-end gap-1">
                  <A
                    href={resourceHref(props.slug, props.resource.environment, props.resource.name)}
                    class={buttonVariants({ variant: "secondary", size: "sm" })}
                  >
                    Open
                    <span class="sr-only">
                      {" "}
                      {props.resource.name} in {props.resource.environment}
                    </span>
                  </A>
                  <Show when={placeable() && props.resource.placement}>
                    <Button size="sm" variant="secondary" onClick={() => setPlanning(true)}>
                      Plan and roll out
                    </Button>
                  </Show>
                  <Show when={placeable() && can("resources:write")}>
                    <Button size="sm" variant="ghost" onClick={() => setPlacing(true)}>
                      {props.resource.placement ? "Move" : "Place"}
                    </Button>
                  </Show>
                  <Show when={can("resources:delete") && offer().remove}>
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() => props.onDelete(props.resource)}
                    >
                      Delete
                    </Button>
                  </Show>
                </div>
              }
            >
              <Show when={can("resources:write") && offer().restore}>
                <Button
                  size="sm"
                  variant="secondary"
                  loading={busy()}
                  onClick={() => void restore()}
                >
                  Restore
                </Button>
              </Show>
            </Show>
          }
        />
        <Show when={offer().placementNote}>
          <p class="text-xs text-muted-foreground">
            <Show when={target()} fallback="Not placed on a target yet.">
              {(name) => <>Runs on {name()}</>}
            </Show>
          </p>
          <Show when={note()}>
            {(n) => (
              <p
                class={
                  n().tone === "danger"
                    ? "text-xs text-destructive"
                    : "text-xs text-muted-foreground"
                }
              >
                {n().text}
              </p>
            )}
          </Show>
        </Show>
        <Show when={placing()}>
          <PlaceDialog
            resource={props.resource}
            targets={props.targets}
            onClose={(moved) => {
              setPlacing(false);
              if (moved) props.onChange();
            }}
          />
        </Show>
        <Show when={planning()}>
          <PlanDialog
            resource={props.resource}
            canDeploy={can("deployments:create")}
            onClose={(started) => {
              setPlanning(false);
              if (started) props.onChange();
            }}
          />
        </Show>
        <Show when={deleted()}>
          <p class="text-xs text-muted-foreground">
            Deleted {formatDateTime(props.resource.deleted_at ?? "")}
            <Show when={props.resource.purge_after}>
              {(at) => <> · purged for good on {formatDateTime(at())}</>}
            </Show>
          </p>
        </Show>
        <Show when={labelList(props.resource.labels).length > 0}>
          <div class="flex flex-wrap gap-1">
            <For each={labelList(props.resource.labels)}>{(l) => <Badge>{l}</Badge>}</For>
          </div>
        </Show>
      </CardContent>
    </Card>
  );
}

function ResourceList(props: { slug: string }) {
  // The environment and the view live in the URL, so a filtered list can be shared.
  const [search, setSearch] = useSearchParams<{ env?: string; view?: string }>();
  const environment = () => (typeof search.env === "string" ? search.env : "");
  const deleted = () => search.view === "deleted";
  const [selector, setSelector] = createSignal("");
  const [importing, setImporting] = createSignal(false);
  const [creating, setCreating] = createSignal(false);
  const [deleting, setDeleting] = createSignal<Resource | null>(null);
  const [envs, { refetch: refetchEnvs }] = createResource(() => environments(props.slug));
  const [kindList] = createResource(kinds);
  // Someone who may not read compute sees a placement as its target's id.
  const [targetList] = createResource(() => targets().catch(() => []));
  const [list, { refetch }] = useLiveQuery(
    () =>
      resources(props.slug, {
        environment: environment(),
        labels: selector(),
        deleted: deleted(),
      }),
    topics,
  );
  const labelsValid = () => parseLabels(selector()) !== null;
  const filtered = () => Boolean(environment() || selector());
  const dataBearing = (kind: string) =>
    (kindList.error ? [] : (kindList() ?? [])).some((k: Kind) => k.id === kind && k.data_bearing);

  return (
    <>
      <div class="mb-4 flex flex-wrap items-end gap-3">
        <div class="min-w-44">
          <Field label="Environment" for="resource-env">
            <NativeSelect
              id="resource-env"
              value={environment()}
              onChange={(e) => setSearch({ env: e.currentTarget.value || undefined })}
            >
              <option value="">All environments</option>
              <For each={envs.error ? [] : (envs() ?? [])}>
                {(e) => <option value={e.name}>{e.name}</option>}
              </For>
            </NativeSelect>
          </Field>
        </div>
        <div class="min-w-56 flex-1">
          <Field
            label="Labels"
            for="resource-labels"
            hint="team=web, tier"
            error={labelsValid() ? null : "A label key is [a-z][a-z0-9_.-]"}
          >
            <Input
              id="resource-labels"
              placeholder="team=web"
              value={selector()}
              onChange={(e) => setSelector(e.currentTarget.value)}
            />
          </Field>
        </div>
        <Tabs
          segmented
          value={deleted() ? "deleted" : "active"}
          onChange={(view) => setSearch({ view: view === "deleted" ? "deleted" : undefined })}
          tabs={[
            { value: "active", label: "Active" },
            { value: "deleted", label: "Deleted" },
          ]}
        />
        <Show when={can("resources:write")}>
          <Button variant="secondary" onClick={() => setImporting(true)}>
            Import a manifest
          </Button>
          <Button variant="ghost" onClick={() => void exportManifest(props.slug)}>
            <Download class="h-4 w-4" /> Export
          </Button>
          <Button onClick={() => setCreating(true)}>
            <Plus class="h-4 w-4" /> New resource
          </Button>
        </Show>
      </div>
      <CreateDialog
        slug={props.slug}
        open={creating()}
        environments={envs.error ? [] : (envs() ?? [])}
        kinds={kindList.error ? [] : (kindList() ?? [])}
        environment={environment()}
        onClose={(created) => {
          setCreating(false);
          if (created) refetch();
        }}
      />
      <ImportDialog
        slug={props.slug}
        open={importing()}
        onClose={(done) => {
          setImporting(false);
          if (done) {
            // An import can create environments as well as resources.
            void refetchEnvs();
            refetch();
          }
        }}
      />
      <DeleteDialog
        resource={deleting()}
        dataBearing={dataBearing(deleting()?.kind ?? "")}
        onClose={(done) => {
          setDeleting(null);
          if (done) refetch();
        }}
      />
      <Loaded resource={list} subject="resources" onRetry={refetch} notFound={PROJECT_NOT_FOUND}>
        {(items) => (
          <Show
            when={items().length > 0}
            fallback={
              <Show
                when={deleted()}
                fallback={
                  <Show
                    when={filtered()}
                    fallback={
                      <EmptyState
                        icon={<Boxes class="h-5 w-5" />}
                        title="No resources yet"
                        description="Apps, databases, volumes and jobs this project runs appear here, one per environment. Create the first one, or import a manifest that describes several."
                        action={
                          <Show when={can("resources:write")}>
                            <div class="flex flex-wrap justify-center gap-2">
                              <Button onClick={() => setCreating(true)}>
                                <Plus class="h-4 w-4" /> New resource
                              </Button>
                              <Button variant="secondary" onClick={() => setImporting(true)}>
                                Import a manifest
                              </Button>
                            </div>
                          </Show>
                        }
                        local={`ever-one resources create --project ${props.slug} --env production --kind app web`}
                        docs={{ page: "platform/resources" }}
                      />
                    }
                  >
                    <EmptyState
                      icon={<Boxes class="h-5 w-5" />}
                      title="No resources match"
                      description="Nothing in this project has that environment and those labels."
                      action={
                        <Button
                          variant="secondary"
                          onClick={() => {
                            setSelector("");
                            setSearch({ env: undefined });
                          }}
                        >
                          Clear the filters
                        </Button>
                      }
                    />
                  </Show>
                }
              >
                <EmptyState
                  icon={<Trash class="h-5 w-5" />}
                  title="Nothing deleted"
                  description="A deleted resource waits here for 7 days, and can be restored with its id, spec and labels until it is purged."
                  action={
                    <Button variant="secondary" onClick={() => setSearch({ view: undefined })}>
                      Back to active resources
                    </Button>
                  }
                  docs={{ page: "platform/resources" }}
                />
              </Show>
            }
          >
            <div class="space-y-3">
              <For each={items()}>
                {(r) => (
                  <ResourceCard
                    slug={props.slug}
                    resource={r}
                    kinds={kindList.error ? null : (kindList() ?? null)}
                    targets={targetList() ?? []}
                    onDelete={setDeleting}
                    onChange={refetch}
                  />
                )}
              </For>
            </div>
          </Show>
        )}
      </Loaded>
    </>
  );
}

export default function ProjectResources() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        docs="platform/resources"
        local="ever-one resources list --project <project>"
        title="Resources"
        description="What this project runs, per environment: apps, databases, volumes, jobs and its Zero site."
        icon={<Boxes class="h-4 w-4" />}
      />
      <Show when={params.projectId} keyed>
        {(slug) => <ResourceList slug={slug} />}
      </Show>
    </>
  );
}
