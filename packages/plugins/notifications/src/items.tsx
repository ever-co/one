import { api, me } from "@ever-one/plugin-sdk";
import { Show } from "solid-js";

export interface Item {
  id: string;
  kind: string;
  title: string;
  body: string | null;
  href: string | null;
  workspace_id: string | null;
  read: boolean;
  created_at: string;
}

export const topics = () => (me() ? [`notifications:${me()?.account.id}`] : []);

/** "3m", "2h", "5d" — compact relative time for the inbox. */
export function ago(iso: string, now = Date.now()): string {
  const seconds = Math.max(0, Math.round((now - new Date(iso).getTime()) / 1000));
  if (seconds < 60) return "now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours}h`;
  return `${Math.round(hours / 24)}d`;
}

export function Row(props: { item: Item; onOpen: (item: Item) => void }) {
  return (
    <button
      type="button"
      class="flex w-full items-start gap-3 rounded-md px-3 py-2 text-left hover:bg-surface-secondary"
      onClick={() => props.onOpen(props.item)}
    >
      <span
        class={`mt-1.5 h-2 w-2 shrink-0 rounded-full ${props.item.read ? "bg-transparent" : "bg-primary"}`}
        aria-hidden="true"
      />
      <span class="min-w-0 flex-1">
        <span class="block truncate text-sm font-medium">{props.item.title}</span>
        <Show when={props.item.body}>
          <span class="block truncate text-xs text-muted-foreground">{props.item.body}</span>
        </Show>
      </span>
      <span class="shrink-0 text-xs text-muted-foreground tabular-nums">
        {ago(props.item.created_at)}
      </span>
    </button>
  );
}

export async function open(item: Item, navigate: (href: string) => void) {
  if (!item.read) {
    try {
      await api.post(`/v1/notifications/${item.id}/read`);
    } catch {
      // Marking read is best-effort; the click still goes through.
    }
  }
  if (item.href) navigate(item.href);
}
