// The browser never opens a repository or asks One to run a command.
// Keep this copy helper a subset of the CLI's literal public URL grammar.
// Rebuild commands from allowlisted tokens only, including the workspace.
const github =
  /^https:\/\/github\.com\/([a-zA-Z0-9-]{1,39})\/([a-zA-Z0-9._-]{1,104})(?:\/releases\/tag\/([a-zA-Z0-9][a-zA-Z0-9._+-]{0,127}))?\/?$/;

export const workspaceId = (id: string) => /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/.test(id);

export function installCommand(input: string, workspace?: string): string | undefined {
  const match = github.exec(input.trim());
  if (!match?.[1] || !match[2]) return;
  const owner = match[1];
  const repo = match[2].replace(/\.git$/, "");
  const tag = match[3];
  if (
    owner.startsWith("-") ||
    owner.endsWith("-") ||
    !repo ||
    repo.length > 100 ||
    repo.endsWith(".") ||
    /\.git$/i.test(repo) ||
    (tag && (tag.includes("..") || tag.endsWith(".")))
  )
    return;
  if (workspace !== undefined && !workspaceId(workspace)) return;
  const url = `https://github.com/${owner.toLowerCase()}/${repo.toLowerCase()}`;
  return `ever one install ${url}${tag ? `/releases/tag/${tag}` : ""}${workspace ? ` --publisher-workspace ${workspace}` : ""}`;
}
