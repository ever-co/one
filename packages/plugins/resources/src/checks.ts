// The getting-started checks this plugin contributes (spec 046 decision 17): small, so the
// plugin's definition stays light; its cards load on their own.
import { api } from "@ever-one/plugin-sdk";

/** Getting started: the team has a resource in some project. */
export async function hasAResource(): Promise<boolean> {
  const { projects } = await api.get<{ projects: { slug: string }[] }>("/v1/projects");
  for (const p of projects.slice(0, 25)) {
    const list = await api.get<unknown[]>(`/v1/resources?project=${encodeURIComponent(p.slug)}`);
    if (list.length > 0) return true;
  }
  return false;
}
