// The palette's hosting results: a project's resources and environments by `environment/name`, and
// a pasted id. Pure, run by `node --test` as it is.

/** What the palette needs of a resource. */
export interface PaletteResource {
  id: string;
  name: string;
  kind: string;
  environment: string;
}

/** A palette result: what it says, its hint, and the page it opens. */
export interface PaletteItem {
  label: string;
  hint: string;
  href: string;
}

const e = encodeURIComponent;

/** A resource id pasted whole (`res_01…`): its permalink, which works from any project. */
export function pastedResource(query: string): PaletteItem | null {
  const id = query.trim();
  return /^res_[0-9A-Za-z]{8,}$/.test(id)
    ? { label: `Open ${id}`, hint: "Resource id", href: `/r/${e(id)}` }
    : null;
}

/**
 * The project's resources and environments matching the query, best first: an exact name, then a
 * name that starts with it, then one that contains it. `production/web` matches the environment
 * and the name; a bare word matches either, or the kind.
 */
export function matchHosting(
  project: string,
  resources: PaletteResource[],
  environments: string[],
  query: string,
  limit = 6,
): PaletteItem[] {
  const q = query.trim().toLowerCase();
  if (!q) return [];
  const [envPart, namePart] = q.includes("/") ? q.split("/", 2) : [null, q];
  const score = (text: string, part: string) =>
    text === part ? 0 : text.startsWith(part) ? 1 : text.includes(part) ? 2 : 3;

  const scored: { item: PaletteItem; rank: number }[] = [];
  for (const r of resources) {
    const name = r.name.toLowerCase();
    const env = r.environment.toLowerCase();
    let rank: number;
    if (envPart !== null) {
      const envRank = score(env, envPart);
      const nameRank = namePart ? score(name, namePart) : 0;
      if (envRank === 3 || nameRank === 3) continue;
      rank = envRank + nameRank;
    } else {
      rank = Math.min(score(name, q), score(env, q) + 1, r.kind.toLowerCase() === q ? 2 : 3);
      if (rank >= 3) continue;
    }
    scored.push({
      item: {
        label: `${r.environment}/${r.name}`,
        hint: r.kind,
        href: `/projects/${e(project)}/env/${e(r.environment)}/r/${e(r.name)}`,
      },
      rank,
    });
  }
  if (envPart === null) {
    for (const env of environments) {
      const rank = score(env.toLowerCase(), q);
      if (rank === 3) continue;
      scored.push({
        item: {
          label: env,
          hint: "Environment",
          href: `/projects/${e(project)}/resources?env=${e(env)}`,
        },
        rank,
      });
    }
  }
  return scored
    .sort((a, b) => a.rank - b.rank || a.item.label.localeCompare(b.item.label))
    .slice(0, limit)
    .map((s) => s.item);
}
