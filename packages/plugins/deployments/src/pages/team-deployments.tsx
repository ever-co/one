import { useSearchParams } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import Rocket from "lucide-solid/icons/rocket";
import { Show } from "solid-js";
import { DeploymentList, EnvironmentFilter } from "../shared";

// ── /deployments ────────────────────────────────────────────────────────────

export default function TeamDeployments() {
  const [params, setParams] = useSearchParams();
  const env = () => (typeof params.env === "string" ? params.env : "");
  return (
    <>
      <PageHeader
        docs="platform/deployments"
        local="0 deployments"
        title="Deployments"
        description="Every deploy across the team's projects, newest first. Status updates live."
        icon={<Rocket class="h-4 w-4" />}
        actions={
          <EnvironmentFilter value={env()} onChange={(v) => setParams({ env: v || undefined })} />
        }
      />
      {/* Keyed: a feed is one list; another environment is a new one. */}
      <Show when={env() || "*"} keyed>
        {(key) => <DeploymentList env={key === "*" ? "" : key} />}
      </Show>
    </>
  );
}
