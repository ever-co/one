import { api, refreshSession, useNavigate } from "@ever-one/plugin-sdk";
import { Button, Card, CardContent, Field, Input, PageHeader, toast } from "@ever-one/ui";
import Users from "lucide-solid/icons/users";
import { createSignal } from "solid-js";
import { act } from "../shared";

// ── /teams/new ──────────────────────────────────────────────────────────────

export default function NewTeam() {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    const ok = await act("Could not create the team", () =>
      api.post("/v1/teams", { name: name().trim() }),
    );
    setBusy(false);
    if (ok) {
      await refreshSession();
      toast("Team created", { tone: "success" });
      navigate("/settings/team?tab=invitations");
    }
  };
  return (
    <div class="mx-auto max-w-lg">
      <PageHeader
        title="Create a team"
        description="Teams share projects, deployments and billing. You can invite people next."
        icon={<Users class="h-4 w-4" />}
      />
      <Card>
        <CardContent class="pt-5">
          <form class="space-y-4" onSubmit={submit}>
            <Field label="Team name" for="team-name">
              <Input
                id="team-name"
                required
                maxLength={64}
                placeholder="Acme"
                value={name()}
                onInput={(e) => setName(e.currentTarget.value)}
              />
            </Field>
            <div class="flex justify-end">
              <Button type="submit" loading={busy()}>
                Create team
              </Button>
            </div>
          </form>
        </CardContent>
      </Card>
    </div>
  );
}
