/**
 * The team's adoptions: what was adopted, where it runs, by whom and when, and Release behind the
 * console's typed confirmation (spec 080 decision 25: nothing at the place changes).
 */
import { A, me } from "@ever-one/plugin-sdk";
import {
  Button,
  type Column,
  ConfirmByName,
  DataTable,
  EmptyState,
  formatDateTime,
  toast,
} from "@ever-one/ui";
import PackageCheck from "lucide-solid/icons/package-check";
import { createSignal, Show } from "solid-js";
import { discovery, type Member, say } from "./api";
import {
  type Adoption,
  adoptionWhat,
  type Kind,
  type Place,
  placeHref,
  placeWord,
  text,
} from "./model";
import { Words } from "./parts";

/** An adoption's name as people read and type it: its own text, without spaces at the ends. */
export function adoptionName(a: Pick<Adoption, "name" | "id">): string {
  return text(a.name).trim() || text(a.id);
}

/** Who adopted it: "you", a member's name, or the account id when the team list is not readable. */
export function whoWords(account: unknown, members: Member[]): string {
  if (account === me()?.account.id) return "you";
  if (account === "system") return "Ever One";
  const member = members.find((m) => m.account_id === account);
  return member ? text(member.name) || text(member.email) : text(account);
}

export function AdoptedList(props: {
  adoptions: Adoption[];
  places: Place[];
  kinds: Kind[];
  members: Member[];
  canAdopt: boolean;
  adoptReason: string;
  onReleased: () => void;
}) {
  const [releasing, setReleasing] = createSignal<Adoption | null>(null);
  const place = (a: Adoption) =>
    props.places.find((p) => p.kind === a.source_kind && p.id === a.source_id);
  const what = (a: Adoption) => adoptionWhat(a.key, a.includes, props.kinds);

  const release = async (a: Adoption) => {
    try {
      await discovery.release(a.id);
      toast("Released", {
        tone: "success",
        description: `Ever One no longer manages ${adoptionName(a)}. Nothing on the ${placeWord(a.source_kind)} changed.`,
      });
      props.onReleased();
      return true;
    } catch (e) {
      toast("Not released", { tone: "danger", description: say(e) });
      return false;
    }
  };

  const columns: Column<Adoption>[] = [
    {
      id: "name",
      header: "Name",
      card: "title",
      sortBy: (a) => adoptionName(a),
      cell: (a) => (
        <span class="font-medium">
          <Words value={adoptionName(a)} />
        </span>
      ),
    },
    { id: "what", header: "What", sortBy: what, cell: what },
    {
      // The resource it became (decision 22): its page has its status, logs and buttons.
      id: "resource",
      header: "Resource",
      sortBy: (a) => `${text(a.project)}/${text(a.environment)}`,
      cell: (a) => (
        <Show
          when={typeof a.resource === "string" && a.resource}
          fallback={<span class="text-muted-foreground">—</span>}
        >
          {(id) => (
            <A href={`/r/${encodeURIComponent(id())}`} class="text-primary hover:underline">
              <Words
                value={[a.project, a.environment].map(text).filter(Boolean).join(" / ") || "Open"}
              />
            </A>
          )}
        </Show>
      ),
    },
    {
      id: "where",
      header: "Where",
      sortBy: (a) => text(place(a)?.name ?? a.source_id),
      cell: (a) => (
        <A
          href={placeHref({ kind: a.source_kind, id: a.source_id })}
          class="text-primary hover:underline"
        >
          <Words value={place(a)?.name ?? a.source_id} />
        </A>
      ),
    },
    {
      id: "by",
      header: "By",
      sortBy: (a) => whoWords(a.adopted_by, props.members),
      cell: (a) => whoWords(a.adopted_by, props.members),
    },
    {
      id: "when",
      header: "When",
      class: "whitespace-nowrap text-muted-foreground",
      sortBy: (a) => (a.adopted_at ? Date.parse(a.adopted_at) : null),
      sortFirst: "desc",
      cell: (a) => formatDateTime(a.adopted_at),
    },
    {
      id: "release",
      header: "Release",
      hideHeader: true,
      align: "right",
      // On a phone the button sits under the name, not beside a "Release" label.
      card: "title",
      cell: (a) => (
        <Button
          size="sm"
          variant="ghost"
          disabled={!props.canAdopt}
          title={props.canAdopt ? undefined : props.adoptReason}
          onClick={() => setReleasing(a)}
        >
          Release<span class="sr-only"> {adoptionName(a)}</span>
        </Button>
      ),
    },
  ];

  return (
    <>
      <Show
        when={props.adoptions.length > 0}
        fallback={
          <EmptyState
            icon={<PackageCheck class="h-5 w-5" />}
            title="Nothing adopted yet"
            description="Tick what is yours on the Found tab and press Adopt. Nothing on the server changes: Ever One records that it is yours."
            docs={{ page: "platform/discovery" }}
          />
        }
      >
        <DataTable
          rows={props.adoptions}
          columns={columns}
          caption="Adopted, newest first"
          rowKey={(a) => a.id}
        />
        <Show when={!props.canAdopt}>
          <p class="mt-2 text-xs text-muted-foreground">{props.adoptReason}</p>
        </Show>
      </Show>
      <Show when={releasing()}>
        {(a) => (
          <ConfirmByName
            open
            onOpenChange={(open) => {
              if (!open) setReleasing(null);
            }}
            title={`Release ${adoptionName(a())}?`}
            name={adoptionName(a())}
            confirmLabel="Release"
            onConfirm={() => release(a())}
          >
            <p>
              Nothing on the {placeWord(a().source_kind)} changes; Ever One stops managing it. It
              stays listed under Found, and its history is kept.
            </p>
          </ConfirmByName>
        )}
      </Show>
    </>
  );
}
