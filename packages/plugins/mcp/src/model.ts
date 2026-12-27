/** The authorization request the consent page answers, read from its query string. */
export interface ConsentRequest {
  client_id: string;
  redirect_uri: string;
  code_challenge: string;
  state?: string;
  scope?: string;
  resource?: string;
}

/** The request in `search`, or `null` when a required part is missing. */
export function consentRequest(search: string): ConsentRequest | null {
  const q = new URLSearchParams(search);
  const client_id = q.get("client_id");
  const redirect_uri = q.get("redirect_uri");
  const code_challenge = q.get("code_challenge");
  if (!client_id || !redirect_uri || !code_challenge) return null;
  const optional = (k: string) => q.get(k) ?? undefined;
  return {
    client_id,
    redirect_uri,
    code_challenge,
    state: optional("state"),
    scope: optional("scope"),
    resource: optional("resource"),
  };
}

/**
 * Permissions the server never grants an MCP client, whatever it asks for (`ever-auth:*` is the
 * person's own GitHub token; `NEVER_FOR_MCP` in `crates/plugins/mcp/src/oauth.rs`).
 */
const NEVER_FOR_MCP = ["ever-auth:"];

/**
 * Requested scopes, as the person reads them (`projects:read` stays as it is): only those the
 * server will grant, so the page never lists what the client will not get.
 */
export function scopeList(scope: string | undefined): string[] {
  return (scope ?? "")
    .split(/\s+/)
    .filter((s) => /^[a-z_-]+:[a-z_-]+$/.test(s))
    .filter((s) => !NEVER_FOR_MCP.some((prefix) => s.startsWith(prefix)));
}
