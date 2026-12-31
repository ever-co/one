import { A, api, can, me } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, Input, Section } from "@ever-one/ui";
import { createSignal, Show } from "solid-js";
import { ReadAccess } from "./read-access";
import type { Deployment } from "./shared";

interface Review {
  status: "review";
  rights: string[];
  deployment: string;
  confirmation: "pending" | "confirmed" | "revoked" | "another_session" | "changed";
  hash: string;
  selection: {
    workspace_id: string;
    resource: string;
    target: string;
    source: string;
    publisher: string;
    package: string;
    attachment: string;
  };
  proposal: {
    name: string;
    publisher: string;
    envelope: string;
    package: string;
    targetKind: string;
    image: string;
    route: { host: string; target: string; access: unknown; rights: unknown[] };
    gateway: { gateway: string };
  };
}

export function BundleReview(props: { deployment: Deployment }) {
  const key = () => {
    const d = props.deployment;
    const ws = me()?.workspace.id;
    return ws && d.resourceId && d.releaseId
      ? [ws, d.id, d.releaseId, d.resourceId].join("/")
      : undefined;
  };
  return (
    <Show keyed when={key()}>
      {(_identity) => <Placement deployment={props.deployment} />}
    </Show>
  );
}

function Placement(props: { deployment: Deployment }) {
  const workspace = me()?.workspace.id;
  const d = props.deployment;
  const url = `/v1/deployments/resources/${encodeURIComponent(d.resourceId ?? "")}/bundle/review`;
  const selection = { workspace_id: workspace, deployment: d.id };
  const [review, setReview] = createSignal<Review>();
  const [error, setError] = createSignal("");
  const [message, setMessage] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [fingerprint, setFingerprint] = createSignal("");
  const normalized = () =>
    fingerprint()
      .trim()
      .toLowerCase()
      .replace(/^sha256:/, "");
  const matches = () =>
    /^[0-9a-f]{64}$/.test(normalized()) &&
    `sha256:${normalized()}` === review()?.proposal.publisher;

  async function act(decision: "review" | "confirm" | "revoke") {
    if (
      busy() ||
      workspace !== me()?.workspace.id ||
      !can("deployments:create") ||
      d.id !== props.deployment.id
    )
      return;
    const current = review();
    if (decision === "confirm" && (current?.confirmation !== "pending" || !matches())) return;
    if (decision === "revoke" && current?.confirmation !== "confirmed") return;
    setBusy(true);
    setError("");
    setMessage("");
    try {
      if (decision === "review") {
        const value = await api.post<Review>(url, { ...selection, decision });
        const s = value.selection;
        const p = value.proposal;
        if (
          value.status !== "review" ||
          !Array.isArray(value.rights) ||
          !value.rights.every((line) => typeof line === "string") ||
          value.deployment !== d.id ||
          s.workspace_id !== workspace ||
          s.resource !== d.resourceId ||
          s.target !== d.target ||
          p.route.target !== d.target ||
          p.publisher !== s.publisher ||
          p.envelope !== s.attachment ||
          !s.package.endsWith(`@${p.package}`) ||
          !/^sha256:[a-f0-9]{64}$/.test(value.hash)
        )
          throw new Error();
        setFingerprint("");
        setReview(value);
      } else {
        const result = await api.post<{ status: string; deployment: string }>(url, {
          ...selection,
          decision,
          ...(decision === "confirm"
            ? { hash: current?.hash, publisher: current?.proposal.publisher }
            : {}),
        });
        if (
          result.deployment !== d.id ||
          result.status !== (decision === "confirm" ? "confirmed" : "revoked")
        )
          throw new Error();
        setReview(undefined);
        setMessage(
          decision === "confirm"
            ? "Placement confirmed. Check Approvals for any additional App permissions."
            : "Confirmation withdrawn. The next deployment check will stop.",
        );
      }
    } catch {
      setReview(undefined);
      setError(
        decision === "review"
          ? "No placement is available for this session. Check the requesting account and try again after deployment starts."
          : "Check the current placement before retrying. Your session or the release may have changed.",
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <Section title="Private App placement">
      <div class="space-y-3 pb-4 text-sm">
        <p>Only the requesting account can confirm the development host and signed image.</p>
        <Show when={error()}>
          <Alert tone="danger" title={error()} />
        </Show>
        <Show when={message()}>
          <p role="status">
            {message()}{" "}
            <A class="underline" href="/approvals">
              Open approvals
            </A>
          </p>
        </Show>
        <Button loading={busy() && !review()} onClick={() => void act("review")}>
          Review placement
        </Button>
      </div>
      <Show when={review()} keyed>
        {(v) => (
          <Dialog
            open
            onOpenChange={(open) => {
              if (!open && !busy()) setReview(undefined);
            }}
            title={`Review ${v.proposal.name}`}
            description={`Development in ${me()?.workspace.name ?? "this workspace"}`}
            footer={
              <>
                <Button variant="secondary" disabled={busy()} onClick={() => setReview(undefined)}>
                  Close
                </Button>
                <Show when={v.confirmation === "pending"}>
                  <Button
                    disabled={!matches()}
                    loading={busy()}
                    onClick={() => void act("confirm")}
                  >
                    Confirm placement
                  </Button>
                </Show>
                <Show when={v.confirmation === "confirmed"}>
                  <Button variant="destructive" loading={busy()} onClick={() => void act("revoke")}>
                    Withdraw confirmation
                  </Button>
                </Show>
              </>
            }
          >
            <div class="min-w-0 space-y-4 text-sm [overflow-wrap:anywhere]">
              <dl class="space-y-3">
                <div>
                  <dt class="text-muted-foreground">Host</dt>
                  <dd class="font-medium">{v.proposal.route.host}</dd>
                </div>
                <div>
                  <dt class="text-muted-foreground">Release</dt>
                  <dd>{v.selection.source}</dd>
                </div>
                <div>
                  <dt class="text-muted-foreground">Target and gateway</dt>
                  <dd>
                    {v.proposal.targetKind} · {d.target} · {v.proposal.gateway.gateway}
                  </dd>
                </div>
                <div>
                  <dt class="text-muted-foreground">Container image</dt>
                  <dd>
                    <code class="text-xs">{v.proposal.image}</code>
                  </dd>
                </div>
              </dl>
              <Show when={v.rights.length}>
                <ReadAccess
                  subject={{
                    workspace_id: v.selection.workspace_id,
                    resource: v.selection.resource,
                    deployment: v.deployment,
                  }}
                  placement={v.hash}
                  digest={v.proposal.package}
                  sentences={v.rights}
                  current={v.confirmation === "pending" || v.confirmation === "confirmed"}
                />
              </Show>
              <details>
                <summary class="cursor-pointer">Package and access details</summary>
                <pre class="mt-2 whitespace-pre-wrap text-xs">
                  {JSON.stringify(
                    {
                      access: v.proposal.route.access,
                      rights: v.proposal.route.rights,
                      package: v.selection.package,
                      attachment: v.selection.attachment,
                      placement: v.hash,
                    },
                    null,
                    2,
                  )}
                </pre>
              </details>
              <Show
                when={v.confirmation === "pending"}
                fallback={
                  <p>
                    {
                      (
                        {
                          confirmed:
                            "You confirmed this placement in this session. Withdrawal stops future checks and leaves completed actions in place.",
                          revoked:
                            "Confirmation was withdrawn. Request a new deployment to continue.",
                          changed:
                            "The proposal changed. Stop this deployment and review a new plan.",
                          another_session:
                            "This placement was confirmed in another browser session.",
                        } as Record<string, string>
                      )[v.confirmation]
                    }
                  </p>
                }
              >
                <Field
                  label="Publisher fingerprint"
                  for="placement-key"
                  hint="Paste the SHA-256 fingerprint from your verified install plan."
                >
                  <Input
                    id="placement-key"
                    value={fingerprint()}
                    autocomplete="off"
                    onInput={(e) => setFingerprint(e.currentTarget.value)}
                  />
                </Field>
                <Show when={fingerprint() && !matches()}>
                  <p role="alert">This fingerprint does not match the signed release.</p>
                </Show>
              </Show>
            </div>
          </Dialog>
        )}
      </Show>
    </Section>
  );
}
