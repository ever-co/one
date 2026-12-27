import { EmptyState, LinkButton } from "@ever-one/ui";
import Compass from "lucide-solid/icons/compass";

export function NotFound() {
  return (
    <EmptyState
      icon={<Compass class="h-5 w-5" />}
      level={1}
      title="Page not found"
      description="The page you asked for does not exist, or you do not have access to it."
      action={<LinkButton href="/">Back to projects</LinkButton>}
    />
  );
}
