# Spec H53: Marketplace — partner add-ons on one invoice, paid template authors, domains, mail, support and uptime commitments, and a compliance mode

**Parents:** [H22](../043-service-catalog/spec.md), [H24](../045-billing-quotas/spec.md),
[H01](../022-resource-model/spec.md) (kind registry, outputs), [H02](../023-durable-programs/spec.md),
[H06](../027-edge-domains-tls/spec.md), [H09](../030-config-secrets/spec.md), [H16](../037-observability/spec.md),
[H23](../044-access-control/spec.md), [H44](../065-bindings-app-primitives/spec.md),
[H56](../077-regions-global-placement/spec.md); the H53 row of the [README](../hosting/README.md).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Partner add-ons**: listings, the partner API v1, the `addon` resource kind, sign-on into the partner's console, plans per environment | new plugin `marketplace` (`p_marketplace`); contract `crates/contracts/addons` with providers `addon-http`, `addon-fake` |
| **Unified billing and payouts**: partner charges on One's invoice, statements per partner, payouts | meters handed to H24; `payments` contract grown with `payout` (default `Unsupported`) |
| **Paid template authors and an open-source maintainer programme** | `marketplace` (publishers, attribution, earnings); one optional field on H22 templates |
| **Domain registration** wired into DNS and domains | new plugin `registrar` (`p_registrar`); contract `crates/contracts/registrar` with `registrar-epp`, `registrar-fake` |
| **Transactional email for apps as a product** (H44's `appmail` is the mechanism) | plans, allowances, sending-reputation guard in `marketplace`; quota and meter through H24 |
| **Support and uptime-commitment tiers** with credits computed from uptime data | new plugin `commitments` (`p_commitments`) |
| **Compliance mode**: a workspace flag, a control set that is enforced and checked, an evidence export | new plugin `compliance` (`p_compliance`) |

## 2. User scenarios

1. **An add-on in two clicks (P1).** A developer adds the search add-on of a partner to project `shop`, plan
   `starter`, region `eu`. Thirty seconds later `web` has `SEARCH_URL` and `SEARCH_KEY`, "Open dashboard" signs her
   into the partner's console without a password, and the month's invoice has one more line. *Test:* `addon-fake`:
   provision, variables on the next release, sign-on token verified, a span and a usage line in H24's tables.
2. **Cheaper copies for previews (P1).** The project's manifest names plan `starter` and `preview: dev`. Each pull
   request preview gets its own add-on on plan `dev`, removed with the preview. *Test:* H12 fake flow; two previews
   → two resources on `dev`; close → deprovision calls.
3. **A partner's bad day (P1).** The partner API answers 500 for an hour: the add-on shows `degraded`, apps keep
   their variables, deprovision requests queue and complete later, nothing is billed twice. *Test:* fault profile
   on `addon-fake`; idempotency keys counted.
4. **A template author is paid (P2).** A publisher's template runs in 40 workspaces on Ever-managed capacity. At
   period close the earnings page shows the share of the paid invoices, the author's own workspaces excluded, and a
   payout leaves once the minimum is reached. *Test:* seeded usage; `payments-fake` records one payout; a refunded
   invoice claws its part back.
5. **Buy a domain and it works (P2).** `acme.dev` is searched, registered for a year at cost, its zone created,
   name servers set, and it is attached to `web` with a certificate, in one flow. *Test:* `registrar-fake`,
   `dns-fake`, the local ACME server; a failure after payment refunds the line.
6. **The uptime commitment pays by itself (P2).** A workspace on tier `priority` (99.95 %) loses the edge of one
   production resource for 50 minutes. At period close a credit of 10 % of that resource's charges is in the ledger
   without a ticket. *Test:* seeded uptime samples and cause events; a customer-caused outage of the same length
   gives no credit (control).
7. **Compliance mode (P2).** An owner turns on profile `regulated`. A deploy to an unlabelled pool is refused by
   name, SSO and a second factor become mandatory, audit retention moves to 400 days, and "Export evidence" returns
   a signed bundle with every control's state. *Test:* each control has a failing fixture and a passing one.
8. **A self-hosted platform team lists its own add-on (P2).** With no Ever account, an operator adds a listing
   source in its own Git repository; its internal queue service appears beside the catalog and provisions through
   the same API. *Test:* a signed local source; no outbound call to any host of ours (packet log).

## 3. Decisions

### 3.1 Ownership

| # | Decision |
|---|---|
| 1 | **Plugins.** `marketplace` (`p_marketplace`; ids `ptn_` partner, `lst_` listing, `pin_` installation, `aur_` usage record, `pst_` partner statement, `pyo_` payout, `pub_` publisher, `ern_` earning; registers resource kind `addon`), `registrar` (`p_registrar`; `dmr_` registration, `dmc_` contact), `commitments` (`p_commitments`; `cmt_` commitment, `srq_` support request, `ucr_` uptime credit), `compliance` (`p_compliance`; `cpf_` profile state, `cev_` evidence bundle), and providers `addon-http`, `addon-fake`, `registrar-epp`, `registrar-fake`. None depends on another plugin; they meet H24, H22, H06, H16, H23 and H44 through contracts and events. |
| 2 | **Mechanism everywhere, commerce where a seller exists.** Every mechanism runs on a self-hosted installation with its own sources and no Ever account. What needs Ever as the seller or signer is marked **Ever cloud only** in §3.9. With `billing.mode = off` (H35) nothing is charged and every charge line becomes a report line. |

### 3.2 Partner add-ons

| # | Decision |
|---|---|
| 3 | **A listing** is a signed JSON document `addon.json` (schema `ever-addon.v1`): `id`, `name`, `summary`, `category` (H22's list), `logo`, `partner`, `endpoints { base_url, health_url }`, `plans[] { id, name, micro_usd_per_hour, dimensions[] { id, unit, micro_usd_per_unit, included }, limits {…}, environments[]? }`, `preview_plan?`, `regions[] { id, region_labels, jurisdiction }`, `options[]` (H22's input shape), `variables[] { name, secret, description }`, `provides[]` (`database`, `bucket`, `variables`: H50 decision 17's meaning), `sso { url, roles[] }?`, `capabilities { plan_change, rotate, multi_attach, async }`, `self_hosted: allowed \| by_agreement \| no`, `billing: invoice \| direct`, `terms_url`, `privacy_url`, `security_contact`, `support { url, email }`. |
| 4 | **Sources of listings** mirror H22 decision 11: the built-in bundle (empty by default), remote sources in `marketplace.sources` (default: the official index, which a self-hosted installation receives filtered to `self_hosted: allowed`), and an installation's own sources (a Git repository or a file, signed with a key the operator pins). Bundles are Ed25519-signed; an unsigned one is refused and the previous one stays. |
| 5 | **Resource kind `addon`** (H01 registry): project and environment scoped; spec `{ listing, plan, region, options }` is a release (a plan change rolls back by a plan change); outputs are the listing's `variables`; phases `provisioning → ready ⇄ degraded → suspended → deprovisioning → gone`; export, clone (a new provision), labels and H23 bindings apply. One add-on may be attached to several resources of its environment when `multi_attach` is true. |
| 6 | **Contract `addons`** (T1): `trait AddonProvider { provision(cx, req) → Provisioned \| Pending; get(cx, id) → AddonState; update(cx, id, plan, options); rotate(cx, id) → Variables; deprovision(cx, id); sso(cx, id, user, role) → SsoGrant; plans(cx) → Vec<Plan> }`. `addon-http` speaks the partner API v1 to `endpoints.base_url`; `addon-fake` is scripted (latency, 5xx, async completion, plan refusal) and records calls. A first-party service may implement the trait in process. |
| 7 | **Partner API v1, One → partner** (HTTPS, JSON): `PUT /ever/v1/installations/{pin}`, `DELETE` the same; `POST /ever/v1/resources` `{ id, installation, plan, region, environment_kind, options }` → `201 { state: ready, variables }` or `202` (then One polls `GET /ever/v1/resources/{id}` with backoff, or the partner calls back); `PATCH /ever/v1/resources/{id}`; `POST …/{id}/rotate`; `DELETE …/{id}`; `GET /ever/v1/plans`. Every request carries Standard Webhooks headers (HMAC-SHA256 with the listing's secret, timestamp, 5-minute window) and an `Idempotency-Key` that is the H02 step key, so a retry never provisions twice. |
| 8 | **Partner API v1, partner → One** (`/v1/marketplace/partner/…`, a bearer token per listing limited to its own resources): `POST resources/{id}/state`, `PUT resources/{id}/variables` (rotated secrets), `POST usage` (decision 14), `POST status` (an incident or maintenance notice shown on its add-ons). One sends the partner only what the manifest asks for: the installation id, the resource id, the plan, the region and the environment kind. No user email leaves One unless the user opens the partner's console. |
| 9 | **Sign-on into the partner's console.** "Open dashboard" asks the user once per listing to share name and email, then One posts (an auto-submitted form, never a query string) a 60-second ES256 token to `sso.url`: `iss` the installation, `aud` the listing, pairwise `sub`, `installation`, `resource`, `role` (mapped from the user's H23 level on the add-on to one of `sso.roles`), `email` and `name` when shared. Keys are served at `/v1/marketplace/jwks`. No password or partner account is created by the user. |
| 10 | **How variables reach apps (H09).** The add-on's outputs are H09 outputs of the resource: secret ones are stored through the workspace's secrets backend, plain ones as values. Attaching creates references (`${{ search.SEARCH_URL }}`) in the consuming resource, so a rotation pushed by the partner redeploys on change (H09). When the listing declares `provides[]`, the add-on is also a valid target of the matching H44 binding kind. Nothing is copied into release configuration. |
| 11 | **Plans per environment.** A manifest or template declares `addons[] { name, listing, plan, region?, options?, environments { <kind or name>: { plan } } }`. Previews (H12) get **their own** add-on per preview on `environments.preview.plan`, else the listing's `preview_plan`, else the declared plan; it is deprovisioned with the preview. A plan whose `environments[]` excludes production cannot be attached there. H49's data sync never copies partner data: a child environment gets a fresh add-on. |
| 12 | **Lifecycle programs** (H02): `marketplace.provision`, `.update`, `.rotate`, `.deprovision` (retried for 7 days, then `NeedsHuman`; the resource stays `deprovisioning` and stops billing at the first request), and a 5-minute reconcile that reads `GET` state for `degraded` add-ons. A partner outage never removes variables from running apps. Soft delete (H49) parks an add-on for the restore window only when the listing says `capabilities.suspend`; otherwise deletion asks for typed confirmation because partner data is destroyed. |
| 13 | **Billing through H24.** Plan time is meter **`AddonHours`** (time; class `<listing>/<plan>`; the rate is the listing's `micro_usd_per_hour`, recorded as H24 spans from `ready` to the deprovision request). Partner usage is meter **`AddonUsage`** (reported by the partner, **at the partner's price with no markup**: constitution III, the same rule as `InferenceTokens`). Both carry project, environment and resource attribution, count toward the spend cap and budgets, and appear on the usage page under "Add-ons". A reached cap refuses new add-ons and plan upgrades and never deprovisions (H24 decision 17). |
| 14 | **The usage feed.** `POST usage { lines[] { resource, period_start, period_end, dimension, quantity, amount_micro_usd } }`, at least daily, idempotent on `(resource, dimension, period_start)`; a line later than 3 days after period close moves to the next period; a line above the dimension's listed price × quantity is refused. Lines are `p_marketplace.usage_records` first and reach H24 as `UsageEvent`s. |
| 15 | **Statements and payouts.** At period close `marketplace.settle` writes a signed partner statement: collected add-on revenue on **paid** invoices, minus refunds and chargebacks, minus the listing's `commission_bps`. The commission changes only what the partner receives, never what the customer pays; its default is 0 (Q-H53-1). Payout runs 30 days after period close through the `payments` contract's new verb `payout(account, amount, statement)` (default `Unsupported`; implemented by `payments-fake` and by `payments-stripe` with connected accounts), above a minimum of 50 USD. Partner onboarding (legal identity, bank, tax forms) is the payments provider's hosted flow; One stores the connected-account id only. |
| 16 | **Taxes: out of scope, stated.** The operator of the installation is the seller on the customer's invoice; tax on add-on lines is computed like any other line by the payments provider. Withholding, cross-border tax rules, tax forms for partners and authors and invoicing between partner and operator are handled by the provider's onboarding and the operator's accountant; One stores no tax identifier. |
| 17 | **Review and security requirements.** States `draft → in_review → listed → suspended → retired` (staff scope `admin:marketplace`). A listing is listed only when: the conformance kit `addon-conformance` passes against the partner's sandbox (provision, variables, plan change, rotation, sign-on, deprovision, signature and replay refusal, idempotency); TLS 1.2+ only; deprovision deletes customer data within the stated days; a security contact and a 72-hour incident notice are agreed; terms and privacy addresses resolve; regions carry jurisdiction labels; secrets never appear in the partner's callbacks or logs sent to One. A failed nightly conformance run for 7 days suspends new provisioning (existing add-ons keep working). |
| 18 | **Self-hosted installations.** Listings with `self_hosted: allowed` work with no Ever account: the operator enters the partner's onboarding token in the listing's settings, One generates the signing secret, and billing is `direct` (the partner bills the operator; One shows reported usage as a report). An operator's own listings (scenario 8) use `invoice` when its billing is on. |

### 3.3 Templates with revenue share

| # | Decision |
|---|---|
| 19 | **Publishers.** A workspace becomes a publisher (`pub_`) by accepting the programme terms and finishing the payments provider's onboarding. H22 templates gain one optional field `publisher: <pub id>` (set by the catalogue's review, never by the template text alone). Publishing stays H22's pipeline: a pull request to the catalogue repository, lint, licence, digest pinning, scan, boot and upgrade tests. |
| 20 | **Attribution.** A `service` records `template.id`, `revision` and the publisher at deploy (H22 decision 8); ejecting (H22 decision 10) ends attribution. Earnings are computed from H24 usage lines whose `resource_id` is an attributed service or one of its child resources, **on Ever-managed capacity only** (customer capacity produces no charge, so no share). |
| 21 | **The share.** `author_share_bps` (default 1,000 = 10 %) of those lines' machine-time charges on **paid** invoices, for the first 12 months of each service, paid from the operator's revenue: the customer's price does not change. Excluded: the publisher's own workspaces, workspaces sharing its payment method, promotional credits, refunded lines. Earnings (`ern_`) accrue monthly; payout as decision 15 with a minimum of 25 USD, or as ledger credit on request. |
| 22 | **The maintainer badge and programme.** H22 already shows "verified" for a boot pass, so this badge is named **maintainer**: the upstream project proves control by a file `.ever/maintainer.json` naming the publisher id on the default branch of `upstream.repository` (read through H08, re-checked weekly). A maintainer publisher earns `maintainer_share_bps` (default 500 = 5 %) on **every** catalogue template built on its project, whoever wrote it, gets a project page, and reviews updates of those templates (its approval replaces one maintainer review of H22 decision 18). Author and maintainer shares add up when they differ. |
| 23 | **Update notifications.** A new revision raises H22's "update available" and H17 event `catalog.update_available` to the workspaces that run the template (subscription on by default for owners), with the author's notes. Questions go to the template's `links.support`; a forum is not built. |
| 24 | **Metrics for publishers:** deploys, running services, earnings per period, boot-test status and failing revisions; never a customer's name or workspace id. |

### 3.4 Domain registration

| # | Decision |
|---|---|
| 25 | **Contract `registrar`** (T1): `trait Registrar { check(names[]) → Vec<Availability { name, available, premium, price }>; register(req) → Registration; renew(name, years); transfer_in(name, auth_code); info(name); set_nameservers(name, hosts[]); set_ds(name, records[]); lock(name, on); auth_code(name); contacts.* }`. Providers: `registrar-epp` (the Extensible Provisioning Protocol over TLS, RFC 5730–5734, with the grace-period and DNSSEC extensions, against any registry or wholesale registrar that gives EPP access) and `registrar-fake`. |
| 26 | **Search.** `registrar.search { query }` checks the query under the installation's TLD list (`registrar.tlds`, 20 common TLDs by default) and shows price and term. Premium names and non-ASCII labels are refused in v1 (shown as "not offered"). |
| 27 | **Register** is program `registrar.register`: quota and spend-cap check (H24) → contact (registrant data is sealed, sent only to the registrar; privacy service on where the TLD offers it) → `register` (1–10 years, auto-renew on by default) → zone created at the installation's DNS provider (H06) and name servers set → `domains.add` with ownership already proven → optional attach to a resource and certificate. A failure after the charge refunds the line and releases the name where the registry allows. |
| 28 | **Renew, transfer, expiry.** Auto-renew runs 30 days before expiry; notices at 60, 30 and 7 days (H17) and when a renewal payment fails; states `active`, `expiring`, `grace`, `redemption`, `transferring`, `gone`. Transfer in asks for the authorisation code and reports the registry's waiting period; transfer out unlocks and reveals the code to an owner (audited) and is never blocked by an unpaid invoice (constitution III: no lock-in). DNSSEC: when the DNS provider signs the zone, `set_ds` publishes the records. |
| 29 | **Price.** A registration, renewal or transfer is a one-off line on meter **`DomainFees`**, priced **at cost** (the wholesale price and registry fees, no markup): it is not time, so constitution III's cost rule applies. Selling domains is **Ever cloud only** (it needs a registrar agreement); on a self-hosted installation the mechanism works with the operator's own registrar account and writes report lines. |

### 3.5 Transactional email as a product

| # | Decision |
|---|---|
| 30 | **H44's `appmail` is the mechanism** (sending domains, DKIM, inbound routes, capture). H53 adds the product on the hosted offer: an allowance per plan (Hobby 3,000, Pro 50,000 messages a month; Enterprise by agreement) through H24's `Quotas`, and meter **`AppMailMessages`** beyond it, priced at the transport's cost per 1,000 (not time: at cost). |
| 31 | **Reputation guard.** By H24 standing tier: `new` sends 100 a day and only to verified addresses of workspace members; `carded` 1,000 a day; `verified` the plan's limit. Hard bounces and complaints enter a suppression list per sending domain. A complaint rate above 0.3 % or a bounce rate above 5 % over the last 1,000 messages pauses sending for that domain (`appmail.paused`, H17) until an owner acknowledges the cause. Dedicated sending addresses are a later, Enterprise item. |
| 32 | **Self-hosted:** no product. `appmail.installation_transport` (H44) uses the operator's relay; the guard of decision 31 still runs with the operator's limits. A full mail server with mailboxes is a catalog app, not this spec. |

### 3.6 Support and uptime-commitment tiers

| # | Decision |
|---|---|
| 33 | **Tiers** are rows `p_commitments.tiers` an operator edits; the hosted offer ships four. `community` (default, free): docs and the public tracker, no target, no commitment. `standard`: requests in the console and by email; first response 4 h critical, 8 h high, 2 business days normal, in business hours; uptime 99.9 %. `priority`: adds a shared chat channel and an escalation contact; 1 h, 4 h, 1 business day; critical around the clock; 99.95 %. `dedicated`: adds a named engineer and a quarterly review; 15 min, 1 h, 8 h around the clock; 99.99 %. |
| 34 | **Sold by time, per workspace.** A tier is meter **`CommitmentHours`** (time; class = tier; a rate per hour of coverage on H24's rate card), so it obeys constitution III: no flat plan price and no percentage of spend. Proposed hosted rates: 0.14, 0.70 and 4.20 USD per hour (about 100, 500 and 3,000 USD a month); the operator sets them on the rate card. Coverage starts when bought; **uptime credits start 24 hours later**; a tier ends at the period end after cancellation. |
| 35 | **Support requests.** `commitments.requests.create { severity, subject, body, resources[], bundle? }` (an H48 support bundle may be attached) opens `srq_…`, starts the response timer for the tier and the hour, and hands the request to the operator's help desk by the `mail` contract and a signed webhook; the first staff reply (by API or the mail gateway's reply address) stops the timer. A missed target raises `support.target_missed` to staff and is listed on the workspace's page. One is the intake and the clock; it is not a help desk. |
| 36 | **What the uptime commitment covers.** Production environments of the workspace on **Ever-managed capacity**: the reachability of each covered route through the platform edge, and the control-plane API. Customer capacity is never covered. |
| 37 | **Measurement** uses H16's uptime data: `commitments` creates system uptime checks (60 s, two vantage points) on each covered route's health path (`/` when none). A minute is **down** when every vantage point fails **and** H16's events attribute the cause to the platform (edge, node, network, control plane, a platform incident). Not counted: a failing app with a healthy edge and node, a customer's deploy or configuration, a spend-cap pause, protection rules, maintenance announced 72 hours ahead (≤ 4 hours a month), and causes outside the operator's control listed in the terms. |
| 38 | **Credits are computed, not claimed.** At period close program `commitments.settle` computes availability per covered resource and writes `ucr_…`: below the tier's commitment → 10 % of that resource's charges of the month; below 99.0 % → 25 %; below 95.0 % → 50 % (the cap). The credit goes to H24's ledger for the next invoice, never as cash, with the minutes and cause events as evidence. A customer may dispute a month within 30 days (`commitments.credits.dispute`); staff adjust with a reason (audited). With billing off the same numbers are a report. |

### 3.7 Compliance mode

| # | Decision |
|---|---|
| 39 | **A workspace flag with a profile.** `compliance.enable { profile }` (owner; step-up sign-in). Built-in profiles: `standard` (controls C01–C10) and `regulated` (all controls). A profile is a list of controls; an operator may define more. Enabling runs a dry run first and lists what would be refused or changed; turning it off is audited and needs the same step-up. |
| 40 | **Placement.** The workspace placement policy (H03 decision 9a) gains `require_labels { ever.compliance: <profile> }`: workloads, databases, volumes, builders and backups land only on targets and destinations carrying the label, and H56's `Jurisdictions` runs in `strict` mode for the workspace. Who may set the label: staff on platform capacity (after the operator's own procedure), the workspace's admins on its own capacity (their statement, recorded with name and time). |
| 41 | **Controls** (each has an id, an enforcement, a continuous check and an evidence source): C01 team SSO enforced and a second factor for every member (H23); C02 sessions ≤ 12 hours, API tokens ≤ 90 days; C03 audit retention ≥ 400 days with export on (H23); C04 production environments protected with approvals (H23); C05 volumes, databases and object storage encrypted at rest (H13, H14, H34); C06 backups encrypted, proven by restore, in an allowed jurisdiction (H15, H56); C07 internal TLS required (H30); C08 signed images only and no known-exploited critical finding (H11, H30); C09 isolation level at least `sandboxed` on shared capacity (H30); C10 no database exposed publicly without TLS and an address list (H14); C11 log redaction rules on (H16) and log streams only to listed destinations; C12 non-production environments protected (H41); C13 outbound access default-deny with an allow-list (H45's proxy) for production; C14 staff access to the workspace only after the workspace approves a time-boxed request (H30 staff actions); C15 secrets only in an approved backend (H09); C16 add-ons only from listings whose region jurisdiction matches (decision 3). |
| 42 | **Enforce, then watch.** Enabling sets what One can set (C01–C04, C07, C11, C12, C14) through each owning plugin's slot `ComplianceControls { describe, enforce, check }`; the rest become **refusals at the action** (a deploy, a backup destination, an exposure that would break a control is refused naming the control). Program `compliance.check` re-evaluates hourly and on the relevant events; a drift opens a finding (H17 `compliance.finding`) with the fix. |
| 43 | **The checklist and the evidence export.** The Compliance page lists every control: state `met \| failing \| not applicable`, since when, the evidence. `compliance.evidence.export { from, to }` writes a signed archive (`cev_…`): the control states over the period, the settings snapshot hashes, the audit extract of every control-relevant action, backup proofs, the placement labels with who set them, and a Markdown report. It never contains a secret value or customer data. |
| 44 | **What it is and is not.** Compliance mode gives controls and a report; it does not certify anyone. Ever cloud adds what only a company can: signed agreements (data processing; further agreements on request), capacity operated under audited procedures and labelled by staff, and Ever's own attestation reports under a non-disclosure agreement. A self-hoster gets the controls, the checks and the report, and labels its own capacity. |

### 3.8 Limits, events, audit

| # | Decision |
|---|---|
| 45 | **Quotas** (H24 `Quotas`): `addons.per_environment` (10 / 50 / setting), `registrar.domains` (5 / 100 / setting), `appmail.messages_per_month` (decision 30), `commitments.requests_open` (20). New add-ons, domains and tier purchases need standing `carded` or better. |
| 46 | **Events** (topic `marketplace:<workspace>`, allow-listed fields `id, kind, listing, plan, state, at`): `addon.provisioned\|degraded\|plan_changed\|rotated\|deprovisioned`, `listing.status`, `publisher.earning`, `payout.sent\|failed`, `domain.registered\|renewed\|expiring\|transfer`, `appmail.paused`, `support.request\|target_missed`, `uptime.credit`, `compliance.enabled\|finding\|resolved`. **Audit:** every provision, plan change, sign-on into a partner, usage dispute, payout, contact reveal, authorisation-code reveal, tier change, credit adjustment, label statement and compliance switch. |

### 3.9 Ever cloud only versus everywhere

| Part | Runs on any installation | Ever cloud only |
|---|---|---|
| Partner add-ons | listings from any signed source, the partner API, `addon` resources, sign-on, per-environment plans; `billing: direct` | the official index's partner agreements, add-on lines on Ever's invoice, partner payouts |
| Template revenue share | attribution and the earnings ledger wherever billing is on | Ever's publisher and maintainer programme and its payouts |
| Domain registration | the flow with the operator's own registrar account | selling domains at cost under Ever's registrar agreement |
| Email product | the guard with the operator's relay | allowances, the `AppMailMessages` price, Ever's transport |
| Support and uptime tiers | operator-defined tiers, timers, measurement, credit computation or report | Ever's tiers, staff and credits |
| Compliance mode | flag, controls, checks, evidence export | agreements, labelled Ever capacity, attestation reports |

### 3.10 Surfaces (constitution IX)

| # | Decision |
|---|---|
| 47 | **Actions:** `marketplace.listings.search\|get`, `marketplace.sources.list\|add\|remove\|sync`, `marketplace.addons.create\|get\|list\|update\|rotate\|attach\|detach\|delete\|sso`, `marketplace.partners.*` and `marketplace.listings.submit\|review\|suspend` (partner and staff), `marketplace.publishers.register\|get\|earnings\|payouts`, `registrar.search\|register\|renew\|transfer_in\|transfer_out\|get\|list\|set_auto_renew\|contacts.*`, `commitments.tiers.list\|buy\|cancel`, `commitments.requests.create\|get\|list\|reply`, `commitments.uptime.get`, `commitments.credits.list\|dispute`, `compliance.enable\|disable\|get\|check\|evidence.export`. **REST** under `/v1/marketplace/…`, `/v1/registrar/…`, `/v1/commitments/…`, `/v1/compliance/…`. **CLI** `ever-one addons …`, `ever-one domains buy\|renew\|transfer`, `ever-one support …`, `ever-one compliance …`. **MCP** tools per action (purchases are change sets under H52: an agent proposes, a person approves). **Console:** Marketplace (add-ons beside the catalog), add-on page, Publisher page, Domains → Buy, Team → Support and uptime, Team → Compliance, staff review queue. |
| 48 | **Permissions:** `marketplace:read`, `marketplace:manage` (create, change, delete add-ons), `marketplace:sso`, `marketplace:publish`; `registrar:read`, `registrar:manage`; `commitments:read`, `commitments:request`, `commitments:manage`; `compliance:read`, `compliance:manage` (owners); staff `admin:marketplace`. Anything that spends money also needs `billing:manage`. |

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/marketplace` | T4 | new: listings, sources, kind `addon`, partner endpoints, sign-on, usage feed, statements, payouts, publishers, earnings, mail product |
| `crates/contracts/addons`, `crates/plugins/addon-{http,fake}`, `tools/addon-conformance` | T1 / T4 / tool | new: `AddonProvider`, the partner API client, the fake, the kit partners run |
| `crates/plugins/registrar`, `crates/contracts/registrar`, `crates/plugins/registrar-{epp,fake}` | T4 / T1 / T4 | new |
| `crates/plugins/commitments` | T4 | new: tiers, requests and timers, uptime measurement, credits |
| `crates/plugins/compliance`, `crates/contracts/compliance` | T4 / T1 | new: profiles, slot `ComplianceControls`, checks, evidence export |
| `crates/contracts/payments`, `payments-fake`, `payments-stripe` | T1 / T4 | additive: `payout`, `connected_account_link` (default `Unsupported`) |
| `crates/contracts/billing` (H24) | T1 | meters `AddonHours`, `AddonUsage`, `DomainFees`, `AppMailMessages`, `CommitmentHours`; ledger credit reason `uptime` |
| `crates/contracts/catalog` (H22), `crates/contracts/deploy` (H01) | T1 | template field `publisher`; manifest `addons[]` |
| `packages/plugins/{marketplace,registrar,commitments,compliance}` | — | pages of decision 47 |

## 5. Surfaces

See decisions 47–48. The add-on form shows the price per hour and per unit, the region and its jurisdiction, what
is sent to the partner, and the variables the app will receive, before anything is created. Every paid action shows
the charge and the spend-cap state first. "Or do it locally" lines show the CLI command.

## 6. Acceptance criteria

- **A-H53-1** `addon-conformance` passes against `addon-fake` and `addon-http` (pointed at the reference partner
  server in `tools/`): provision (sync and async), get, plan change, rotate, sign-on, deprovision.
- **A-H53-2** A retried provision step sends the same `Idempotency-Key` and creates one resource; a request with a
  bad signature or a timestamp outside 5 minutes is refused by the reference partner (control: a good one passes).
- **A-H53-3** Variables: secret outputs exist only as secret references (a planted value is in no release
  configuration, event or log); a pushed rotation redeploys attached resources once.
- **A-H53-4** Per-environment plans: a preview gets its own add-on on the preview plan and its deprovision call at
  cleanup; a plan not allowed in production is refused there.
- **A-H53-5** A partner outage (5xx for 60 minutes) leaves variables in place, marks `degraded`, bills nothing after
  a deprovision request, and completes queued calls afterwards exactly once.
- **A-H53-6** Billing: `AddonHours` spans match `ready` → deprovision request to the second; usage lines are
  idempotent, refused above the listed price, and appear on the usage page with attribution; a reached cap refuses
  a new add-on and keeps existing ones.
- **A-H53-7** Settlement: a partner statement counts only paid invoices, subtracts a refund in the next period, and
  `payments-fake` records exactly one payout per statement; commission 0 and 1,000 bps both leave the customer's
  invoice unchanged.
- **A-H53-8** Listing review: a listing cannot be `listed` with a failing conformance run; seven failed nightly
  runs suspend new provisioning only.
- **A-H53-9** A self-hosted installation with a local signed source provisions an add-on with zero connections to
  hosts outside the source and the partner (packet log); an unsigned source is refused.
- **A-H53-10** Earnings: the share is computed on paid machine-time lines of attributed services on managed
  capacity only; the publisher's own workspaces and shared payment methods are excluded (planted cases); eject ends
  attribution; month 13 earns nothing.
- **A-H53-11** Maintainer proof: the badge appears only while the file names the publisher (control: removing the
  file removes the badge at the next check); maintainer and author shares add up.
- **A-H53-12** `registrar-conformance` passes on `registrar-fake` and on `registrar-epp` against a local EPP test
  server: check, register, renew, transfer in, name servers, DS records, lock, authorisation code.
- **A-H53-13** The register program ends with a zone, name servers, a verified domain and a certificate on the
  fakes; a failure injected after the charge refunds the line; transfer out works with an unpaid invoice.
- **A-H53-14** Mail product: sends beyond the standing tier's daily limit are refused; a seeded complaint rate
  above 0.3 % pauses the domain and resumes only after an owner's acknowledgement; suppressed addresses get nothing.
- **A-H53-15** Support timers: a critical request on `priority` at 03:00 breaches after 60 minutes (fake clock)
  and raises `support.target_missed`; a staff reply at minute 59 does not.
- **A-H53-16** Uptime credits: seeded samples give the expected availability and credit for each band; a
  customer-caused outage, announced maintenance and customer capacity give none; credits start 24 h after purchase;
  the credit lands in the ledger once.
- **A-H53-17** Compliance: every control C01–C16 has a failing and a passing fixture; enabling `regulated` refuses a
  deploy to an unlabelled target naming the placement rule and the missing label; a drift raises one finding and
  resolving the cause closes it.
- **A-H53-18** The evidence archive verifies against the installation key, covers the period, and contains no
  planted secret or customer data value.
- **A-H53-19** With `billing.mode = off` every paid flow completes with report lines and no charge call.
- **A-H53-20** Every action of decision 47 is reachable from REST, CLI and MCP; purchases by an agent wait for a
  person's approval.

## 8. Not in this spec

A marketplace of community machines offered as capacity (not planned; H46's report schemas
reserve the fields); a help desk, a forum or a status-page product; a mail server with mailboxes and an
authoritative DNS server (catalog apps); premium and non-ASCII domain names; tax computation and tax forms; cloud
resources created in the customer's account (H50); custom hostnames for vendors' customers (H47); H22's template
format and curation; H44's mail mechanism; the placement engine and jurisdiction checks (H03, H56); certification.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H53-1 | A commission on partner add-ons (constitution III: "never a cut of usage") | `commission_bps = 0`: partner prices pass through at cost; a commission is a per-listing setting that never changes the customer's price. |
| Q-H53-2 | Author and maintainer shares | 10 % and 5 % of machine-time charges on managed capacity, 12 months per service, paid from the operator's revenue. |
| Q-H53-3 | Add-on plan prices | By time: a price per hour of the resource's life, plus the partner's reported usage at cost. |
| Q-H53-4 | The first real registrar provider | `registrar-epp` (an open protocol, any wholesale back end); REST providers are further plugins. |
| Q-H53-5 | Prices of support and uptime tiers under constitution III | By coverage time (`CommitmentHours`), not a percentage of spend and not a flat plan price. |
| Q-H53-6 | Who decides whether downtime is the platform's | H16's cause events, automatically; disputes within 30 days go to staff. |
| Q-H53-7 | Credits as cash | Never: ledger credit on the next invoice, capped at 50 % of the affected resource's month. |
| Q-H53-8 | The sign-on into a partner | One short-lived signed token posted to the partner, not a full OpenID Connect flow; H55's `idp` is for apps One runs. |
| Q-H53-9 | A self-hoster labelling its own capacity compliant | Allowed, as its own recorded statement; One checks controls, not buildings. |
| Q-H53-10 | Named regulations in profiles | None: profiles are `standard` and `regulated`; documentation maps controls to common frameworks. |
| Q-H53-11 | Owner of transactional email | H53 owns the plans and the guard. |
| Q-H53-12 | Add-ons in a child environment created by data sync (H49) | A fresh add-on; partner data is never copied by One. |

## 10. Constitution check

I (four plugins; `addons`, `registrar`, `payments`, `compliance` contracts, each with a fake) ✓ · II (no new
dependency that is not MIT or Apache-2.0; partners and registrars are services behind contracts a self-hoster can
leave off) ✓ · III (**time meters** for plans and tiers; partner usage, domains and mail **at cost**; no markup, no
percentage fee, no flat plan price; transfer out never blocked; shares are paid from the operator's revenue — see
Q-H53-1, Q-H53-5) ✓ · IV (add-on and request states live; pages work with the stream down) ✓ · V (listing search
p99 < 50 ms; settlement on a seeded period of 1 M usage lines) ✓ · VI ✓ · VII (billing e2e mandatory: settlement,
credits, refunds; webhook signatures) ✓ · VIII (everything optional; nothing needs an Ever account) ✓ · IX (decision
47) ✓ · XII (compliance mode says it does not certify) ✓ · XIII ✓.

## 11. Additions to other specs

| Spec | What is added (additive, with defaults) |
|---|---|
| H01 | resource kind `addon`; manifest v2 key `addons[]` with `environments.<kind>.plan` |
| H22 | optional template field `publisher`; the `maintainer` badge on cards; `addons[]` allowed in templates; event `catalog.update_available` |
| H24 | meters `AddonHours`, `CommitmentHours` (time), `AddonUsage`, `DomainFees`, `AppMailMessages` (at cost); usage page group "Add-ons"; ledger credit reason `uptime`; quotas of decision 45 |
| `payments` contract | verbs `payout` and `connected_account_link`, default `Unsupported`; implemented in `payments-fake` and `payments-stripe` |
| H06 | `domains.add` accepts ownership proven by `registrar`; zone creation for a registered name at the DNS provider |
| H09, H44 | add-on outputs as H09 outputs; an add-on with `provides[]` is a binding target; `appmail` reads the allowance quota and the reputation guard's pause |
| H12, H49 | previews and child environments create their own add-ons on the per-environment plan; parking an add-on needs `capabilities.suspend` |
| H16 | system uptime checks owned by `commitments`; cause attribution on outage events (`platform` or `customer`) |
| H03, H56 | placement policy key `require_labels`; `Jurisdictions` strict mode per workspace |
| H23, H30, H13–H15, H11, H34, H41, H45 | each fills slot `ComplianceControls` for its controls (C01–C16) |
| H17, H25, H36 | event declarations of decision 46; Marketplace, Support and Compliance pages in the navigation; API, CLI and MCP parity for the new actions |
| README | the H53 row gains "transactional email for apps as a product (plans and sending guard; mechanism: H44)" |
