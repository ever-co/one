// A resource's source other than a Git repository (spec 029 decisions 1, 26): an uploaded folder
// (an archive, validated by the platform) or a container image.
import { api, problemMessage } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  buttonVariants,
  CopyAsCli,
  Field,
  Input,
  NativeSelect,
  toast,
} from "@ever-one/ui";
import Upload from "lucide-solid/icons/upload";
import { createSignal, Show } from "solid-js";
import { archiveProblem, imageSource, UPLOAD_DIRECT_MAX } from "./model";

const q = encodeURIComponent;

/** An upload as `GET /v1/sources/uploads/{id}` shows it. */
interface UploadView {
  id: string;
  status: "receiving" | "validating" | "ready" | "refused" | "expired" | string;
  refused_reason: string | null;
  entries: number | null;
}

/** Where the platform asks the archive to be put when it is declared first (over 100 MiB). */
interface UploadStart {
  upload: UploadView;
  put: { method: string; url: string; headers: Record<string, string>; then: string };
  complete: string;
}

/** The session's CSRF token, for the requests the API client cannot make (a raw body). */
function csrf(): string | undefined {
  const match = document.cookie.match(/(?:^|;\s*)one_csrf=([^;]+)/);
  return match?.[1] ? decodeURIComponent(match[1]) : undefined;
}

/** Sends `body` as it is; the problem's words when the server refuses. */
async function send(
  method: string,
  url: string,
  body: Blob,
  headers: Record<string, string>,
): Promise<Response> {
  const own = url.startsWith("/") || url.startsWith(window.location.origin);
  const sent: Record<string, string> = { accept: "application/json" };
  for (const [name, value] of Object.entries(headers)) {
    // The browser sets the length itself.
    if (name.toLowerCase() !== "content-length") sent[name] = value;
  }
  if (own) {
    const token = csrf();
    if (token) sent["x-one-csrf"] = token;
  }
  const response = await fetch(url, {
    method,
    body,
    headers: sent,
    credentials: own ? "same-origin" : "omit",
  });
  if (!response.ok) {
    const problem = (await response.json().catch(() => ({}))) as {
      detail?: string;
      title?: string;
    };
    throw new Error(problem.detail || problem.title || `${response.status}`);
  }
  return response;
}

const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** Upload a folder as an archive: the platform validates it, then the resource builds from it. */
export function UploadPanel(props: {
  resource: string;
  spec: Record<string, unknown>;
  onDone: () => void;
}) {
  const [over, setOver] = createSignal(false);
  const [state, setState] = createSignal<string | null>(null);
  const [problem, setProblem] = createSignal<string | null>(null);

  const upload = async (file: File) => {
    const why = archiveProblem(file.name, file.size);
    if (why) {
      setProblem(why);
      return;
    }
    setProblem(null);
    try {
      let view: UploadView;
      setState(`Sending ${file.name}…`);
      if (file.size <= UPLOAD_DIRECT_MAX) {
        const response = await send(
          "POST",
          `/v1/sources/resources/${q(props.resource)}/uploads`,
          file,
          {
            "content-type": "application/octet-stream",
          },
        );
        view = (await response.json()) as UploadView;
      } else {
        const started = await api.post<UploadStart>(
          `/v1/sources/resources/${q(props.resource)}/uploads`,
          { size_bytes: file.size },
        );
        await send(started.put.method, started.put.url, file, started.put.headers);
        if (started.put.then === "complete") await api.post(started.complete, {});
        view = started.upload;
      }
      setState("Checking the archive…");
      for (let i = 0; i < 120 && view.status !== "ready"; i++) {
        if (view.status === "refused" || view.status === "expired") {
          throw new Error(`The archive was refused: ${view.refused_reason ?? view.status}.`);
        }
        await wait(1500);
        view = await api.get<UploadView>(`/v1/sources/uploads/${q(view.id)}`);
      }
      if (view.status !== "ready")
        throw new Error("The archive is still being checked: look again shortly.");
      await api.patch(`/v1/resources/${q(props.resource)}`, {
        spec: { ...props.spec, source: { kind: "upload", upload_id: view.id } },
      });
      toast("Source set", {
        tone: "success",
        description: `The resource builds from ${file.name} (${view.entries ?? 0} files).`,
      });
      props.onDone();
    } catch (e) {
      setProblem(e instanceof Error ? e.message : problemMessage(e));
    }
    setState(null);
  };

  return (
    <div class="space-y-3">
      <Show when={problem()}>
        <Alert tone="danger" title="Not uploaded">
          {problem()}
        </Alert>
      </Show>
      <label
        for="source-upload"
        class={`flex cursor-pointer flex-col items-center gap-2 rounded-lg border-2 border-dashed p-6 text-center text-sm focus-within:outline focus-within:outline-2 ${over() ? "border-primary bg-muted" : "border-border"}`}
        onDragOver={(e) => {
          e.preventDefault();
          setOver(true);
        }}
        onDragLeave={() => setOver(false)}
        onDrop={(e) => {
          e.preventDefault();
          setOver(false);
          const file = e.dataTransfer?.files?.[0];
          if (file) void upload(file);
        }}
      >
        <Upload class="h-5 w-5 text-muted-foreground" />
        <span>
          Drop an archive of the folder here (.zip, .tar, .tar.gz or .tar.zst, up to 500 MiB).
        </span>
        <input
          id="source-upload"
          type="file"
          class="sr-only"
          accept=".zip,.tar,.tgz,.gz,.zst,.tzst"
          disabled={state() !== null}
          onChange={(e) => {
            const file = e.currentTarget.files?.[0];
            if (file) void upload(file);
            e.currentTarget.value = "";
          }}
        />
        <span class={buttonVariants({ variant: "secondary" })}>Choose an archive</span>
        <Show when={state()}>
          {(text) => (
            <span class="text-muted-foreground" role="status">
              {text()}
            </span>
          )}
        </Show>
      </label>
      <CopyAsCli command={`ever-one deploy --dir . --resource ${props.resource}`} />
    </div>
  );
}

/** Run a container image: a tag, a digest, or the newest tag that matches. */
export function ImagePanel(props: {
  resource: string;
  spec: Record<string, unknown>;
  onDone: () => void;
}) {
  const [repository, setRepository] = createSignal("");
  const [pin, setPin] = createSignal<"tag" | "digest" | "track">("tag");
  const [value, setValue] = createSignal("");
  const [mode, setMode] = createSignal<"tag" | "semver" | "regex">("semver");
  const [problem, setProblem] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    const built = imageSource({
      repository: repository(),
      pin: pin(),
      value: value(),
      track_mode: mode(),
    });
    if (built.problem !== undefined) {
      setProblem(built.problem);
      return;
    }
    setBusy(true);
    setProblem(null);
    try {
      await api.patch(`/v1/resources/${q(props.resource)}`, {
        spec: { ...props.spec, source: built.source },
      });
      toast("Source set", { tone: "success", description: `The resource runs ${repository()}.` });
      props.onDone();
    } catch (e) {
      setProblem(problemMessage(e));
    }
    setBusy(false);
  };

  return (
    <form class="space-y-4" onSubmit={submit} noValidate>
      <Show when={problem()}>
        <Alert tone="danger" title="Not set">
          {problem()}
        </Alert>
      </Show>
      <Field
        label="Image"
        for="source-image"
        hint="A public image, such as nginx or ghcr.io/acme/web."
      >
        <Input
          id="source-image"
          placeholder="ghcr.io/acme/web"
          autocomplete="off"
          spellcheck={false}
          value={repository()}
          onInput={(e) => setRepository(e.currentTarget.value)}
        />
      </Field>
      <div class="grid gap-4 sm:grid-cols-2">
        <Field label="Which version" for="source-image-pin">
          <NativeSelect
            id="source-image-pin"
            value={pin()}
            onChange={(e) => setPin(e.currentTarget.value as "tag" | "digest" | "track")}
          >
            <option value="tag">A tag</option>
            <option value="digest">A digest</option>
            <option value="track">The newest tag that matches</option>
          </NativeSelect>
        </Field>
        <Show when={pin() === "track"}>
          <Field label="Matching" for="source-image-mode">
            <NativeSelect
              id="source-image-mode"
              value={mode()}
              onChange={(e) => setMode(e.currentTarget.value as "tag" | "semver" | "regex")}
            >
              <option value="semver">A version range</option>
              <option value="tag">One moving tag</option>
              <option value="regex">A pattern</option>
            </NativeSelect>
          </Field>
        </Show>
      </div>
      <Field
        label={pin() === "tag" ? "Tag" : pin() === "digest" ? "Digest" : "Range, tag or pattern"}
        for="source-image-value"
        hint={
          pin() === "tag"
            ? "Such as 1.27."
            : pin() === "digest"
              ? "sha256: and 64 hexadecimal digits."
              : "Such as ^1.27, latest, or ^v\\d+$."
        }
      >
        <Input
          id="source-image-value"
          autocomplete="off"
          spellcheck={false}
          value={value()}
          onInput={(e) => setValue(e.currentTarget.value)}
        />
      </Field>
      <Button type="submit" loading={busy()}>
        Use this image
      </Button>
    </form>
  );
}
