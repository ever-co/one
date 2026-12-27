import { A, ApiProblem, api, me, problemMessage, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Card,
  CardContent,
  Field,
  Input,
  LinkButton,
  PageHeader,
  Textarea,
} from "@ever-one/ui";
import MessageSquareText from "lucide-solid/icons/message-square-text";
import { createEffect, createMemo, createSignal, on, Show } from "solid-js";
import {
  contactReason,
  emptyForm,
  type FieldErrors,
  type Field as FieldName,
  fieldOfProblem,
  type LeadForm,
  leadBody,
  MAX_COMPANY,
  MAX_EMAIL,
  MAX_MESSAGE,
  MAX_NAME,
  messageLength,
  RATE_LIMITED,
  type Received,
  receivedMessage,
  splitName,
  validateLead,
} from "../model";

// ── /contact?reason= ────────────────────────────────────────────────────────

function Breadcrumb() {
  return (
    <nav aria-label="Breadcrumb" class="mb-4 text-sm text-muted-foreground">
      <ol class="flex items-center gap-1.5">
        <li>
          <A href="/settings/billing" class="hover:text-foreground hover:underline">
            Billing
          </A>
        </li>
        <li aria-hidden="true">→</li>
        <li aria-current="page" class="text-foreground">
          Contact sales
        </li>
      </ol>
    </nav>
  );
}

export default function ContactPage() {
  const [params] = useSearchParams();
  const reason = createMemo(() => contactReason(params.reason));
  const [form, setForm] = createSignal<LeadForm>(emptyForm());
  const [errors, setErrors] = createSignal<FieldErrors>({});
  const [problem, setProblem] = createSignal<{
    tone: "info" | "danger";
    title: string;
    text: string;
  } | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [received, setReceived] = createSignal<{ reason: string; email: string } | null>(null);

  // Start from the account's name and email; whatever the person types wins.
  createEffect(
    on(
      () => me()?.account,
      (account) => {
        if (!account) return;
        const name = splitName(account.name);
        setForm((f) => ({
          ...f,
          first_name: f.first_name || name.first_name,
          last_name: f.last_name || name.last_name,
          email: f.email || account.email,
        }));
      },
    ),
  );

  const set = <K extends keyof LeadForm>(key: K, value: LeadForm[K]) => {
    setForm((f) => ({ ...f, [key]: value }));
    if (key !== "kubernetes" && errors()[key as FieldName]) {
      setErrors((e) => ({ ...e, [key]: undefined }));
    }
  };

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setProblem(null);
    const found = validateLead(form());
    setErrors(found);
    if (Object.keys(found).length > 0) return;
    setBusy(true);
    try {
      const body = leadBody(form(), reason());
      const answer = await api.post<Received>("/v1/contact", body);
      setReceived({ reason: answer?.reason || body.reason, email: body.email });
    } catch (error) {
      if (error instanceof ApiProblem && error.status === 429) {
        setProblem({ tone: "info", title: "We have your requests", text: RATE_LIMITED });
      } else if (error instanceof ApiProblem && error.status === 400) {
        const field = fieldOfProblem(error.detail);
        if (field) setErrors({ [field]: problemMessage(error) });
        else setProblem({ tone: "danger", title: "Check the form", text: problemMessage(error) });
      } else {
        setProblem({
          tone: "danger",
          title: "Could not send the request",
          text: problemMessage(error),
        });
      }
    } finally {
      setBusy(false);
    }
  };

  const text = (key: FieldName) => form()[key];

  return (
    <>
      <Breadcrumb />
      <PageHeader
        title="Contact sales"
        description={`Tell us about your team and what you need from ${reason()}. We answer by email.`}
        icon={<MessageSquareText class="h-4 w-4" />}
      />
      <Show
        when={received()}
        fallback={
          <Card class="max-w-2xl">
            <CardContent class="pt-5">
              <form class="space-y-4" novalidate onSubmit={(e) => void submit(e)}>
                <Show when={problem()}>
                  {(p) => (
                    <Alert tone={p().tone} title={p().title}>
                      <p class="mt-1">{p().text}</p>
                    </Alert>
                  )}
                </Show>
                <div class="grid gap-4 sm:grid-cols-2">
                  <Field label="First name" for="contact-first-name" error={errors().first_name}>
                    <Input
                      id="contact-first-name"
                      autocomplete="given-name"
                      maxLength={MAX_NAME}
                      value={text("first_name")}
                      aria-invalid={Boolean(errors().first_name)}
                      onInput={(e) => set("first_name", e.currentTarget.value)}
                    />
                  </Field>
                  <Field label="Last name" for="contact-last-name" error={errors().last_name}>
                    <Input
                      id="contact-last-name"
                      autocomplete="family-name"
                      maxLength={MAX_NAME}
                      value={text("last_name")}
                      aria-invalid={Boolean(errors().last_name)}
                      onInput={(e) => set("last_name", e.currentTarget.value)}
                    />
                  </Field>
                </div>
                <Field label="Work email" for="contact-email" error={errors().email}>
                  <Input
                    id="contact-email"
                    type="email"
                    autocomplete="email"
                    maxLength={MAX_EMAIL}
                    value={text("email")}
                    aria-invalid={Boolean(errors().email)}
                    onInput={(e) => set("email", e.currentTarget.value)}
                  />
                </Field>
                <Field label="Company" for="contact-company" error={errors().company}>
                  <Input
                    id="contact-company"
                    autocomplete="organization"
                    maxLength={MAX_COMPANY}
                    value={text("company")}
                    aria-invalid={Boolean(errors().company)}
                    onInput={(e) => set("company", e.currentTarget.value)}
                  />
                </Field>
                <div class="grid gap-4 sm:grid-cols-2">
                  <Field
                    label="Employees"
                    for="contact-employees"
                    hint="Roughly; 0 to 10,000,000."
                    error={errors().employees}
                  >
                    <Input
                      id="contact-employees"
                      inputMode="numeric"
                      placeholder="0"
                      value={text("employees")}
                      aria-invalid={Boolean(errors().employees)}
                      onInput={(e) => set("employees", e.currentTarget.value)}
                    />
                  </Field>
                  <Field
                    label="Servers"
                    for="contact-servers"
                    hint="That your apps run on today."
                    error={errors().servers}
                  >
                    <Input
                      id="contact-servers"
                      inputMode="numeric"
                      placeholder="0"
                      value={text("servers")}
                      aria-invalid={Boolean(errors().servers)}
                      onInput={(e) => set("servers", e.currentTarget.value)}
                    />
                  </Field>
                </div>
                <label class="flex cursor-pointer items-center gap-2 text-sm">
                  <input
                    type="checkbox"
                    class="h-4 w-4 accent-primary"
                    checked={form().kubernetes}
                    onChange={(e) => set("kubernetes", e.currentTarget.checked)}
                  />
                  Requires Kubernetes
                </label>
                <Field
                  label="Message"
                  for="contact-message"
                  hint={`${messageLength(text("message")).toLocaleString("en-US")} / ${MAX_MESSAGE.toLocaleString("en-US")} characters`}
                  error={errors().message}
                >
                  <Textarea
                    id="contact-message"
                    rows={6}
                    maxLength={MAX_MESSAGE}
                    value={text("message")}
                    aria-invalid={Boolean(errors().message)}
                    onInput={(e) => set("message", e.currentTarget.value)}
                  />
                </Field>
                <div class="flex justify-end">
                  <Button type="submit" loading={busy()}>
                    Send request
                  </Button>
                </div>
              </form>
            </CardContent>
          </Card>
        }
      >
        {(done) => (
          <div class="max-w-2xl space-y-4">
            <Alert tone="success" title="Request received">
              <p class="mt-1">{receivedMessage(done().reason, done().email)}</p>
            </Alert>
            <LinkButton href="/settings/billing" variant="secondary">
              Back to billing
            </LinkButton>
          </div>
        )}
      </Show>
    </>
  );
}
