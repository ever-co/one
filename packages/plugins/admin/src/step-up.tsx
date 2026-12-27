import { api, problemMessage } from "@ever-one/plugin-sdk";
import { Alert, Button, Field, Input, Section, toast } from "@ever-one/ui";
import { createMemo, createSignal, Show } from "solid-js";
import { cleanCode, codeError, type Elevation, type Enrollment, groupSecret } from "./model";
import { encodeQr, qrPath } from "./qr";
import { CopyField } from "./shared";

/** A 6-digit code, posted to `path`; the answer's `elevated_until` goes to `onDone`. */
function CodeForm(props: {
  id: string;
  path: string;
  action: string;
  onDone: (until: string | null) => void;
}) {
  const [code, setCode] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    const problem = codeError(code());
    setError(problem);
    if (problem) return;
    setBusy(true);
    try {
      const answer = await api.post<Elevation>(props.path, { code: cleanCode(code()) });
      props.onDone(answer?.elevated_until ?? null);
    } catch (err) {
      setError(problemMessage(err));
      setCode("");
    } finally {
      setBusy(false);
    }
  };
  return (
    <form novalidate class="flex flex-wrap items-start gap-2" onSubmit={(e) => void submit(e)}>
      <div class="w-44">
        <Field label="6-digit code" for={props.id} error={error()}>
          <Input
            id={props.id}
            inputMode="numeric"
            autocomplete="one-time-code"
            maxLength={7}
            class="font-mono tracking-widest"
            value={code()}
            aria-invalid={error() !== null}
            onInput={(e) => setCode(e.currentTarget.value)}
          />
        </Field>
      </div>
      <Button type="submit" class="mt-6" loading={busy()}>
        {props.action}
      </Button>
    </form>
  );
}

/** The otpauth:// link as a QR code, drawn here (nothing leaves the page). */
function QrCode(props: { text: string }) {
  const code = createMemo(() => {
    try {
      return encodeQr(props.text);
    } catch {
      return null; // too long for a QR code: the link and secret below still work
    }
  });
  return (
    <Show when={code()}>
      {(c) => {
        const n = () => c().size + 8;
        return (
          <svg
            viewBox={`0 0 ${n()} ${n()}`}
            class="h-52 w-52 shrink-0 rounded-md border border-border"
            role="img"
            aria-label="QR code of the setup link, for an authenticator app"
            shape-rendering="crispEdges"
          >
            <rect width={n()} height={n()} fill="#ffffff" />
            <path d={qrPath(c())} fill="#000000" />
          </svg>
        );
      }}
    </Show>
  );
}

/** First visit (or an unfinished one): enrol an authenticator, confirm a code, and continue. */
export function Enrol(props: { pending: boolean; onElevated: (until: string | null) => void }) {
  const [enrollment, setEnrollment] = createSignal<Enrollment | null>(null);
  const [busy, setBusy] = createSignal(false);
  const start = async () => {
    setBusy(true);
    try {
      setEnrollment(await api.post<Enrollment>("/v1/admin/totp/enroll"));
    } catch (error) {
      toast("Could not start the setup", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Section
      title="Set up two-factor confirmation"
      description="Staff tools ask for a code from an authenticator app (TOTP) when you open them, and again every 30 minutes."
    >
      <Show
        when={enrollment()}
        fallback={
          <div class="space-y-4">
            <Show when={props.pending}>
              <Alert tone="info" title="Setup was started but not finished">
                <p class="mt-1">
                  Starting again issues a new secret; the earlier one stops working.
                </p>
              </Alert>
            </Show>
            <Button loading={busy()} onClick={() => void start()}>
              Set up an authenticator
            </Button>
          </div>
        }
      >
        {(e) => (
          <div class="flex flex-col gap-6 @2xl/main:flex-row @2xl/main:items-start">
            <QrCode text={e().otpauth_url} />
            <div class="min-w-0 flex-1 space-y-4">
              <p class="text-sm text-muted-foreground">
                Scan the code with your authenticator app, or enter the secret by hand. It is shown
                only now.
              </p>
              <CopyField
                id="admin-totp-secret"
                label="Secret"
                value={groupSecret(e().secret)}
                copy={e().secret}
              />
              <CopyField id="admin-totp-url" label="Setup link" value={e().otpauth_url} />
              <CodeForm
                id="admin-totp-confirm"
                path="/v1/admin/totp/confirm"
                action="Turn on and continue"
                onDone={props.onElevated}
              />
            </div>
          </div>
        )}
      </Show>
    </Section>
  );
}

/** Enrolled, not elevated (or the 30 minutes ran out): one code to continue. */
export function Elevate(props: { ended: boolean; onElevated: (until: string | null) => void }) {
  return (
    <Section
      title="Confirm it's you"
      description="Enter the code from your authenticator app to use the staff tools for 30 minutes."
    >
      <Show when={props.ended}>
        <Alert tone="info" class="mb-4">
          The staff session ended. Enter a new code to continue.
        </Alert>
      </Show>
      <CodeForm
        id="admin-elevate"
        path="/v1/admin/elevate"
        action="Continue"
        onDone={props.onElevated}
      />
    </Section>
  );
}
