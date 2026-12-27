/**
 * The Found page's regions for other plugins (spec 081 §11): a card at the head of a place's page
 * per source kind, and buttons or chips on each found thing per item kind. Another plugin draws
 * them; this plugin only hands each the place and the item, and never imports that plugin.
 */
import {
  can,
  type FoundItemRef,
  type FoundPlace,
  foundItemActionsFor,
  installedPlugins,
} from "@ever-one/plugin-sdk";
import { ErrorBoundary, For, Show } from "solid-js";
import { type Item, type Place, text } from "./model";

/** A place as a region gets it. */
export function foundPlace(place: Place): FoundPlace {
  return { kind: text(place.kind), id: text(place.id), name: text(place.name) };
}

/** An item as a region gets it: the fields every kind has, a well-formed `attrs`. */
export function foundItem(item: Item): FoundItemRef {
  const attrs =
    item.attrs !== null && typeof item.attrs === "object" && !Array.isArray(item.attrs)
      ? item.attrs
      : {};
  return {
    id: text(item.id),
    kind: text(item.kind),
    key: text(item.key),
    name: text(item.name),
    attrs,
    gone_at: typeof item.gone_at === "string" ? item.gone_at : null,
  };
}

/**
 * What other plugins offer on `item`, in their order. Each draws inside a guard: one that throws
 * leaves the row and the other actions as they are.
 */
export function ItemActions(props: {
  item: Item;
  place: FoundPlace;
  /** Its spacing: under the name in a row (the default), or another where it is drawn. */
  class?: string;
}) {
  const actions = () => foundItemActionsFor(installedPlugins(), text(props.item.kind), can);
  return (
    <Show when={actions().length > 0}>
      <div class={`${props.class ?? "mt-1.5"} flex flex-wrap items-center gap-2`} data-item-actions>
        <For each={actions()}>
          {(action) => (
            <ErrorBoundary fallback={null}>
              <action.component item={foundItem(props.item)} place={props.place} />
            </ErrorBoundary>
          )}
        </For>
      </div>
    </Show>
  );
}
