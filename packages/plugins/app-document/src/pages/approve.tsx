import { api, can, me } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, Input, Textarea } from "@ever-one/ui";
import { createSignal, Show } from "solid-js";

const normalize = (input: string) =>
  input
    .trim()
    .toLowerCase()
    .replace(/^sha256:/, "");

// A private key or a copied block with extra material must never reach the API.
async function matches(pem: string, fingerprint: string) {
  const match =
    /^-----BEGIN PUBLIC KEY-----\r?\n([a-zA-Z0-9+/=\r\n]+)\r?\n-----END PUBLIC KEY-----$/.exec(pem);
  if (!match?.[1] || !/^[a-f0-9]{64}$/.test(fingerprint)) return false;
  try {
    const spki = Uint8Array.from(atob(match[1]), (letter) => letter.charCodeAt(0));
    await crypto.subtle.importKey("spki", spki, { name: "ECDSA", namedCurve: "P-256" }, false, [
      "verify",
    ]);
    const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", spki));
    return Array.from(hash, (byte) => byte.toString(16).padStart(2, "0")).join("") === fingerprint;
  } catch {
    return false;
  }
}

export default function Approve(props: { workspace: string; done: (changed: boolean) => void }) {
  const [name, setName] = createSignal("");
  const [key, setKey] = createSignal("");
  const [fingerprint, setFingerprint] = createSignal("");
  const [start, setStart] = createSignal(new Date().toISOString().slice(0, 10));
  const [end, setEnd] = createSignal("");
  const [error, setError] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  const close = () => {
    if (!saving()) props.done(false);
  };

  async function approve(event: SubmitEvent) {
    event.preventDefault();
    if (saving()) return;
    const input = {
      workspace_id: props.workspace,
      name: name().trim(),
      public_key: key().trim(),
      fingerprint: normalize(fingerprint()),
      valid_from: `${start()}T00:00:00Z`,
      valid_until: `${end()}T00:00:00Z`,
    };
    setError("");
    if (!input.name || !/^[a-zA-Z0-9 ._-]+$/.test(input.name)) {
      setError(
        "Enter a publisher name using letters, numbers, spaces, dots, hyphens or underscores.",
      );
      return;
    }
    if (end() <= start() || Date.parse(input.valid_until) <= Date.now()) {
      setError("Choose a future end date after the start date.");
      return;
    }
    setSaving(true);
    try {
      if (!(await matches(input.public_key, input.fingerprint))) {
        setError(
          "Check the P-256 public key and its 64-digit fingerprint. They must match. Use a secure browser connection.",
        );
        return;
      }
      if (!can("app-document:sign_trust") || me()?.workspace.id !== input.workspace_id) {
        setError("The workspace or your access changed. Reopen this page.");
        return;
      }
      await api.post("/v1/actions/app-document.signers.add", { input });
      props.done(true);
    } catch {
      setError(
        "Could not approve this publisher. Check your access and the existing publisher records.",
      );
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog
      open={true}
      onOpenChange={(open) => {
        if (!open) close();
      }}
      title="Approve a publisher"
      description={
        "Allow signed App releases from this publisher in " +
        (me()?.workspace.name ?? "this workspace") +
        ". Each App still needs its own permissions."
      }
      footer={
        <>
          <Button type="button" variant="secondary" disabled={saving()} onClick={close}>
            Cancel
          </Button>
          <Button type="submit" form="approve-publisher" loading={saving()}>
            Approve publisher
          </Button>
        </>
      }
    >
      <form id="approve-publisher" onSubmit={approve}>
        <fieldset class="min-w-0 space-y-4" disabled={saving()}>
          <Field label="Publisher name" for="publisher-name">
            <Input
              required
              id="publisher-name"
              maxLength={100}
              value={name()}
              onInput={(e) => setName(e.currentTarget.value)}
            />
          </Field>
          <Field
            label="Public key (PEM)"
            for="publisher-key"
            hint="Paste the P-256 public key from publisher.pem. Keep your private key on your computer."
          >
            <Textarea
              required
              id="publisher-key"
              rows={4}
              maxLength={4096}
              autocomplete="off"
              spellcheck={false}
              class="font-mono text-xs"
              value={key()}
              onInput={(e) => setKey(e.currentTarget.value)}
            />
          </Field>
          <Field
            label="SHA-256 fingerprint"
            for="publisher-fingerprint"
            hint="Get the full fingerprint directly from the publisher through a separate trusted channel."
          >
            <Textarea
              required
              id="publisher-fingerprint"
              rows={2}
              maxLength={71}
              autocomplete="off"
              spellcheck={false}
              class="break-all font-mono text-xs"
              value={fingerprint()}
              onInput={(e) => setFingerprint(e.currentTarget.value)}
            />
          </Field>
          <div class="grid gap-3 sm:grid-cols-2">
            <Field label="Start date (UTC)" for="publisher-from">
              <Input
                required
                id="publisher-from"
                type="date"
                value={start()}
                onInput={(e) => setStart(e.currentTarget.value)}
              />
            </Field>
            <Field
              label="End date (UTC)"
              for="publisher-until"
              hint="Approval ends at midnight as this day begins."
            >
              <Input
                required
                id="publisher-until"
                type="date"
                value={end()}
                onInput={(e) => setEnd(e.currentTarget.value)}
              />
            </Field>
          </div>
          <Show when={error()}>
            <Alert tone="danger">{error()}</Alert>
          </Show>
        </fieldset>
      </form>
    </Dialog>
  );
}
