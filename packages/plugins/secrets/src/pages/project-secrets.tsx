import { useParams } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import { SecretsScreen } from "../shared";

// ── /projects/:projectId/secrets ────────────────────────────────────────────

export default function ProjectSecrets() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        local="0 secret ls"
        title="Secrets"
        description="This project's values, per environment. Saved values are never shown again."
        icon={<KeyRound class="h-4 w-4" />}
      />
      <SecretsScreen project={params.projectId} />
    </>
  );
}
