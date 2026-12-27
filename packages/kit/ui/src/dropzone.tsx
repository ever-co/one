import Upload from "lucide-solid/icons/upload";
import { createSignal, createUniqueId, Show } from "solid-js";
import { cn } from "./cn";

/** The largest file a drop reads into the page. */
const MAX_BYTES = 2 * 1024 * 1024;

/**
 * A place to drop a text file (a manifest, a `.env`, a Compose file) or choose one: the file is
 * read in the browser and handed over as text; nothing is uploaded. The control is a real file
 * input behind a label, so the keyboard and screen readers reach it.
 */
export function FileDrop(props: {
  /** What to drop, in words: "a ever-app.json". */
  what: string;
  /** File types the chooser offers: ".json,application/json". */
  accept?: string;
  onText: (text: string, name: string) => void;
  onError?: (message: string) => void;
  class?: string;
}) {
  const id = createUniqueId();
  const [over, setOver] = createSignal(false);
  const [name, setName] = createSignal<string | null>(null);

  const read = async (file: File | undefined | null) => {
    if (!file) return;
    if (file.size > MAX_BYTES) {
      props.onError?.(`${file.name} is larger than 2 MB.`);
      return;
    }
    try {
      const text = await file.text();
      setName(file.name);
      props.onText(text, file.name);
    } catch {
      props.onError?.(`${file.name} could not be read.`);
    }
  };

  return (
    <label
      for={id}
      class={cn(
        "flex cursor-pointer flex-col items-center justify-center gap-1 rounded-lg border border-dashed px-4 py-5 text-center text-sm transition-colors focus-within:ring-2 focus-within:ring-ring",
        over()
          ? "border-primary bg-primary/5 text-foreground"
          : "border-border-strong text-muted-foreground hover:border-primary/60",
        props.class,
      )}
      onDragOver={(e) => {
        e.preventDefault();
        setOver(true);
      }}
      onDragLeave={() => setOver(false)}
      onDrop={(e) => {
        e.preventDefault();
        setOver(false);
        void read(e.dataTransfer?.files?.[0]);
      }}
    >
      <Upload class="h-5 w-5" />
      <span>
        Drop {props.what} here, or <span class="font-medium text-primary">choose a file</span>
      </span>
      <Show when={name()}>
        {(n) => <span class="font-mono text-xs text-foreground">Read {n()}</span>}
      </Show>
      <input
        id={id}
        type="file"
        class="sr-only"
        accept={props.accept}
        onChange={(e) => {
          void read(e.currentTarget.files?.[0]);
          // The same file can be chosen again after an edit.
          e.currentTarget.value = "";
        }}
      />
    </label>
  );
}
