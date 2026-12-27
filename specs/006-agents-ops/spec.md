# Spec 006: Agents & ops

**Parent:** [spec 001](../001-platform/spec.md), [rules.md](../001-platform/rules.md).

This spec covers the `mcp` server, the `ever-one` operator CLI and the `admin` app (staff scopes + TOTP). Its goal: every action is
reachable through the UI, the assistant, the API, MCP and the CLI, and an automated check proves it.

## 1. Scope

| Piece | What it does |
|---|---|
| `mcp` plugin | The action registry served as MCP tools over Streamable HTTP, at `POST /mcp` and `/v1/mcp/`. |
| `ever-one call` | The operator CLI over `/v1/actions`, using `ONE_URL` and `ONE_API_KEY`. |
| e2e `every_action_is_reachable_on_every_surface` | The automated check. |
| `admin` app | Staff-only operations: accounts, workspaces, plans and credit, abuse holds, audit search. Staff scopes and a TOTP step-up, in its own plugin and pages. |

## 2. Decisions

1. **MCP transport.**
   - Streamable HTTP. Responses are JSON only; there is no SSE stream, and `GET` answers 405. The server is stateless: it issues no `Mcp-Session-Id`.
   - Protocol versions offered: 2025-06-18, 2025-03-26 and 2024-11-05. JSON-RPC batches are accepted, up to 50 messages.
2. **MCP auth.**
   - An API key (`Authorization: Bearer`) or a browser session.
   - A key acts in its own workspace, within its scopes. A session acts in its active workspace.
   - Remote MCP clients can also authorize with OAuth 2.1 (decision 9).
3. **Tool names.** Dots become `__` (`teams.invite` → `teams__invite`), because several clients accept only `[A-Za-z0-9_-]`. The original action name is kept as the tool's `title`.
4. **Annotations.**
   - `destructiveHint` is set from `Action::destructive`, so the client asks its person before such a call. MCP leaves that confirmation to the client, unlike the embedded assistant, which asks in the UI.
   - `readOnlyHint` is set when an action's permission verb is `read`.
5. **Refusals are results.**
   - A permission or validation failure comes back as a tool result with `isError: true` and the platform's message, so the model can read why.
   - An unknown tool is a JSON-RPC error, `-32602`.
   - Every call is audited as `mcp.tool_called`.
6. **One registry, every surface.** The UI, the assistant, `/v1/actions`, API keys, MCP and `ever-one call` all read the same `ActionRegistry` and go through the same `invoke`, which checks the permission in the workspace. The check asserts four things for an owner:
   - every action is well-formed: plugin-prefixed, a namespaced permission, a description, an object input schema;
   - `/v1/actions` lists all of them;
   - an API key (the CLI's transport) lists all of them;
   - MCP lists all of them.

7. **Admin step-up.**
   - Staff elevate their normal browser session for 30 minutes with a TOTP code; there is no separate admin session. A code works once.
   - Five wrong codes lock step-up for 15 minutes.
   - Enrolling or confirming TOTP needs a sign-in within the last 10 minutes.
   - `ONE_ADMIN_EMAILS` seeds the first staff only. Once anyone is staff, staff are managed in the app.

8. **Credit grants and abuse holds live in `billing`, behind staff scopes.**
   - The admin app has no billing tables of its own. `billing` serves staff routes at `/v1/billing/admin/{workspace}/…`, guarded by the `staff` contract. A non-staff caller gets 404, and staff who have not stepped up get 403.
   - **Credit grant** (`admin:billing`): a positive amount in cents, at most $10,000 per grant, with a reason. It is posted to the ledger as `credit.granted`, debiting `platform:grants` (an expense) and crediting the team's wallet. It is idempotent on a caller-supplied key and audited as `admin.credit_granted`. It is never a payment-provider refund.
   - **Abuse hold** (`admin:abuse`): a hold on a team, with a reason. While a team is held, every gate refuses (consoles, tasks, deploys, model calls, BYO metering and managed servers) with "this team is on hold: contact support". Reading, exporting and deleting still work: a hold stops new work and never locks a team out of its data. Releasing a hold restores the team. Both are audited as `admin.hold_set` and `admin.hold_released`.
   - Both appear in the admin app's workspace detail.

9. **OAuth 2.1 for remote MCP clients** (MCP authorization spec 2025-06-18).
   - **Discovery.** `GET /.well-known/oauth-protected-resource` (RFC 9728) names `<public>/mcp` as the resource and this installation as its authorization server. `GET /.well-known/oauth-authorization-server` (RFC 8414) lists the endpoints, `S256` only, the `authorization_code` and `refresh_token` grants, and public clients only. An unauthenticated call to `/mcp` answers 401 with `WWW-Authenticate: Bearer resource_metadata="…"`.
   - **Registration.** `POST /oauth/register` (RFC 7591, dynamic) accepts public clients only, with no secret. Redirect URIs are `https`, `http` on loopback, or a private-use scheme containing a dot (RFC 8252). Registration is rate-limited per address.
   - **Consent.** `GET /oauth/authorize` checks the client, the exact redirect URI and the S256 challenge before anything else; errors before that point are never redirected. A signed-in person sees a consent page in the app (`/oauth/consent`) that names the client and the team. Approving issues a single-use code that expires in 60 seconds, bound to the challenge, the client, the redirect URI and the resource (RFC 8707).
   - **Tokens.** `POST /oauth/mcp/token` (the CLI's device grant already owns `/oauth/token`; the metadata names the endpoint) exchanges the code (with PKCE) for an access token that is an ordinary short-lived API key:
     - it lasts one hour;
     - it is named "MCP: <client>";
     - it is limited to the team and to the scopes the person approved, so revocation, scopes, the workspace and audit all reuse the API-key machinery.
     - The refresh token rotates on every use, and reuse of an old one revokes the whole grant.
   - **Revocation.** The person sees each connected client in Settings → API keys and can revoke it.

## 3. Acceptance

- The all-surfaces e2e check passes.
- An MCP client can run `initialize`, `tools/list` and `tools/call`, and sees the same refusals as the API. The assistant e2e covers it.
- Admin app: staff sign in with TOTP and can run staff actions that ordinary roles never see. Every staff action is audited with the staff member's identity.
