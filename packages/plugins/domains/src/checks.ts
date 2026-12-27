// The getting-started checks this plugin contributes (spec 046 decision 17): small, so the
// plugin's definition stays light; its cards load on their own.
import { api } from "@ever-one/plugin-sdk";

/** Getting started: the team has a custom domain. */
export async function hasADomain(): Promise<boolean> {
  return (await api.get<unknown[]>("/v1/domains")).length > 0;
}
