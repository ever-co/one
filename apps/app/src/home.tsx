import { EmptyState, LinkButton, PageHeader } from "@ever-one/ui";
import LayoutDashboard from "lucide-solid/icons/layout-dashboard";

/** Shown at `/` only when no plugin (normally `projects`) claims the landing route. */
export function Home() {
  return (
    <>
      <PageHeader
        title="Welcome to Ever One"
        description="The hosted home for your Ever Zero apps."
        icon={<LayoutDashboard class="h-4 w-4" />}
      />
      <EmptyState
        title="Nothing here yet"
        description="Enable the projects plugin to land on your projects."
        action={<LinkButton href="/hello">Open the reference plugin</LinkButton>}
      />
    </>
  );
}
