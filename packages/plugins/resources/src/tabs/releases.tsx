import { type ResourceTabProps, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Button,
  CodeView,
  Copyable,
  EmptyState,
  formatDateTime,
  Loaded,
  Sheet,
  StatusChip,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import GitCommitHorizontal from "lucide-solid/icons/git-commit-horizontal";
import { createSignal, For, Show } from "solid-js";
import { type Release, releases, topics } from "../shared";

/** A hash as people compare it: its first 12 characters after the algorithm. */
const short = (hash: string) => hash.replace(/^sha256:/, "").slice(0, 12);

/** The Releases tab: every immutable record of what the resource ran, newest first. */
export default function ReleasesTab(props: ResourceTabProps) {
  const [list, { refetch }] = useLiveQuery(() => releases(props.resource.id), topics);
  const [open, setOpen] = createSignal<Release | null>(null);

  return (
    <>
      <Loaded resource={list} subject="releases" onRetry={refetch}>
        {(items) => (
          <Show
            when={items().length > 0}
            fallback={
              <EmptyState
                icon={<GitCommitHorizontal class="h-5 w-5" />}
                title="No releases yet"
                description="A release records exactly what ran: the resolved workload, its hash, the configuration hash and where it came from. The first one is cut when this resource is first deployed to a target."
                local={`ever-one releases list ${props.resource.id}`}
                docs={{ page: "platform/resources#releases" }}
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Release</Th>
                  <Th>Created</Th>
                  <Th>Why</Th>
                  <Th>Workload</Th>
                  <Th>Configuration</Th>
                  <Th>
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={items()}>
                  {(release) => (
                    <Tr>
                      <Td>
                        <div class="flex flex-wrap items-center gap-2">
                          <Copyable value={release.id} label="release id" />
                          <Show when={release.current}>
                            <StatusChip tone="success" label="Current" />
                          </Show>
                        </div>
                      </Td>
                      <Td class="whitespace-nowrap tabular-nums text-muted-foreground">
                        {formatDateTime(release.created_at)}
                      </Td>
                      <Td>{release.reason ?? "—"}</Td>
                      <Td class="font-mono">{short(release.workload_hash)}</Td>
                      <Td class="font-mono">{short(release.config_hash)}</Td>
                      <Td align="right">
                        <Button size="sm" variant="ghost" onClick={() => setOpen(release)}>
                          View
                          <span class="sr-only"> release {release.id}</span>
                        </Button>
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
      <Sheet
        open={open() !== null}
        onOpenChange={(next) => {
          if (!next) setOpen(null);
        }}
        title="Release"
        description="Immutable: what ran, resolved to digests, and where it came from."
      >
        <Show when={open()}>
          {(release) => (
            <div class="space-y-3">
              <div class="flex flex-wrap items-center gap-2">
                <Copyable value={release().id} label="release id" />
                <Show when={release().current}>
                  <StatusChip tone="success" label="Current" />
                </Show>
              </div>
              <p class="text-xs text-muted-foreground">
                Created {formatDateTime(release().created_at)}
                <Show when={release().reason}>{(why) => <> · {why()}</>}</Show>
              </p>
              <CodeView label="Workload" value={release().workload} openDepth={3} />
              <CodeView label="Source" value={release().source} openDepth={3} />
              <div class="space-y-1 text-xs">
                <p class="text-muted-foreground">Workload hash</p>
                <Copyable value={release().workload_hash} label="workload hash" />
                <p class="pt-1 text-muted-foreground">Configuration hash</p>
                <Copyable value={release().config_hash} label="configuration hash" />
              </div>
            </div>
          )}
        </Show>
      </Sheet>
    </>
  );
}
