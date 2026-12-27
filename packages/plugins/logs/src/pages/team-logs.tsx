import { PageHeader } from "@ever-one/ui";
import ScrollText from "lucide-solid/icons/scroll-text";
import { Show } from "solid-js";
import { FilterBar, type Filters, LogTable, useFilters } from "../shared";

export default function TeamLogs() {
  const [filters, setFilters] = useFilters();
  return (
    <>
      <PageHeader
        docs="platform/observability"
        local="0 logs --follow"
        title="Logs"
        description="Requests, builds and runtime output across the team's projects, newest first."
        icon={<ScrollText class="h-4 w-4" />}
      />
      <FilterBar filters={filters()} onChange={setFilters} />
      {/* Keyed: a feed is one list; other filters make a new one. */}
      <Show when={JSON.stringify(filters())} keyed>
        {(key) => (
          <LogTable filters={JSON.parse(key) as Filters} tailTopic={null} onFilter={setFilters} />
        )}
      </Show>
    </>
  );
}
