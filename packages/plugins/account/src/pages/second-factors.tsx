/**
 * Account → Security: passkeys, authenticator apps and recovery codes (spec 044 decision 26a).
 * A second factor is what a team that requires one asks its members to hold, and what an approval
 * rule's `recent_auth_minutes` accepts as a fresh proof.
 */
import { ApiProblem, api } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
  Dialog,
  EmptyState,
  Field,
  Input,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import { createResource, createSignal, For, Show } from "solid-js";

interface Factor {
  id: string;
  kind: "totp" | "passkey";
  name: string;
  confirmed: boolean;
  created_at: string | null;
  last_used_at: string | null;
}

interface Factors {
  factors: Factor[];
  recovery_codes_left: number;
}

interface TotpEnrolment {
  id: string;
  secret: string;
  otpauth_url: string;
}

interface PasskeyEnrolment {
  id: string;
  options: { publicKey: Record<string, unknown> };
}

function message(error: unknown): string {
  return error instanceof ApiProblem ? error.detail || error.message : String(error);
}

// ── WebAuthn's binary fields travel as base64url ────────────────────────────

function fromB64url(text: string): ArrayBuffer {
  const base64 = text.replace(/-/g, "+").replace(/_/g, "/");
  const padded = base64 + "=".repeat((4 - (base64.length % 4)) % 4);
  const bytes = Uint8Array.from(atob(padded), (c) => c.charCodeAt(0));
  return bytes.buffer;
}

function toB64url(buffer: ArrayBuffer): string {
  let text = "";
  for (const byte of new Uint8Array(buffer)) text += String.fromCharCode(byte);
  return btoa(text).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** The server's registration options as `navigator.credentials.create` takes them. */
export function creationOptions(json: Record<string, unknown>): PublicKeyCredentialCreationOptions {
  const user = json.user as { id: string; name: string; displayName: string };
  const exclude =
    (json.excludeCredentials as { type: "public-key"; id: string }[] | undefined) ?? [];
  return {
    ...(json as unknown as PublicKeyCredentialCreationOptions),
    challenge: fromB64url(json.challenge as string),
    user: { ...user, id: fromB64url(user.id) },
    excludeCredentials: exclude.map((c) => ({ type: c.type, id: fromB64url(c.id) })),
  };
}

/** What the browser made, as the server reads it (`PublicKeyCredential.toJSON()`'s shape). */
export function registrationAnswer(credential: PublicKeyCredential) {
  const response = credential.response as AuthenticatorAttestationResponse;
  return {
    id: credential.id,
    type: credential.type,
    response: {
      clientDataJSON: toB64url(response.clientDataJSON),
      attestationObject: toB64url(response.attestationObject),
    },
  };
}

const KIND_LABEL: Record<Factor["kind"], string> = {
  passkey: "Passkey",
  totp: "Authenticator app",
};

const when = (at: string | null) => (at ? new Date(at).toLocaleDateString() : "never");

export function SecondFactors() {
  const [data, { refetch }] = createResource(() => api.get<Factors>("/v1/account/factors"));
  const [totp, setTotp] = createSignal<TotpEnrolment | null>(null);
  const [code, setCode] = createSignal("");
  const [codes, setCodes] = createSignal<string[] | null>(null);
  const [removing, setRemoving] = createSignal<Factor | null>(null);
  const [busy, setBusy] = createSignal(false);
  const passkeys = typeof window !== "undefined" && "PublicKeyCredential" in window;

  const confirmed = () => (data()?.factors ?? []).filter((f) => f.confirmed);

  const finish = (answer: { recovery_codes?: string[] | null }) => {
    if (answer.recovery_codes?.length) setCodes(answer.recovery_codes);
    void refetch();
  };

  const addPasskey = async () => {
    setBusy(true);
    try {
      const enrolment = await api.post<PasskeyEnrolment>("/v1/account/factors/passkey", {
        name: "Passkey",
      });
      const credential = (await navigator.credentials.create({
        publicKey: creationOptions(enrolment.options.publicKey),
      })) as PublicKeyCredential | null;
      if (!credential) return;
      finish(
        await api.post(`/v1/account/factors/${enrolment.id}/confirm`, {
          passkey: registrationAnswer(credential),
        }),
      );
      toast("Passkey added");
    } catch (error) {
      // The person closing the browser's prompt is not an error worth a red toast.
      if (error instanceof DOMException && error.name === "NotAllowedError") return;
      toast("Could not add the passkey", { description: message(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  const startTotp = async () => {
    setBusy(true);
    try {
      setCode("");
      setTotp(
        await api.post<TotpEnrolment>("/v1/account/factors/totp", { name: "Authenticator app" }),
      );
    } catch (error) {
      toast("Could not start", { description: message(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  const confirmTotp = async () => {
    const enrolment = totp();
    if (!enrolment) return;
    setBusy(true);
    try {
      const answer = await api.post<{ recovery_codes?: string[] | null }>(
        `/v1/account/factors/${enrolment.id}/confirm`,
        { code: code().replace(/\s/g, "") },
      );
      setTotp(null);
      finish(answer);
      toast("Authenticator app added");
    } catch (error) {
      toast("That code did not match", { description: message(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  const remove = async () => {
    const factor = removing();
    if (!factor) return;
    setBusy(true);
    try {
      await api.delete(`/v1/account/factors/${factor.id}`);
      setRemoving(null);
      void refetch();
      toast(`${factor.name} removed`);
    } catch (error) {
      toast("Could not remove it", { description: message(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  const renewCodes = async () => {
    setBusy(true);
    try {
      const answer = await api.post<{ recovery_codes: string[] }>("/v1/account/recovery-codes");
      setCodes(answer.recovery_codes);
      void refetch();
    } catch (error) {
      toast("Could not make new codes", { description: message(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card class="mb-6">
      <CardHeader>
        <CardTitle>Second factors</CardTitle>
        <CardDescription>
          A passkey or an authenticator app proves it's you. Teams can require one, and approvals
          can ask for a fresh proof.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <div class="mb-4 flex flex-wrap justify-end gap-2">
          <Show when={passkeys}>
            <Button variant="secondary" size="sm" disabled={busy()} onClick={addPasskey}>
              Add a passkey
            </Button>
          </Show>
          <Button variant="secondary" size="sm" disabled={busy()} onClick={startTotp}>
            Add an authenticator app
          </Button>
        </div>
        <Show
          when={confirmed().length > 0}
          fallback={
            <EmptyState
              title="No second factor yet"
              description="Add a passkey on this device, or an authenticator app on your phone."
            />
          }
        >
          <Table>
            <THead>
              <tr>
                <Th>Name</Th>
                <Th>Kind</Th>
                <Th>Added</Th>
                <Th>Last used</Th>
                <Th align="right">
                  <span class="sr-only">Actions</span>
                </Th>
              </tr>
            </THead>
            <tbody>
              <For each={confirmed()}>
                {(f) => (
                  <Tr>
                    <Td class="font-medium">{f.name}</Td>
                    <Td>
                      <Badge tone="neutral">{KIND_LABEL[f.kind]}</Badge>
                    </Td>
                    <Td class="text-muted-foreground">{when(f.created_at)}</Td>
                    <Td class="text-muted-foreground">{when(f.last_used_at)}</Td>
                    <Td align="right">
                      <Button size="sm" variant="ghost" onClick={() => setRemoving(f)}>
                        Remove
                      </Button>
                    </Td>
                  </Tr>
                )}
              </For>
            </tbody>
          </Table>
          <div class="mt-4 flex flex-wrap items-center justify-between gap-2 text-sm">
            <span class="text-muted-foreground">
              {data()?.recovery_codes_left ?? 0} recovery codes left. Each works once, if you lose
              your factors.
            </span>
            <Button size="sm" variant="ghost" disabled={busy()} onClick={renewCodes}>
              Make new recovery codes
            </Button>
          </div>
        </Show>
      </CardContent>

      <Dialog
        open={totp() !== null}
        onOpenChange={(open) => !open && setTotp(null)}
        title="Add an authenticator app"
        description="Add this account to your authenticator app, then enter the code it shows."
        footer={
          <>
            <Button variant="secondary" onClick={() => setTotp(null)}>
              Cancel
            </Button>
            <Button disabled={busy() || code().replace(/\s/g, "").length < 6} onClick={confirmTotp}>
              Confirm
            </Button>
          </>
        }
      >
        <div class="space-y-4">
          <p class="text-sm">
            On a phone, <a href={totp()?.otpauth_url}>open it in your authenticator app</a>.
            Elsewhere, enter this key by hand:
          </p>
          <code class="block break-all rounded-md bg-surface-secondary p-3 text-xs tracking-wider">
            {totp()?.secret}
          </code>
          <Field label="Code" for="totp-code">
            <Input
              id="totp-code"
              inputMode="numeric"
              autocomplete="one-time-code"
              maxLength={8}
              placeholder="123456"
              value={code()}
              onInput={(e) => setCode(e.currentTarget.value)}
            />
          </Field>
        </div>
      </Dialog>

      <Dialog
        open={codes() !== null}
        onOpenChange={(open) => !open && setCodes(null)}
        title="Save your recovery codes"
        description="Each works once, if you lose your passkeys and your phone. This is the only time they are shown."
        footer={
          <Button
            onClick={() => {
              void navigator.clipboard?.writeText((codes() ?? []).join("\n"));
              toast("Copied");
            }}
          >
            Copy
          </Button>
        }
      >
        <ul class="grid grid-cols-2 gap-2 rounded-md bg-surface-secondary p-3 font-mono text-xs">
          <For each={codes() ?? []}>{(c) => <li>{c}</li>}</For>
        </ul>
      </Dialog>

      <Dialog
        open={removing() !== null}
        onOpenChange={(open) => !open && setRemoving(null)}
        title={`Remove ${removing()?.name ?? "this factor"}?`}
        description="You will no longer be able to use it to prove it's you."
        footer={
          <>
            <Button variant="secondary" onClick={() => setRemoving(null)}>
              Cancel
            </Button>
            <Button variant="destructive" disabled={busy()} onClick={remove}>
              Remove
            </Button>
          </>
        }
      >
        <Show when={confirmed().length === 1}>
          <Alert tone="warning">
            It is your last second factor. A team that requires one will not let you remove it.
          </Alert>
        </Show>
      </Dialog>
    </Card>
  );
}
