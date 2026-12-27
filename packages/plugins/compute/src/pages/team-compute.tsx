import { A, api, can, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Badge,
  EmptyState,
  Loaded,
  PageHeader,
  Section,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import Cpu from "lucide-solid/icons/cpu";
import { For, Show } from "solid-js";
import { label, type Server } from "../model";
import { type Choice, ComputeChoices, type ProjectCompute, topics } from "../shared";
import { useTeamCompute } from "../team-data";

function ChoiceCell(props: { choice: Choice; servers: readonly Server[] }) {
  return (
    <div class="flex flex-wrap items-center gap-2">
      <span class="font-medium">{label(props.choice.effective, props.servers)}</span>
      <Show when={props.choice.source === "project"}>
        <Badge tone="primary">Override</Badge>
      </Show>
      <Show when={props.choice.status === "selected-but-unprovisioned"}>
        <Badge tone="warning">Not provisioned</Badge>
      </Show>
    </div>
  );
}

function ProjectsTable(props: { servers: readonly Server[] }) {
  const [projects, { refetch }] = useLiveQuery(
    () => api.get<ProjectCompute[]>("/v1/compute/projects"),
    topics,
  );
  return (
    <Section title="Projects" description="What each project runs on, with its own overrides.">
      <Loaded resource={projects} subject="project compute settings" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                class="py-8"
                title="No projects yet"
                description="Projects follow these defaults unless one picks its own."
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Project</Th>
                  <Th>Runner</Th>
                  <Th>Sandbox</Th>
                </tr>
              </THead>
              <tbody>
                <For each={list()}>
                  {(p) => (
                    <Tr>
                      <Td>
                        <A
                          href={`/projects/${encodeURIComponent(p.slug)}/compute`}
                          class="font-medium hover:text-primary hover:underline"
                        >
                          {p.name}
                        </A>
                      </Td>
                      <Td>
                        <ChoiceCell choice={p.runner} servers={props.servers} />
                      </Td>
                      <Td>
                        <ChoiceCell choice={p.sandbox} servers={props.servers} />
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
    </Section>
  );
}

// ── /settings/compute ───────────────────────────────────────────────────────

export default function TeamCompute() {
  const manage = () => can("compute:manage");
  const team = useTeamCompute();
  const servers = () => team.servers.list();
  const online = () => servers().filter((s) => s.status === "online").length;
  const connected = () => team.cloudList().filter((c) => c.connected).length;
  return (
    <>
      <PageHeader
        docs="platform/compute"
        local="0 ui"
        title="Compute"
        description="The team's default runner and sandbox. Projects use these unless they pick their own."
        icon={<Cpu class="h-4 w-4" />}
      />
      <ComputeChoices
        editable={manage()}
        view={team.view}
        refetch={team.refetchView}
        servers={servers()}
      />
      <Section
        title="Servers and cloud providers"
        description="The machines are under Infrastructure, with the targets resources are placed on."
      >
        <ul class="space-y-2 text-sm">
          <li class="flex flex-wrap items-center justify-between gap-2">
            <span>
              {servers().length === 1 ? "1 server" : `${servers().length} servers`}, {online()}{" "}
              online
            </span>
            <A href="/infrastructure/servers" class="font-medium text-primary hover:underline">
              Servers
            </A>
          </li>
          <li class="flex flex-wrap items-center justify-between gap-2">
            <span>
              {connected() === 1
                ? "1 cloud provider connected"
                : `${connected()} cloud providers connected`}
            </span>
            <A href="/infrastructure/clouds" class="font-medium text-primary hover:underline">
              Cloud providers
            </A>
          </li>
        </ul>
      </Section>
      <ProjectsTable servers={servers()} />
    </>
  );
}
