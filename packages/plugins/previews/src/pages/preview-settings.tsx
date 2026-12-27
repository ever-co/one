import { api, can, problemMessage, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  Button,
  Card,
  CardContent,
  Field,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  toast,
} from "@ever-one/ui";
import Settings2 from "lucide-solid/icons/settings-2";
import { createSignal, Show } from "solid-js";
import { PROJECT_NOT_FOUND, type Settings, settingsUrl, topics } from "../shared";

// ── /projects/:projectId/previews/settings (spec 033 §3) ────────────────────

/** A whole number from a form field, or `undefined` when it is empty. */
const whole = (text: string): number | undefined => {
  const trimmed = text.trim();
  return trimmed === "" ? undefined : Number.parseInt(trimmed, 10);
};

/**
 * The settings people change most. Saving sends the whole object back (the API replaces it): what
 * the form does not show goes back as it was read.
 */
function SettingsForm(props: { slug: string; settings: Settings; saved: () => void }) {
  const s = props.settings;
  const [pullRequests, setPullRequests] = createSignal(s.pull_requests);
  const [untrusted, setUntrusted] = createSignal(s.untrusted);
  const [template, setTemplate] = createSignal(s.template ?? "");
  const [maxActive, setMaxActive] = createSignal(String(s.max_active));
  const [idle, setIdle] = createSignal(String(s.idle_ttl_days));
  const [maxAge, setMaxAge] = createSignal(String(s.max_age_days));
  const [sleep, setSleep] = createSignal(s.sleep_after_hours ? String(s.sleep_after_hours) : "");
  const [busy, setBusy] = createSignal(false);
  const editable = () => can("previews:manage");
  const save = async (event: Event) => {
    event.preventDefault();
    setBusy(true);
    const next: Settings = {
      ...s,
      pull_requests: pullRequests(),
      untrusted: untrusted(),
      template: template().trim() || undefined,
      max_active: whole(maxActive()) ?? s.max_active,
      idle_ttl_days: whole(idle()) ?? s.idle_ttl_days,
      max_age_days: whole(maxAge()) ?? s.max_age_days,
      sleep_after_hours: whole(sleep()),
    };
    if (next.template === undefined) delete next.template;
    if (next.sleep_after_hours === undefined) delete next.sleep_after_hours;
    try {
      await api.put(settingsUrl(props.slug), next);
      toast("Settings saved", { tone: "success" });
      props.saved();
    } catch (error) {
      toast("Could not save the settings", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <form onSubmit={save}>
      <Card>
        <CardContent class="grid gap-4 pt-4 sm:grid-cols-2">
          <Field
            label="Pull requests"
            for="pr-previews"
            hint="On: every pull request the filters let through gets a preview"
          >
            <NativeSelect
              id="pr-previews"
              value={pullRequests()}
              disabled={!editable()}
              onChange={(e) => setPullRequests(e.currentTarget.value as Settings["pull_requests"])}
            >
              <option value="off">Off: only previews asked for</option>
              <option value="on">On</option>
            </NativeSelect>
          </Field>
          <Field
            label="Untrusted pull requests"
            for="untrusted"
            hint="From a fork, or by someone who may not write to the repository"
          >
            <NativeSelect
              id="untrusted"
              value={untrusted()}
              disabled={!editable()}
              onChange={(e) => setUntrusted(e.currentTarget.value as Settings["untrusted"])}
            >
              <option value="off">Nothing is built</option>
              <option value="approve">A member approves each commit</option>
              <option value="build-without-secrets">Built without secrets</option>
            </NativeSelect>
          </Field>
          <Field
            label="Template environment"
            for="template"
            hint="Empty: staging, else development, else production"
          >
            <Input
              id="template"
              value={template()}
              disabled={!editable()}
              onInput={(e) => setTemplate(e.currentTarget.value)}
            />
          </Field>
          <Field label="Previews at once" for="max-active" hint="1 to 50; more wait for a slot">
            <Input
              id="max-active"
              type="number"
              min="1"
              max="50"
              value={maxActive()}
              disabled={!editable()}
              onInput={(e) => setMaxActive(e.currentTarget.value)}
            />
          </Field>
          <Field label="Removed after idle days" for="idle" hint="Days without a deploy">
            <Input
              id="idle"
              type="number"
              min="1"
              max="90"
              value={idle()}
              disabled={!editable()}
              onInput={(e) => setIdle(e.currentTarget.value)}
            />
          </Field>
          <Field label="Removed after days" for="max-age" hint="From creation; extending adds 30">
            <Input
              id="max-age"
              type="number"
              min="1"
              max="365"
              value={maxAge()}
              disabled={!editable()}
              onInput={(e) => setMaxAge(e.currentTarget.value)}
            />
          </Field>
          <Field
            label="Sleep after hours"
            for="sleep"
            hint="Without a deploy or a wake; empty: never sleeps"
          >
            <Input
              id="sleep"
              type="number"
              min="1"
              max="720"
              value={sleep()}
              disabled={!editable()}
              onInput={(e) => setSleep(e.currentTarget.value)}
            />
          </Field>
        </CardContent>
      </Card>
      <Show when={editable()}>
        <div class="mt-4 flex justify-end">
          <Button type="submit" disabled={busy()}>
            Save settings
          </Button>
        </div>
      </Show>
    </form>
  );
}

export default function PreviewSettings() {
  const params = useParams<{ projectId: string }>();
  const [settings, { refetch }] = useLiveQuery(
    () => api.get<Settings>(settingsUrl(params.projectId)),
    topics,
  );
  return (
    <>
      <PageHeader
        title="Preview settings"
        description="When previews are made, what untrusted pull requests get, how many run and how long they live."
        icon={<Settings2 class="h-4 w-4" />}
        docs="platform/previews"
        local={`ever-one previews settings ${params.projectId}`}
      />
      <Loaded
        resource={settings}
        subject="the settings"
        onRetry={refetch}
        notFound={PROJECT_NOT_FOUND}
      >
        {(s) => <SettingsForm slug={params.projectId} settings={s()} saved={refetch} />}
      </Loaded>
    </>
  );
}
