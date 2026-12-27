import { Badge } from "@ever-one/ui";
import { Show } from "solid-js";

/**
 * One secret name a plugin reads, with whether this project sets it (R83): bound (and where) or
 * unbound, linking to the project's secrets. Names only; values never reach this page.
 */
export function SecretBadge(props: {
  name: string;
  description?: string;
  slug: string;
  /** name → environments holding it; `undefined` when the listing cannot be read. */
  bound: Map<string, string[]> | undefined;
}) {
  const envs = () => props.bound?.get(props.name);
  return (
    <span class="inline-flex items-center gap-1">
      <code title={props.description || undefined}>{props.name}</code>
      <Show when={props.bound}>
        <Show
          when={envs()}
          fallback={
            <a
              href={`/projects/${encodeURIComponent(props.slug)}/secrets`}
              class="underline"
              title="No environment of this project sets it"
            >
              <Badge tone="warning">unbound</Badge>
            </a>
          }
        >
          {(e) => (
            <span title={`Set in ${e().join(", ")}`}>
              <Badge tone="success">bound</Badge>
            </span>
          )}
        </Show>
      </Show>
    </span>
  );
}
