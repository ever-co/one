# Shared review delivery

The `approvals` plugin owns the existing tables and the new versions table.
`ApprovalKinds` binds a plugin to the kinds it may register. The approval service
is available through `ApprovalRecords`. Begin a transaction, ask the provider
for a ticket, and commit before sending the reviewer to the inbox.

## HTTP

- `GET /v1/approvals/inbox` lists pending typed questions a caller can read.
  Supply the response's `next` as `before` for the next page.
- `GET /v1/approvals/inbox/{id}` returns the complete question, facts, claims,
  version, hashes, expiry and state for a scoped reader.
- `POST /v1/approvals/inbox/{id}` accepts a browser session with the normal CSRF
  protection. Return `version`, `payload_hash`, `bound_to` and `decision` from the
  reviewed version. Decisions are `approve`, `reject` or, for kinds that allow
  revision, `changes` plus a `comment`. The app permission is checked separately
  from the right to read the question.
- Existing environment requests keep their original endpoints. Their approval,
  cancellation and override operations cannot affect a typed question.

A program resuming after approval supplies the same question and ticket. Only
`Consumption::Granted` permits the caller to apply the effect inside the transaction.
Commit a denial without the effect so a changed digest stays void. A revision
needs the last ticket, same subject, same requester, same release and new content.
The original decision stays attached to its own version.

A different plugin uses `open` and `claim` so the approval service owns its database
transaction. The service commits consumption before authority crosses the plugin
boundary. Fail closed if the commit cannot be confirmed. If publication fails
after the claim, a fresh decision is required.

## Verification

Run the contract and plugin tests. The ignored database test
`one_browser_decision_for_one_release` requires `ONE_APPROVAL_TEST_SOCKET` pointing
to a private Unix socket with an empty disposable PostgreSQL database named
`postgres` owned by `USER`. Run the migration fixture
`crates/plugins/approvals/tests/approval_upgrade.sql` with `psql -v ON_ERROR_STOP=1`
in a second, empty database. It applies the migration twice and checks old writers.

The web inbox and mirrored gateway requests remain separate deliverables.
