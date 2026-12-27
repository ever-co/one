/** What happened to the mirrored config file in the project's repository. */
export interface ConfigWrite {
  status: "committed" | "unchanged" | "deferred";
  sha?: string;
  reason?: string;
}

/** One sentence on a {@link ConfigWrite}, for a toast; `undefined` when there was none. */
export function gitNote(git: ConfigWrite | null | undefined): string | undefined {
  if (!git) return undefined;
  if (git.status === "committed") {
    return git.sha ? `Committed to the repository (${git.sha.slice(0, 7)}).` : "Committed.";
  }
  if (git.status === "unchanged") return "The repository already had it.";
  return `Not in the repository yet${git.reason ? `: ${git.reason}` : ""}.`;
}
