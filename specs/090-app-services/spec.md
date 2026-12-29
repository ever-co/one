# H69 app services and approvals

[Gateway policy](../088-app-gateway/spec.md) and [App releases](../089-app-document-release/spec.md)
share One's approval records with [protected environments](../044-access-control/spec.md).
The first delivery covers decisions required before an App receives more rights.

## The review record

The existing approvals plugin owns requests, versions and decisions. Each new kind
has a registered owner, a payload validator, a summary, an effect and a permission
scoped to the affected environment. A missing kind cannot answer a question.
The version names both the payload digest and the separate release or plan digest.
Platform evidence and the asker's claims remain distinct. Every version is retained.

A person reviews the newest version in a browser session. The asker, a service
account, a CLI key or an agent cannot decide. A release program can request the
review and wait for it. A person acting on their own request cannot do both.
The original environment rules and their existing API clients keep their behavior.
An environment override cannot grant App rights.

An unchanged pending question has the same ID. A new release replaces an older
pending decision on the same subject. A request can be answered once per version
per person. When the kind permits changes, a reviewer may ask for a new version
with a comment. A revised version has a new hash. A stale answer cannot act on it.

The granting transaction checks the workspace, environment, request, kind, subject,
version, decision, expiry, question hash and release digest. It consumes one approval
before applying the effect. Failure to confirm the transaction grants nothing. A mismatched
approval can never authorize a different release.

## App releases

An added or wider right in a signed App document asks for `app.rights` under
`app-gateway:manage` on the App. The release includes the reviewed difference and
the deployment context. The gateway retains the previously agreed access until
approved. A new sign-in method requiring a decision holds the new version off the
active route. A CLI may show where to review a pending request and check status.

## Verification

- Migrate existing pending, approved and canceled requests without changing outcomes.
- Refuse a key, a different workspace, the original asker and a missing provider.
- Recheck the version on concurrent answers. Verify a duplicate request, a replacement,
  a rejected request, expiry, a mismatched release and two consumers racing.
- Retain the old environment action API and prove it cannot consume a new kind.
- Verify that a different sign-in method waits for approval before publication.

The shared contract and database migration are the first pieces. Delivery of the
inbox, gateway copies of requests, service credentials, model and tool delegation,
events, mail, budgets and usage is tracked separately.
