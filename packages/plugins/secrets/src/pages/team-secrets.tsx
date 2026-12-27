import { A, api, useLiveQuery } from "@ever-one/plugin-sdk";
import { EmptyState, Loaded, PageHeader, Section, Table, Td, THead, Th, Tr } from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import { For, Show } from "solid-js";
import { backendLabel, type Posture, SecretsScreen, SourceBadge, topics } from "../shared";

// ── /secrets ────────────────────────────────────────────────────────────────

function PostureSection() {
  const [posture, { refetch }] = useLiveQuery(
    () => api.get<Posture>("/v1/secrets/posture"),
    topics,
  );
  return (
    <Section
      title="Projects"
      description="Which backend each project's secrets live in, and why."
      actions={
        <Show when={!posture.error && posture()}>
          {(p) => (
            <span class="text-xs text-muted-foreground">
              Team default: {backendLabel(p().team_default)}
            </span>
          )}
        </Show>
      }
    >
      <Loaded resource={posture} subject="the secrets posture" onRetry={refetch}>
        {(p) => (
          <Show
            when={p().projects.length > 0}
            fallback={
              <EmptyState
                class="py-8"
                title="No projects yet"
                description="Each project you create shows up here with its backend."
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Project</Th>
                  <Th>Backend</Th>
                  <Th>Chosen by</Th>
                </tr>
              </THead>
              <tbody>
                <For each={p().projects}>
                  {(project) => (
                    <Tr>
                      <Td>
                        <A
                          href={`/projects/${encodeURIComponent(project.slug)}/secrets`}
                          class="font-medium hover:text-primary hover:underline"
                        >
                          {project.name}
                        </A>
                      </Td>
                      <Td>{backendLabel(project.backend)}</Td>
                      <Td>
                        <SourceBadge source={project.source} />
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

export default function TeamSecrets() {
  return (
    <>
      <PageHeader
        local="0 secret ls"
        title="Secrets"
        description="Team-wide values every project can read, per environment. Saved values are never shown again."
        icon={<KeyRound class="h-4 w-4" />}
      />
      <SecretsScreen />
      <PostureSection />
    </>
  );
}
