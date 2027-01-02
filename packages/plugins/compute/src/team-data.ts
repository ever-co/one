import { api, useLiveQuery } from "@ever-one/plugin-sdk";
import { createResource } from "solid-js";
import type { ByoRates, Cloud } from "./model";
import { topics, useComputeView, useServers } from "./shared";

/**
 * What the team's infrastructure pages share: its servers (re-read every 30 s), the clouds it can
 * connect, the runner it chose, and billing's rates for its own machines (none when self-hosting).
 */
export function useTeamCompute() {
  const [view, { refetch: refetchView }] = useComputeView();
  const servers = useServers();
  const [clouds, { refetch: refetchClouds }] = useLiveQuery(
    () => api.get<Cloud[]>("/v1/compute/clouds"),
    topics,
  );
  const cloudList = () => (clouds.error ? [] : (clouds() ?? []));
  const [billing] = createResource(() =>
    api
      .get<{ rates?: ByoRates | null }>("/v1/billing")
      .then((b) => b.rates ?? null)
      .catch(() => null),
  );
  const rates = () => billing() ?? null;
  /** The runner the team itself chose (not the installation's default). */
  const teamRunner = () => {
    const v = view.error ? undefined : view();
    return v?.runner.source === "team" ? v.runner.selected : null;
  };
  return { view, refetchView, servers, clouds, refetchClouds, cloudList, rates, teamRunner };
}
