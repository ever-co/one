// The getting-started checks this plugin contributes (spec 046 decision 17): small, so the
// plugin's definition stays light; its cards load on their own.
import { api } from "@ever-one/plugin-sdk";

/** Getting started: something to run resources on. */
export async function hasATarget(): Promise<boolean> {
  const [servers, targets] = await Promise.all([
    api.get<unknown[]>("/v1/compute/servers"),
    api.get<unknown[]>("/v1/compute/targets").catch(() => [] as unknown[]),
  ]);
  return servers.length > 0 || targets.length > 0;
}
