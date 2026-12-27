import { api, can, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Badge,
  type BadgeTone,
  Button,
  Dialog,
  Field,
  formatDateTime,
  Input,
  Loaded,
  Section,
  StatusChip,
  type StatusTone,
  Textarea,
  toast,
} from "@ever-one/ui";
import { createSignal, For, Show } from "solid-js";
import { topics } from "./shared";

/** A certificate the team's hosts are served with (`domains.certificates`); never its key. */
export interface KeptCertificate {
  id: string;
  host: string;
  source: string;
  not_after: string;
  issuer: string | null;
}

const SOURCE: Record<string, { label: string; tone: BadgeTone }> = {
  uploaded: { label: "Uploaded", tone: "primary" },
  "one-dns01": { label: "Issued by Ever One", tone: "info" },
  "node-acme": { label: "Obtained by a server", tone: "neutral" },
  plugin: { label: "For a resource's files", tone: "neutral" },
  "installation-wildcard": { label: "Installation", tone: "neutral" },
};

const DAY = 24 * 60 * 60 * 1000;

/** How a certificate's end reads: ended, ending within 30 days, or valid. */
export function ending(notAfter: string, now = Date.now()): { label: string; tone: StatusTone } {
  const left = Date.parse(notAfter) - now;
  if (left <= 0) return { label: "Ended", tone: "danger" };
  if (left <= 30 * DAY) return { label: `Ends in ${Math.ceil(left / DAY)} days`, tone: "warning" };
  return { label: "Valid", tone: "success" };
}

const action = <T,>(name: string, input: Record<string, unknown>) =>
  api.post<T>(`/v1/actions/${name}`, { input });

function Upload(props: { onUploaded: () => void }) {
  const [host, setHost] = createSignal("");
  const [chain, setChain] = createSignal("");
  const [key, setKey] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await action("domains.certificate-upload", {
        host: host().trim(),
        chain_pem: chain(),
        key_pem: key(),
      });
      toast(`Certificate for ${host().trim()} uploaded`, {
        description: "Every server answering the domain serves it from now on.",
        tone: "success",
      });
      setHost("");
      setChain("");
      setKey("");
      props.onUploaded();
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <form class="mt-4 grid gap-4" onSubmit={submit}>
      <Field
        label="Domain"
        for="certificate-host"
        error={error()}
        hint="A verified domain of the team, a verified wildcard, or a host one label below one."
      >
        <Input
          id="certificate-host"
          required
          maxLength={253}
          autocomplete="off"
          spellcheck={false}
          placeholder="www.example.com"
          value={host()}
          onInput={(e) => setHost(e.currentTarget.value.toLowerCase())}
        />
      </Field>
      <div class="grid gap-4 sm:grid-cols-2">
        <Field label="Certificate chain (PEM)" for="certificate-chain">
          <Textarea
            id="certificate-chain"
            required
            rows={6}
            spellcheck={false}
            class="font-mono text-xs"
            placeholder="-----BEGIN CERTIFICATE-----"
            value={chain()}
            onInput={(e) => setChain(e.currentTarget.value)}
          />
        </Field>
        <Field
          label="Private key (PEM)"
          for="certificate-key"
          hint="Kept encrypted, and never shown again."
        >
          <Textarea
            id="certificate-key"
            required
            rows={6}
            spellcheck={false}
            autocomplete="off"
            class="font-mono text-xs"
            placeholder="-----BEGIN PRIVATE KEY-----"
            value={key()}
            onInput={(e) => setKey(e.currentTarget.value)}
          />
        </Field>
      </div>
      <div>
        <Button
          type="submit"
          loading={busy()}
          disabled={!host().trim() || !chain().trim() || !key().trim()}
        >
          Upload certificate
        </Button>
      </div>
    </form>
  );
}

/**
 * The team's certificates (spec H06 decisions 9, 10a, 8): those uploaded, those Ever One issued
 * and those the servers obtained, by host, with when each ends; uploading one for a verified
 * domain, and removing an uploaded one (the servers go back to their own).
 */
export function Certificates() {
  const [certificates, { refetch }] = useLiveQuery(
    () => action<KeptCertificate[]>("domains.certificates", {}),
    topics,
  );
  const [removing, setRemoving] = createSignal<KeptCertificate | null>(null);
  const [busy, setBusy] = createSignal(false);
  const remove = async () => {
    const c = removing();
    if (!c) return;
    setBusy(true);
    try {
      await action("domains.certificate-remove", { host: c.host });
      toast(`Certificate for ${c.host} removed`);
      setRemoving(null);
      refetch();
    } catch (error) {
      toast("Could not remove it", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Section
      title="Certificates"
      description="What your hosts are served with. Servers obtain and renew their own; upload one to use yours instead."
    >
      <Loaded resource={certificates} subject="certificates" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={<p class="text-sm text-muted-foreground">No certificate yet.</p>}
          >
            <ul class="divide-y divide-border text-sm">
              <For each={list()}>
                {(c) => (
                  <li class="flex flex-wrap items-center gap-2 py-2">
                    <span class="font-medium break-all">{c.host}</span>
                    <Badge tone={SOURCE[c.source]?.tone ?? "neutral"}>
                      {SOURCE[c.source]?.label ?? c.source}
                    </Badge>
                    <StatusChip tone={ending(c.not_after).tone} label={ending(c.not_after).label} />
                    <span class="text-muted-foreground">
                      until {formatDateTime(c.not_after)}
                      <Show when={c.issuer}>{(issuer) => <> · {issuer()}</>}</Show>
                    </span>
                    <Show when={c.source === "uploaded" && can("domains:write")}>
                      <Button
                        size="sm"
                        variant="ghost"
                        class="ml-auto"
                        onClick={() => setRemoving(c)}
                      >
                        Remove
                      </Button>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
      <Show when={can("domains:write")}>
        <Upload onUploaded={refetch} />
      </Show>
      <Dialog
        open={removing() !== null}
        onOpenChange={(o) => !o && setRemoving(null)}
        title={`Remove the certificate for ${removing()?.host ?? ""}?`}
        description="The servers answering it go back to the certificates they obtain themselves."
        footer={
          <>
            <Button variant="secondary" onClick={() => setRemoving(null)}>
              Cancel
            </Button>
            <Button variant="destructive" loading={busy()} onClick={() => void remove()}>
              Remove
            </Button>
          </>
        }
      />
    </Section>
  );
}
