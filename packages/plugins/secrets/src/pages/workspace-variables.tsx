import { api } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import Variable from "lucide-solid/icons/variable";
import { createResource, createSignal } from "solid-js";
import { VariablesOf } from "../variables";

// ── /secrets/variables ──────────────────────────────────────────────────────

export default function WorkspaceVariables() {
  const [own, setOwn] = createSignal<string[]>([]);
  const [bindings] = createResource(() =>
    api.get<{ bindings: { label: string }[] }>("/v1/secrets/bindings").then(
      (b) => b.bindings.map((x) => x.label),
      () => [] as string[],
    ),
  );
  return (
    <>
      <PageHeader
        local="ever-one vars list --workspace"
        title="Shared variables"
        description="Values every project of the workspace can use. Secrets are write-only: a saved value is never shown again."
        icon={<Variable class="h-4 w-4" />}
      />
      <VariablesOf
        place={{ workspace: true }}
        shared
        title="Shared by the workspace"
        description={`A resource refers to one as \${{ workspace.NAME }}, or receives it without asking when it is inherited.`}
        context={{ workspace: own(), bindings: bindings() ?? [] }}
        onNames={setOwn}
      />
    </>
  );
}
