# Spec H60: Connected accounts and importers — connect an account you already have, see what it holds, and bring it under Ever One

**Parents:** [H59](../080-discovery-adoption/spec.md) (the source seam, items, adoption), [H27](../048-cloud-providers/spec.md) (the `cloud` contract v2, decision 26), [H62](../083-git-deploy-flow/spec.md) (the create flow importers call), [H08](../029-sources/spec.md), [H09](../030-config-secrets/spec.md), [H06](../027-edge-domains-tls/spec.md), [H37](../058-import-export/spec.md), [H48](../069-developer-experience/spec.md), [H50](../071-cloud-resources-customer-clusters/spec.md).

---

## 1. What this adds

H59 reads a machine. H60 reads **an account**: at a cloud provider (servers, volumes, addresses, firewalls, load
balancers, managed databases, buckets, DNS zones) and at another platform (its projects, their repositories, build
settings, variable names, domains). Both arrive as items of the same inventory, on the same Found page, and both
can be brought under One: a server by connecting it, a platform project by importing it as a One app.

| Piece | Where |
|---|---|
| The `account` contract: connect methods, verify, capabilities, list, describe | new `crates/contracts/account` (T1), with `account-fake` |
| The `accounts` plugin: connections, credentials through H09's backends, verification, the discovery source `account.<provider>`, item kinds | new plugin `accounts` (`p_accounts`, ids `acc_`) |
| One plugin per provider: cloud providers reuse H27's `cloud-*` plugins through an additive `inventory` capability; platforms get `account-<name>` plugins | T4 |
| The `importer` contract: an account item or a project file → the input of H62's flow, with findings | new `crates/contracts/importer` (T1); importers are plugins |
| Adopt a listed server: the connect command or H04's SSH bootstrap, then H59 scans it | `accounts` + H27 decision 26 |
| Console: "Connect an account", the same Found page, "Import" with the plan | `packages/plugins/accounts` |

## 2. User scenarios

1. **A cloud account (P1).** A person connects an account with an API token (verified before it is
   saved). Within a minute the Found page lists its servers with region, size, addresses and tags, its volumes,
   firewalls, load balancers, managed databases, buckets and zones. Nothing at the provider was created or changed;
   the token was only used for list and get calls (recorded requests in the test).
2. **Adopt a server from the list (P1).** "Adopt" on a server offers the connect command to paste, or the SSH
   bootstrap when the person gives a key; once the agent links, H59 scans the server and the item is joined to its
   node. Destroying it later never deletes it at the provider unless the person types its name (H27 A-H27-8).
3. **A platform project (P1).** A person connects an account at another platform. Its projects appear
   as items with repository, framework, build and output settings, variable **names**, domains and the last
   deployment's state. "Import" on one shows a plan (what One would create through H62's flow, which variables
   need values, which domains need DNS changes, what has no equivalent) and applies it; the project then deploys
   from the same repository on One. The original is untouched.
4. **A project file instead of an account (P2).** A repository's platform file (or an uploaded export) is read by
   the same importer and gives the same plan.
5. **A zone (P2).** A DNS zone's records are listed read-only; importing it registers the zone with H06's DNS
   provider for that account so One can verify and later write records, after showing the plan.
6. **An account goes away (P1).** Disconnecting removes the credential and stops scans; adopted and imported
   things stay as they are (constitution III: no lock-in on any lapse path).

## 3. Decisions

1. **A new contract `account`**: `connect_methods()` (`token`, `key_pair`, `service_account`, `oauth`), `verify`
   (a cheap authenticated call; the answer names the account and the scopes found), `capabilities()` (which item
   kinds it can list), `list(kind, page)`, `describe(item)`. Providers are plugins; `account-fake` serves fixtures
   and records every call.
2. **Read-only by contract.** An account provider's `list` and `describe` use read calls only; a recorded-request
   test per provider proves it. Credentials with write scopes are accepted but a read-only credential is always
   enough, and the connect dialog says which scopes are needed for what.
3. **Credentials live in H09's backends**, referenced by name; they are never returned by any surface, never sent
   to a node, and never appear in an inventory. OAuth connections use the existing `oauth` crate.
4. **Item kinds** (registered into H59's `ItemKinds`): `cloud.server`, `cloud.sandbox`, `cloud.snapshot`, `cloud.volume`, `cloud.address`,
   `cloud.firewall`, `cloud.balancer`, `cloud.database`, `cloud.bucket`, `cloud.cluster` (a managed Kubernetes
   cluster: adopting it offers H07's attach), `dns.zone`, `app.project`. Facts are configuration only; a bucket's
   contents and a database's contents are never listed.
   Connected snapshots carry metadata only. Operators opt in per connector. They retain the
   provider's storage, billing and expiry rules. A snapshot is never a server, an app import or
   a rental ID. A sandbox advertising snapshot capability is separate from a listed snapshot.
5. **Each account is a discovery source** `account.<provider>` (H59 decision 14): its scan is the union of its
   lists; comparison, events and the Found page are H59's. Scan period default 1 hour (rate limits), on demand.
6. **Cloud providers reuse H27's plugins**: the `cloud` contract gains the optional capability `inventory`
   (list servers and the other kinds without One's labels); a provider plugin that has it is also an account
   provider. One credential serves both "create machines" (H27) and "see what is there" (H60).
7. **Adopting a server** = H27 decision 26 started from a `cloud.server` item: kind `cloud`, `provisioning =
   adopted`; the plan shows the connect command and, if a key was given, the bootstrap; when the node links, the
   item and the node are joined (by the provider's instance id from the node's facts, an addition to H04).
8. **A new contract `importer`**: `reads()` (account item kinds and file names it understands), `plan(source) ->
   ImportPlan { flow_input, findings, unmapped }`. The plan's `flow_input` is H62's create input, so an import is a
   Git deploy with pre-filled answers. Findings: variables that need values (names only: values are never fetched
   from the other platform unless the person ticks "copy values", and then they go straight to H09), domains to
   move with the DNS records to change, features with no equivalent. Importers for project files share H37's
   `crates/formats` readers and H48's mapping profiles.
9. **What an import never does:** delete or pause anything at the source, move a domain by itself, copy data
   without a confirmed data job (H37 decision 25).
10. **Surfaces:** actions `accounts.connect|verify|list|get|disconnect|scan`, `imports.plan_from_item`,
    `imports.apply` (H37's `imports` plugin owns apply; H60 adds the source kinds `account_item` and
    `project_file`); REST under `/v1/accounts/…`; CLI `ever-one accounts connect <provider>`, `ever-one import
    project <item>`; MCP tools; console. Permissions `accounts:read|connect`, `imports:write`.
11. **First providers** (each is a plugin): the cloud providers H27 has plugins for (inventory capability), two more
    through H27's contract, then the platform accounts: one frontend cloud and one app platform, then DNS-only accounts.
    A provider is done when its recorded-request test, its fixture and its docs section exist.

## 4. Acceptance criteria

- **A-H60-1** `account-fake` and one real provider (against recorded answers) pass one conformance suite: verify,
  paging, rate-limit back-off, a revoked credential, read calls only.
- **A-H60-2** No credential value in any table outside the secrets backend, in any event, log line or API answer
  (sentinel, with a control that the reference name is there).
- **A-H60-3** An account's items appear on H59's Found page with comparison across scans (a server created at the
  provider is `found`, a deleted one `gone`).
- **A-H60-4** Adopt a server: the connect path and the bootstrap path both end with the node linked and joined to
  the item; destroy makes zero provider delete calls.
- **A-H60-5** Import a platform project fixture: the plan equals the expected flow input; variable values are not
  fetched; apply creates exactly the plan; the source account received no write call.
- **A-H60-6** Disconnect removes the credential and leaves adopted and imported things working.
- **A-H60-7** With the plugins off the build is green and ships none of them.
- **A-H60-8** When recurring project identity cannot be verified, a plugin may implement
  `InventoryPreview`. A separate registry advertises enabled previews in `accounts.providers`.
  Require `accounts:connect`, share the workspace connection limit, redact credentials and
  return only permitted server facts. Reject incomplete reads. Verify that a preview creates
  no connection, discovery source, credential, saved inventory or adoption authority.

## 5. Not in this spec

Creating machines and their lifecycle (H27); cloud resources as products and customer-cloud clusters (H50);
reading a host (H59); data copy and cut-over (H37); the deploy itself (H62).

## 6. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H60-1 | The first platform accounts | One frontend cloud and one app platform; the contract does not care which. |
| Q-H60-2 | Copying variable values from the other platform when its API returns them | Off; a tick box per import, values go straight to H09 and are never shown. |
| Q-H60-3 | Connected accounts and plan limits | They do not count: accounts are free; nodes under management are what H24 meters. |
| Q-H60-4 | Monthly cost per listed item where the provider's price list is public | Shown as an estimate from H27's catalogue; never from the account's invoices. |

## 7. Constitution check

I (contracts `account` and `importer`, each with a fake; one plugin per provider) ✓ · II ✓ · III (credentials by
name in a backend; names, not values; nothing blocks leaving) ✓ · IV ✓ · V ✓ · VI ✓ · VII (recorded requests; no
real provider in tests) ✓ · VIII ✓ · IX ✓.
