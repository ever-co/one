import { A, can } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import CloudIcon from "lucide-solid/icons/cloud";
import { CloudsSection } from "../clouds";
import { useTeamCompute } from "../team-data";

// ── /infrastructure/clouds ──────────────────────────────────────────────────

/** The cloud providers the team can connect, under Infrastructure. */
export default function CloudsPage() {
  const team = useTeamCompute();
  return (
    <>
      <PageHeader
        docs="platform/compute"
        title="Cloud providers"
        description="Accounts the team connects so Ever One can create servers in them. A server made in a connected cloud is listed with the team's other servers."
        icon={<CloudIcon class="h-4 w-4" />}
      />
      <CloudsSection
        title="Providers this installation offers"
        clouds={team.clouds}
        refetch={team.refetchClouds}
        manage={can("compute:manage")}
        rates={team.rates()}
      />
      <p class="text-xs text-muted-foreground">
        The servers themselves are on the{" "}
        <A href="/infrastructure/servers" class="text-primary hover:underline">
          Servers
        </A>{" "}
        page.
      </p>
    </>
  );
}
