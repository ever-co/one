// The server page's Containers section (spec 026 / H05, A-H05-17): what the agent finds on the host
// now, read live. One's own containers with whose they are, the host's other ones (the orphans
// report: the agent never touches them), the images with their size, who uses them and what the
// prune may remove, and the volumes and networks.
import { api } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  formatDateTime,
  Loaded,
  Section,
  StatusChip,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import { createResource, For, type JSX, Show } from "solid-js";
import {
  type ContainerRow,
  containerGroups,
  imageRows,
  imageSummary,
  partsText,
  type ServerInventory,
} from "../containers";

const inventory = (server: string) =>
  api.get<ServerInventory>(`/v1/compute/servers/${encodeURIComponent(server)}/inventory`);

function Containers(props: { rows: ContainerRow[]; empty: string }) {
  return (
    <Show
      when={props.rows.length > 0}
      fallback={<p class="text-sm text-muted-foreground">{props.empty}</p>}
    >
      <Table>
        <THead>
          <tr>
            <Th>Container</Th>
            <Th>State</Th>
            <Th>Image</Th>
            <Th>Health</Th>
          </tr>
        </THead>
        <tbody>
          <For each={props.rows}>
            {(row) => (
              <Tr>
                <Td>
                  <div class="font-mono text-sm">{row.name}</div>
                  <Show when={row.owner}>
                    {(owner) => <div class="text-xs text-muted-foreground">{owner()}</div>}
                  </Show>
                </Td>
                <Td>
                  <StatusChip tone={row.state.tone} label={row.state.label} />
                </Td>
                <Td class="max-w-xs truncate font-mono text-xs">{row.image}</Td>
                <Td>{row.health ?? "—"}</Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
    </Show>
  );
}

function Heading(props: { children: JSX.Element }) {
  return <h3 class="mb-2 mt-4 text-sm font-medium first:mt-0">{props.children}</h3>;
}

export function ContainersSection(props: { server: { id: string } }) {
  const [inv, { refetch }] = createResource(() => props.server.id, inventory);
  return (
    <Section
      title="Containers"
      description="What the agent finds on this host now: One's containers, the host's other ones (the agent never touches those), images, volumes and networks."
      actions={
        <Button size="sm" variant="ghost" onClick={() => refetch()}>
          Scan again
        </Button>
      }
    >
      <Loaded resource={inv} subject="the host's inventory" onRetry={refetch}>
        {(data) => {
          const groups = () => containerGroups(data());
          return (
            <div class="text-sm">
              <Show
                when={data().scanned_at_ms}
                fallback={
                  <p class="mb-3 text-muted-foreground">
                    This server's agent was built without the host scanner, so it lists no
                    containers, volumes or networks.
                  </p>
                }
              >
                {(at) => (
                  <>
                    <p class="mb-3 text-xs text-muted-foreground">
                      Scanned {formatDateTime(new Date(at()).toISOString())}
                      <Show when={data().truncated}> · more was found than the scan carries</Show>
                    </p>
                    <Heading>One's containers</Heading>
                    <Containers rows={groups().ours} empty="One runs nothing on this host." />
                    <Heading>Other containers on the host</Heading>
                    <Containers
                      rows={groups().others}
                      empty="Nothing else runs here: every container is One's."
                    />
                    <Heading>Volumes and networks</Heading>
                    <p class="text-muted-foreground">{partsText(data())}.</p>
                  </>
                )}
              </Show>
              <Heading>Images</Heading>
              <Show
                when={data().images}
                fallback={
                  <p class="text-muted-foreground">
                    This server's agent is too old to list its images; update it to see them.
                  </p>
                }
              >
                {(images) => (
                  <>
                    <p class="mb-2 text-muted-foreground">{imageSummary(images())}</p>
                    <Table>
                      <THead>
                        <tr>
                          <Th>Image</Th>
                          <Th>Size</Th>
                          <Th>Used by</Th>
                          <Th>
                            <span class="sr-only">Kept or One's</span>
                          </Th>
                        </tr>
                      </THead>
                      <tbody>
                        <For each={imageRows(images())}>
                          {(row) => (
                            <Tr>
                              <Td class="max-w-sm truncate font-mono text-xs">
                                {row.reference}
                                <Show when={row.more > 0}>
                                  <span class="text-muted-foreground"> +{row.more}</span>
                                </Show>
                              </Td>
                              <Td class="whitespace-nowrap tabular-nums">{row.size}</Td>
                              <Td class="font-mono text-xs">{row.usedBy}</Td>
                              <Td align="right">
                                <div class="flex justify-end gap-1">
                                  <Show when={row.managed}>
                                    <Badge tone="primary">One's</Badge>
                                  </Show>
                                  <Show when={row.kept}>
                                    <Badge tone="success">Kept</Badge>
                                  </Show>
                                </div>
                              </Td>
                            </Tr>
                          )}
                        </For>
                      </tbody>
                    </Table>
                  </>
                )}
              </Show>
            </div>
          );
        }}
      </Loaded>
    </Section>
  );
}
