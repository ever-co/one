import { For, Show } from "solid-js";

export interface RightLine {
  sentence: string;
  purposes?: string[];
}

/** Keep statements from the platform separate from untrusted App text. */
export function RightsList(props: { title: string; lines: RightLine[] }) {
  return (
    <div class="space-y-2 [overflow-wrap:anywhere]">
      <p class="font-medium">{props.title}</p>
      <ul class="list-disc space-y-2 pl-5">
        <For each={props.lines}>
          {(line) => (
            <li>
              <bdi>{line.sentence}</bdi>
              <Show when={line.purposes?.length}>
                <div class="mt-1 border-l-2 border-border pl-3 text-muted-foreground">
                  <p class="text-xs font-medium">In the App author's words</p>
                  <For each={line.purposes}>
                    {(text) => (
                      <p>
                        <bdi>{text}</bdi>
                      </p>
                    )}
                  </For>
                </div>
              </Show>
            </li>
          )}
        </For>
      </ul>
    </div>
  );
}
