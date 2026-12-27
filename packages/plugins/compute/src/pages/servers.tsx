import { A, can } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import ServerIcon from "lucide-solid/icons/server";
import { ServersSection } from "../servers";
import { useTeamCompute } from "../team-data";

// ── /infrastructure/servers ─────────────────────────────────────────────────

/** The team's servers, under Infrastructure. */
export default function ServersPage() {
  const team = useTeamCompute();
  return (
    <>
      <PageHeader
        docs="platform/compute"
        title="Servers"
        description="Machines the team's work runs on: your own, managed ones, or ones in a cloud you connected. Each runs the Ever One agent, is a target that resources can be placed on, and can run the team's jobs."
        icon={<ServerIcon class="h-4 w-4" />}
      />
      <ServersSection
        title="The team's servers"
        description="Read again every 30 seconds: a server is online when its agent was heard from in the last 90."
        data={team.servers}
        clouds={team.cloudList()}
        teamRunner={team.teamRunner()}
        manage={can("compute:manage")}
        rates={team.rates()}
        onRunnerChanged={team.refetchView}
      />
      <p class="text-xs text-muted-foreground">
        Which server runs the team's jobs by default is set in{" "}
        <A href="/settings/compute" class="text-primary hover:underline">
          Team settings, Compute
        </A>
        ; machines in a cloud are added once the cloud is connected in{" "}
        <A href="/infrastructure/clouds" class="text-primary hover:underline">
          Cloud providers
        </A>
        .
      </p>
    </>
  );
}
