# Manage access at a private app gateway

Use these endpoints from a page on the gateway's HTTPS home host. They work with the policy that the gateway has accepted, including local restrictions and changes awaiting confirmation. A directory can be empty until the publisher supplies people, groups and grants. An enrolled administrator can manage the gateway even when the directory has no entry for that local account.

## Start a session-bound request

Sign in as an administrator and complete the fresh sign-in check. Use the same browser session throughout. The prefix for every path below is `/.ever/admin/v1`.

1. Send `GET /access` on the home host. The body contains `version` of the signed policy, `revision` of the local state and counts for `people`, `groups` and `apps`.
2. Read the `X-Ever-Form-Token` response header into memory. Keep the token and session cookie out of logs, URLs and persistent browser storage.
3. For each POST, send JSON with the current `revision` and echo the token in the `X-Ever-Form-Token` header. The browser sends the home origin and session cookie. An app host, bearer token or stale administrator session cannot perform these actions.
4. After a successful change, read `GET /access` again. A 409 means the state changed or no longer allows that transition. Review the current state before deciding again.

## Inspect a directory

| Request | JSON fields in addition to revision | Result |
| --- | --- | --- |
| `POST /access/list` | `collection` set to `people`, `groups` or `apps` | People and group IDs, group names and whether a sign-in claim is configured, or app environments with defaults, state, roles and grant counts |
| `POST /apps/grants` | `app`, `environment` | Assignments including subject, role, optional verified mail domain and expiry |
| `POST /access/check` | `person`, `app`, `environment` | Directory-based roles and whether the active account can open that app under the current policy |

Both list endpoints accept a zero-based `offset` and a `limit` from 1 to 100. The default is 50. Use the response's `next` as the following offset until it is null. Keep the revision fixed while paging. The built-in groups `members` and `admins` appear on people alongside IDs of named groups.

An assignment can still be visible after its expiry. The access check uses current time, group membership, the app default and the roles granted by the policy. Its `opens` field concerns an ordinary signed-in request. It also checks the gateway policy's age, the host and the readiness of the app. It does not evaluate a particular public path, run a health probe or create a session. A real sign-in can provide additional verified email, source and group claims. The API accepts none of those claims from a caller.

A same-origin browser can inspect one app without exposing the cookie to scripts.

```js
async function directoryAccess(person, app, environment) {
  const base = "/.ever/admin/v1/access"
  const snapshot = await fetch(base, { mode: "same-origin", cache: "no-store" })
  if (!snapshot.ok) throw new Error("Open a fresh gateway administrator session")
  const form = snapshot.headers.get("X-Ever-Form-Token")
  if (!form) throw new Error("Missing session proof")
  const { revision } = await snapshot.json()
  const check = await fetch(base + "/check", {
    method: "POST",
    mode: "same-origin",
    headers: { "Content-Type": "application/json", "X-Ever-Form-Token": form },
    body: JSON.stringify({ revision, person, app, environment })
  })
  if (!check.ok) throw new Error(`Access check failed (${check.status})`)
  return check.json()
}
```

## Restrict a person

Send `person` and `revision` to these POST endpoints. The gateway rejects attempts to act on your own account, the locally enrolled owner or accounts identified as administrators by the signed policy. A hold or session reset targets a known directory person.

| Path | Effect |
| --- | --- |
| `/people/pause` | Block sign-in here, revoke home and app sessions, and keep the signed assignments. The local hold survives a restart and later policy deliveries. |
| `/people/resume` | Lift a local hold only if the latest signed policy has the person active. Previous sessions remain invalid. A person disabled by the publisher must be reactivated there first. |
| `/people/end_sessions` | Revoke existing home and app sessions. The person can sign in again under current policy. |

The existing `POST /people/remove` takes only `person`. It keeps that person out until a policy acknowledges the removal and an administrator accepts their return. A resume cannot cancel removal.

A successful change commits the numbered local decision, session updates and audit record together. If the audit write fails, the change does not take effect. `GET /policy` shows local changes, including who made them and when. These local controls cannot assign groups, create grants or edit workspace roles. The [OpenAPI document](openapi.json) describes the exact request and response schemas and is also available from `ever-app-gateway openapi`.

## Follow a change to the control plane

The gateway applies each local restriction immediately, including while One is unavailable. It sends a separate signed history after a local write and retries on the reporting interval. The activity report identifies changes by number, random ID and action name. It cannot change a policy.

One applies received restrictions when an authorized publisher next signs a policy. A removal keeps the person out even if a later policy would admit everyone from their sign-in source. A pause results in a suspended person. Closing an app affects only its named environment. Another deployment or a change of control key does not lift these restrictions.

A delivery receipt means One stored a batch. Only the exact number and random ID in the signed policy's `localSeen` acknowledge its effects. If `GET /policy` shows `changesUnknown`, the policy refers to a different history. Keep the existing store and reconcile enrollment before attempting a replacement.

Session termination takes effect locally. A local resume cannot authorize the publisher to restore access. Both actions stop the signed acknowledgment at the preceding change, while later restrictions still apply. Once the publisher has incorporated a suspension, the local resume operation alone cannot undo it. This release has no control-plane restoration workflow.
