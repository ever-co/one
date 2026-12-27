import {
  api,
  can,
  useLiveQuery,
  useNavigate,
  useParams,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Dialog,
  EmptyState,
  Field,
  Input,
  NativeSelect,
  PageHeader,
  Section,
  Spinner,
  Table,
  TabPanel,
  Tabs,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import FolderGit2 from "lucide-solid/icons/folder-git-2";
import { createSignal, For, Show } from "solid-js";
import {
  type Detail,
  isAppProject,
  message,
  type RerenderEvent,
  Row,
  StatusBadge,
  shortSha,
  sourceLabel,
  topics,
} from "../shared";
import { AppProject } from "./app-project";

// ── /projects/:slug ─────────────────────────────────────────────────────────

export default function ProjectPage() {
  const params = useParams<{ projectId: string }>();
  const navigate = useNavigate();
  const slug = () => params.projectId;
  const [detail, { refetch }] = useLiveQuery(
    () => api.get<Detail>(`/v1/projects/${encodeURIComponent(slug())}`),
    topics,
  );
  const [events] = useLiveQuery(
    () => api.get<RerenderEvent[]>(`/v1/projects/${encodeURIComponent(slug())}/events`),
    topics,
  );
  const [searchParams, setSearchParams] = useSearchParams();
  const tab = () => (typeof searchParams.tab === "string" ? searchParams.tab : "overview");

  return (
    <Show
      when={!detail.error}
      fallback={
        <EmptyState
          title="Project not found"
          description="It may have been deleted, or it belongs to another team."
        />
      }
    >
      <Show when={detail()} fallback={<Spinner />}>
        {(p) => (
          <Show
            when={!isAppProject(p())}
            fallback={<AppProject project={p()} onChange={refetch} />}
          >
            <PageHeader
              title={p().name}
              description={`${p().owner}/${p().repo} · ${p().branch}`}
              icon={<FolderGit2 class="h-4 w-4" />}
              actions={
                <>
                  <StatusBadge status={p().status} />
                  <a
                    href={p().html_url}
                    target="_blank"
                    rel="noreferrer"
                    class="inline-flex h-8 items-center rounded-md border border-border bg-card px-3 text-xs font-medium hover:bg-surface-secondary"
                  >
                    Open repository
                  </a>
                </>
              }
            />
            <Show when={p().status === "dangling"}>
              <Alert tone="danger" class="mb-6" title="The repository is unreachable">
                It was deleted, renamed, or your access was removed. Repoint the project at its new
                location in Settings, or disconnect it.
                <Show when={can("projects:write")}>
                  {" "}
                  <button
                    type="button"
                    class="underline"
                    onClick={() =>
                      void api
                        .post(`/v1/projects/${encodeURIComponent(slug())}/check`, {})
                        .then(() => refetch())
                        .catch((e) =>
                          toast("Could not check the repository", {
                            description: String(e),
                            tone: "danger",
                          }),
                        )
                    }
                  >
                    Check again
                  </button>
                </Show>
              </Alert>
            </Show>
            <Tabs
              value={tab()}
              onChange={(v) => setSearchParams({ tab: v })}
              tabs={[
                { value: "overview", label: "Overview" },
                { value: "activity", label: "Activity" },
                { value: "settings", label: "Settings" },
              ]}
            >
              <div class="mt-6">
                <TabPanel value="overview">
                  <div class="grid gap-6 lg:grid-cols-2">
                    <Section
                      title="Data repository"
                      description="Content, structure and history live here."
                    >
                      <Row label="Repository">
                        {p().owner}/{p().repo}
                      </Row>
                      <Row label="Host">{p().provider}</Row>
                      <Row label="Branch">{p().branch}</Row>
                      <Row label="Visibility">{p().visibility}</Row>
                    </Section>
                    <Section
                      title="Registry"
                      description="The pointer in your team's ever-workspace."
                    >
                      <Row label="Slug">{p().slug}</Row>
                      <Row label="Entry">
                        <code class="text-xs">{p().registry_path}</code>
                      </Row>
                      <Row label="Committed">{p().registry_committed ? "yes" : "not yet"}</Row>
                      <Row label="Render kit">
                        {p().effective?.renderer.value ?? p().renderer ?? "—"}
                        <Show when={p().effective?.renderer}>
                          {(e) => (
                            <span class="ml-1 text-xs font-normal text-muted-foreground">
                              ({sourceLabel(e().source)})
                            </span>
                          )}
                        </Show>
                      </Row>
                      <Row label="Deploy target">
                        {p().effective?.deployTarget.value ?? p().deploy_target ?? "—"}
                        <Show when={p().effective?.deployTarget}>
                          {(e) => (
                            <span class="ml-1 text-xs font-normal text-muted-foreground">
                              ({sourceLabel(e().source)})
                            </span>
                          )}
                        </Show>
                      </Row>
                    </Section>
                    <Section
                      title="Watch"
                      description="Pushes re-render the site: content revalidates, structure re-bakes."
                    >
                      <Row label="State">{p().watch?.status ?? "not watching"}</Row>
                      <Row label="Tracks">{p().watch?.watched_ref ?? "—"}</Row>
                      <Row label="Rendered commit">
                        <code class="text-xs">{shortSha(p().watch?.last_rendered_sha)}</code>
                      </Row>
                    </Section>
                    <Section title="Work locally">
                      <code class="block rounded-md bg-surface-secondary p-3 text-xs">
                        0 open {p().slug}
                      </code>
                    </Section>
                  </div>
                </TabPanel>
                <TabPanel value="activity">
                  <Show
                    when={(events() ?? []).length > 0}
                    fallback={
                      <EmptyState
                        title="No pushes yet"
                        description="Push to the repository and the decision shows up here, live."
                      />
                    }
                  >
                    <Table>
                      <THead>
                        <tr>
                          <Th>Commit</Th>
                          <Th>Change</Th>
                          <Th>Action</Th>
                          <Th>Via</Th>
                          <Th>Outcome</Th>
                          <Th align="right">When</Th>
                        </tr>
                      </THead>
                      <tbody>
                        <For each={events()}>
                          {(e) => (
                            <Tr>
                              <Td>
                                <code class="text-xs">{shortSha(e.sha)}</code>
                              </Td>
                              <Td>{e.class}</Td>
                              <Td>{e.action}</Td>
                              <Td class="text-muted-foreground">{e.trigger}</Td>
                              <Td>
                                <Badge
                                  tone={
                                    e.outcome === "accepted"
                                      ? "success"
                                      : e.outcome === "failed"
                                        ? "danger"
                                        : "neutral"
                                  }
                                >
                                  {e.outcome}
                                </Badge>
                              </Td>
                              <Td align="right" class="text-muted-foreground">
                                {new Date(e.at).toLocaleString()}
                              </Td>
                            </Tr>
                          )}
                        </For>
                      </tbody>
                    </Table>
                  </Show>
                </TabPanel>
                <TabPanel value="settings">
                  <ProjectSettings
                    project={p()}
                    onChange={refetch}
                    onDeleted={() => navigate("/")}
                  />
                </TabPanel>
              </div>
            </Tabs>
          </Show>
        )}
      </Show>
    </Show>
  );
}

function ProjectSettings(props: { project: Detail; onChange: () => void; onDeleted: () => void }) {
  const base = () => `/v1/projects/${encodeURIComponent(props.project.slug)}`;
  const [deployTarget, setDeployTarget] = createSignal(props.project.deploy_target ?? "");
  const [visibility, setVisibility] = createSignal<string>(props.project.visibility);
  const [repoUrl, setRepoUrl] = createSignal("");
  const [branch, setBranch] = createSignal("");
  const [confirmDelete, setConfirmDelete] = createSignal(false);
  const [typed, setTyped] = createSignal("");

  const act = async (label: string, run: () => Promise<unknown>, done?: string) => {
    try {
      await run();
      if (done) toast(done, { tone: "success" });
      props.onChange();
      return true;
    } catch (e) {
      toast(label, { description: message(e), tone: "danger" });
      return false;
    }
  };

  return (
    <>
      <Section
        title="Render and deploy"
        description="Written to the registry entry; any other keys there are kept."
      >
        <div class="grid max-w-xl gap-4 sm:grid-cols-2">
          <Field label="Deploy target" for="target" hint="e.g. ever, vercel, cloudflare">
            <Input
              id="target"
              value={deployTarget()}
              onInput={(e) => setDeployTarget(e.currentTarget.value)}
              disabled={!can("projects:write")}
            />
          </Field>
          <Field label="Visibility" for="vis">
            <NativeSelect
              id="vis"
              value={visibility()}
              onChange={(e) => setVisibility(e.currentTarget.value)}
              disabled={!can("projects:write")}
            >
              <option value="private">Private</option>
              <option value="public">Public</option>
            </NativeSelect>
          </Field>
        </div>
        <Button
          class="mt-4"
          variant="secondary"
          disabled={!can("projects:write")}
          onClick={() =>
            void act(
              "Could not save",
              () =>
                api.patch(base(), {
                  deploy_target: deployTarget().trim() || null,
                  visibility: visibility(),
                }),
              "Saved",
            )
          }
        >
          Save
        </Button>
      </Section>
      <Show when={can("projects:manage")}>
        <Section
          title="Repository"
          description="Point the project at another repository or branch; the watch follows."
        >
          <div class="grid max-w-xl gap-4 sm:grid-cols-2">
            <Field label="Repository" for="rp">
              <Input
                id="rp"
                placeholder={`${props.project.owner}/${props.project.repo}`}
                value={repoUrl()}
                onInput={(e) => setRepoUrl(e.currentTarget.value)}
              />
            </Field>
            <Field label="Branch" for="rb">
              <Input
                id="rb"
                placeholder={props.project.branch}
                value={branch()}
                onInput={(e) => setBranch(e.currentTarget.value)}
              />
            </Field>
          </div>
          <div class="mt-4 flex flex-wrap gap-2">
            <Button
              variant="secondary"
              onClick={() =>
                void act(
                  "Could not repoint",
                  () =>
                    api.post(`${base()}/repoint`, {
                      repo_url: repoUrl().trim() || `${props.project.owner}/${props.project.repo}`,
                      branch: branch().trim() || undefined,
                    }),
                  "Repointed",
                )
              }
            >
              Repoint
            </Button>
            <Show
              when={props.project.status === "archived"}
              fallback={
                <Button
                  variant="ghost"
                  onClick={() =>
                    void act(
                      "Could not disconnect",
                      () => api.post(`${base()}/disconnect`),
                      "Disconnected",
                    )
                  }
                >
                  Disconnect
                </Button>
              }
            >
              <Button
                variant="ghost"
                onClick={() =>
                  void act(
                    "Could not reconnect",
                    () => api.post(`${base()}/reconnect`),
                    "Reconnected",
                  )
                }
              >
                Reconnect
              </Button>
            </Show>
          </div>
        </Section>
      </Show>
      <Show when={can("projects:delete")}>
        <Section
          title="Delete project"
          description="Removes the project from Ever One once it holds no resources. The repository and its history stay untouched."
        >
          <Button variant="destructive" onClick={() => setConfirmDelete(true)}>
            Delete project
          </Button>
        </Section>
        <Dialog
          open={confirmDelete()}
          onOpenChange={setConfirmDelete}
          title={`Delete ${props.project.slug}?`}
          description="Type the project's slug to confirm."
          footer={
            <>
              <Button variant="secondary" onClick={() => setConfirmDelete(false)}>
                Cancel
              </Button>
              <Button
                variant="destructive"
                disabled={typed() !== props.project.slug}
                onClick={async () => {
                  if (
                    await act("Could not delete", () =>
                      api.delete(`${base()}?confirm=${encodeURIComponent(typed())}`),
                    )
                  ) {
                    toast("Project deleted");
                    props.onDeleted();
                  }
                }}
              >
                Delete
              </Button>
            </>
          }
        >
          <Input
            aria-label="Project slug to confirm"
            value={typed()}
            onInput={(e) => setTyped(e.currentTarget.value)}
          />
        </Dialog>
      </Show>
    </>
  );
}
