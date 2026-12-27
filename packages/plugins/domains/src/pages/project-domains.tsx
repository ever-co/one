import { A, api, can, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Card,
  CardContent,
  EmptyState,
  Field,
  formatDateTime,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
} from "@ever-one/ui";
import Globe from "lucide-solid/icons/globe";
import { createResource, createSignal, For, Show } from "solid-js";
import {
  attach,
  type Domain,
  detach,
  PROJECT_NOT_FOUND,
  type ProjectSummary,
  StatusBadge,
  topics,
} from "../shared";

// ── /projects/:projectId/domains ────────────────────────────────────────────

function ProjectDomainList(props: { slug: string }) {
  const [attachedHere, { refetch }] = useLiveQuery(
    () => api.get<Domain[]>(`/v1/domains/project/${encodeURIComponent(props.slug)}`),
    topics,
  );
  const [all] = useLiveQuery(() => api.get<Domain[]>("/v1/domains"), topics);
  const [project] = createResource(() =>
    api
      .get<ProjectSummary | { project: ProjectSummary }>(
        `/v1/projects/${encodeURIComponent(props.slug)}`,
      )
      .then((p) => ("project" in p ? p.project : p)),
  );
  const projectId = () => (project.error ? undefined : project()?.id);
  const [choice, setChoice] = createSignal("");
  const [busy, setBusy] = createSignal(false);

  const attachable = () => {
    if (all.error) return [];
    const here = new Set((attachedHere.error ? [] : (attachedHere() ?? [])).map((d) => d.name));
    return (all() ?? []).filter((d) => d.status === "verified" && !here.has(d.name));
  };
  const committed = (d: Domain) => {
    const id = projectId();
    const entry = id ? d.attached.find((a) => a.project_id === id) : undefined;
    return entry?.committed ?? true;
  };

  const attachChosen = async () => {
    const name = choice() || attachable()[0]?.name;
    if (!name) return;
    setBusy(true);
    if (await attach(name, [props.slug])) {
      setChoice("");
      refetch();
    }
    setBusy(false);
  };

  return (
    <Loaded
      resource={attachedHere}
      subject="domains"
      onRetry={refetch}
      notFound={PROJECT_NOT_FOUND}
    >
      {(list) => (
        <>
          <Show when={can("domains:write")}>
            <Section
              title="Attach a domain"
              description="Verified team domains. Attaching writes it to this project's config in Git."
            >
              <Show
                when={attachable().length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    No verified domain is free to attach.{" "}
                    <A href="/domains" class="font-medium text-primary hover:underline">
                      Add or verify one
                    </A>
                  </p>
                }
              >
                <div class="flex max-w-xl flex-wrap items-end gap-3">
                  <div class="min-w-56 flex-1">
                    <Field label="Domain" for="attach-domain">
                      <NativeSelect
                        id="attach-domain"
                        value={choice() || attachable()[0]?.name}
                        onChange={(e) => setChoice(e.currentTarget.value)}
                      >
                        <For each={attachable()}>
                          {(d) => <option value={d.name}>{d.name}</option>}
                        </For>
                      </NativeSelect>
                    </Field>
                  </div>
                  <Button loading={busy()} onClick={() => void attachChosen()}>
                    Attach
                  </Button>
                </div>
              </Show>
            </Section>
          </Show>
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                icon={<Globe class="h-5 w-5" />}
                title="No domains attached"
                description="Attach a verified team domain to serve this project on it."
              />
            }
          >
            <div class="space-y-3">
              <For each={list()}>
                {(d) => (
                  <Card>
                    <CardContent class="flex flex-wrap items-center justify-between gap-3 pt-5">
                      <div class="min-w-0">
                        <div class="flex flex-wrap items-center gap-2">
                          <p class="truncate font-medium">{d.name}</p>
                          <StatusBadge status={d.status} />
                          <Show when={!committed(d)}>
                            <Badge tone="warning">Not in Git yet</Badge>
                          </Show>
                        </div>
                        <p class="mt-1 text-xs text-muted-foreground">
                          Verified {formatDateTime(d.verified_at)}
                        </p>
                      </div>
                      <Show when={can("domains:write")}>
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() => void detach(d.name, props.slug).then(() => refetch())}
                        >
                          Detach
                        </Button>
                      </Show>
                    </CardContent>
                  </Card>
                )}
              </For>
            </div>
          </Show>
          <Show when={list().some((d) => d.status !== "verified")}>
            <Alert tone="warning" class="mt-4" title="A domain here is not verified">
              It stays attached, but won't serve until its DNS record checks out again. See{" "}
              <A href="/domains" class="font-medium underline">
                Domains
              </A>
              .
            </Alert>
          </Show>
        </>
      )}
    </Loaded>
  );
}

export default function ProjectDomains() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        docs="platform/domains"
        local="0 domains ls"
        title="Domains"
        description="The custom domains this project answers on."
        icon={<Globe class="h-4 w-4" />}
      />
      {/* Keyed: the project lookup and the chosen domain below belong to one project. */}
      <Show when={params.projectId} keyed>
        {(slug) => <ProjectDomainList slug={slug} />}
      </Show>
    </>
  );
}
