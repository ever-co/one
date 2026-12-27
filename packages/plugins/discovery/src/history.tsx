/**
 * The history of a place (spec 080 decision 28): its scans, newest first, each with when it ran,
 * who asked, how it ended and what it found, changed or lost (30 are kept per place).
 */
import { useLiveQuery } from "@ever-one/plugin-sdk";
import { EmptyState, formatDateTime, Loaded, StatusChip } from "@ever-one/ui";
import Clock from "lucide-solid/icons/clock";
import { For, Show } from "solid-js";
import { whoWords } from "./adopted";
import { discovery, type Member } from "./api";
import { requesterWords, type Scan, scanCounts, scanState, text } from "./model";
import { Guard, Words } from "./parts";

const when = (at: unknown) => formatDateTime(typeof at === "string" ? at : null);

function ScanRow(props: { scan: Scan; members: Member[] }) {
  const state = () => scanState(props.scan.status);
  return (
    <div class="flex flex-col gap-1 sm:flex-row sm:items-baseline sm:gap-4">
      <span class="w-40 shrink-0 text-xs text-muted-foreground tabular-nums">
        {when(props.scan.finished_at ?? props.scan.started_at)}
      </span>
      <span class="shrink-0">
        <StatusChip tone={state().tone} label={state().label} />
      </span>
      <span class="min-w-0 flex-1 text-sm">
        <Words value={scanCounts(props.scan)} />
      </span>
      <span class="shrink-0 text-xs text-muted-foreground">
        <Words
          value={requesterWords(props.scan.requested_by, (account) =>
            whoWords(account, props.members),
          )}
        />
      </span>
    </div>
  );
}

export function PlaceHistory(props: {
  place: { kind: string; id: string };
  topics: () => string[];
  members: Member[];
}) {
  const [scans, { refetch }] = useLiveQuery(() => discovery.scans(props.place), props.topics);
  return (
    <Loaded resource={scans} subject="this place's scans" onRetry={refetch}>
      {(all) => (
        <Show
          when={all().length > 0}
          fallback={
            <EmptyState
              icon={<Clock class="h-5 w-5" />}
              title="Not scanned yet"
              description="Each scan of this place shows here: when, who asked, and what it found, changed or lost."
            />
          }
        >
          <p class="mb-3 text-sm text-muted-foreground">
            The last {all().length === 1 ? "scan" : `${all().length} scans`} of this place, newest
            first (30 are kept).
          </p>
          <ol
            class="divide-y divide-border rounded-lg border border-border bg-card"
            aria-label="Scans"
          >
            <For each={all()}>
              {(scan) => (
                <li class="px-3 py-2.5" data-scan={text(scan.id)}>
                  <Guard itemKey={scan.id}>
                    <ScanRow scan={scan} members={props.members} />
                  </Guard>
                </li>
              )}
            </For>
          </ol>
        </Show>
      )}
    </Loaded>
  );
}
