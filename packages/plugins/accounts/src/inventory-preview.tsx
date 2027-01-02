import { Alert, Button, Dialog, docsHref, Input, Label } from "@ever-one/ui";
import { createSignal, For, onCleanup, Show } from "solid-js";
import { accounts } from "./api";
import type { PreviewServer } from "./model";
import { focusSoon } from "./parts";

/** The page keys this action by workspace. Closing the dialog discards the entire preview. */
export function InventoryPreview() {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <Button variant="secondary" onClick={() => setOpen(true)}>
        Preview Hetzner Cloud
      </Button>
      <Show when={open()}>
        <PreviewDialog onClose={() => setOpen(false)} />
      </Show>
    </>
  );
}

function PreviewDialog(props: { onClose: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  const [servers, setServers] = createSignal<PreviewServer[]>();
  const controller = new AbortController();
  const { signal } = controller;
  let token: HTMLInputElement | undefined;
  onCleanup(() => {
    controller.abort();
    if (token) token.value = "";
  });

  async function preview() {
    if (!token || busy() || !token.reportValidity()) return;
    setFailed(false);
    setBusy(true);
    try {
      // Keep the secret out of reactive state and clear it before waiting for a response.
      const request = accounts.previewHetzner(token.value, signal);
      token.value = "";
      const result = await request;
      if (!signal.aborted) setServers(result);
    } catch {
      // Provider and transport errors can include the submitted credential.
      if (!signal.aborted) {
        token.value = "";
        setFailed(true);
        focusSoon("#preview-token");
      }
    } finally {
      if (!signal.aborted) setBusy(false);
    }
  }

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
      title="Preview Hetzner Cloud servers"
      description="One reads the project once. It saves no account or token, starts no scans and adds no servers to your fleet."
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            {servers() ? "Done" : "Cancel"}
          </Button>
          <Show when={!servers()}>
            <Button disabled={busy()} onClick={preview}>
              {busy() ? "Reading servers…" : "Preview servers"}
            </Button>
          </Show>
        </>
      }
    >
      <div class="space-y-4">
        <Show when={failed()}>
          <Alert tone="danger" title="Could not read the servers">
            Check the project's read-only token and enter it again.
          </Alert>
        </Show>
        <p role="status" class="text-sm font-medium empty:hidden">
          <Show when={servers()}>
            {(items) =>
              items().length === 0
                ? "No servers in this project."
                : `${items().length} ${items().length === 1 ? "server" : "servers"} in this project`
            }
          </Show>
        </p>
        <Show
          when={servers()}
          fallback={
            <div>
              <Label for="preview-token">Read-only project token</Label>
              <Input
                ref={token}
                id="preview-token"
                type="password"
                autocomplete="off"
                spellcheck={false}
                required
                disabled={busy()}
                pattern="[!-~]{1,256}"
                title="Use 1 to 256 printable ASCII characters without spaces."
                aria-describedby="preview-token-help"
              />
              <p id="preview-token-help" class="mt-2 text-xs text-muted-foreground">
                Create a read-only API token in the Hetzner Cloud project. Revoke it after this
                preview.
              </p>
            </div>
          }
        >
          {(items) => (
            <Show when={items().length}>
              <ul class="divide-y divide-border text-sm">
                <For each={items()}>
                  {(server) => (
                    <li class="space-y-1 py-3 [overflow-wrap:anywhere]">
                      <p class="font-medium">
                        {server.name}{" "}
                        <span class="font-normal text-muted-foreground">#{server.id}</span>
                      </p>
                      <Show when={server.details}>
                        <p>{server.details}</p>
                      </Show>
                      <Show when={server.hardware}>
                        <p class="text-xs text-muted-foreground">{server.hardware}</p>
                      </Show>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          )}
        </Show>
        <a
          class="text-sm font-medium underline underline-offset-4"
          href={docsHref("platform/connected-accounts")}
          target="_blank"
          rel="noopener noreferrer"
        >
          How to enrol a server manually
        </a>
      </div>
    </Dialog>
  );
}
